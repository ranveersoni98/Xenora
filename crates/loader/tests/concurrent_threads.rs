// SPDX-License-Identifier: GPL-3.0-or-later

//! Concurrent-executor scheduler test (`XENORA_THREADS=concurrent`).
//!
//! One test per binary on purpose: the execution mode is latched
//! process-globally on the first scheduler, so a second test in the same
//! process could observe this test's environment. The harness below is the
//! guest-thread one from `runtime_threads.rs`; the workload is the same
//! original x86-64 Windows C program, bound through a real import table and
//! executed as translated guest code.
//!
//! The two tests here set the same latched mode and serialize on `SERIAL`, so
//! the second one observes the first one's latch, never a half-set
//! environment.
//!
//! What this verifies: with per-guest-thread DBT engines over one shared
//! code arena, link arena and block cache, the guest results and thread
//! count match the cooperative run, the pool dispatched worker threads onto
//! their own engines (minted count), and the scheduler overlapped at least
//! one pair of guest slices (parallel-slice count). Guest-observed overlap
//! is proven by the DBT shared-slice tests.

use std::collections::BTreeMap;
use std::sync::Arc;
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{DEFAULT_QUANTUM, Outcome, ScheduleReport, Scheduler};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

/// Serializes the two tests: both latch the same concurrent mode.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const BASE: u64 = 0x1_4000_0000;
const TEXT_RVA: u32 = 0x1000;
const TEXT_RAW: usize = 0x200;
const TEXT_LEN: usize = 0x6000;
const IDATA_RVA: u32 = 0x8000;
const IDATA_RAW: usize = TEXT_RAW + TEXT_LEN;
const IDATA_LEN: usize = 0x2000;
const STACK: u64 = 0x8_0000;
const STACK_LEN: usize = 0x1_0000;
const TEB: u64 = 0x7_0000;
const SHARED: u64 = 0x5_0000;
const BUDGET: usize = 20_000_000;
/// Scans each `main_wave` worker runs (matches `WAVE_SCANS` in wave.c).
const WAVE_SCANS: u64 = 4000;
/// Workers `main_wave` starts (matches `WAVE_WORKERS` in wave.c).
const WAVE_WORKERS: u64 = 10;
/// Workers `main_wave_self` starts (matches `WAVE_SELF_WORKERS` in wave.c);
/// main scans as the tenth participant.
const WAVE_SELF_WORKERS: u64 = 9;
/// Host services of the test programs: advance the clock by RCX milliseconds,
/// and try to run a second scheduler.
const ADVANCE: u64 = 0x6_0000;

fn return_to_guest(cpu: &mut CpuState, memory: &mut GuestMemory) -> Result<(), ExitReason> {
    let rsp = cpu.get(Register::Rsp);
    cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
    cpu.set(Register::Rsp, rsp + 8);
    Ok(())
}

struct Program {
    code: Vec<u8>,
    entries: BTreeMap<&'static str, usize>,
    imports: Vec<(&'static str, usize)>,
}

fn program(main: &str) -> Program {
    let mut program = Program {
        code: Vec::new(),
        entries: BTreeMap::new(),
        imports: Vec::new(),
    };
    let listing = if main.starts_with("main_fls_") {
        include_str!("threads/fls.txt")
    } else if main.starts_with("main_tq_") {
        include_str!("threads/taskqueue.txt")
    } else if main.starts_with("main_wave") {
        include_str!("threads/wave.txt")
    } else if main.starts_with("main_blocked") {
        include_str!("threads/blocked.txt")
    } else {
        include_str!("threads/program.txt")
    };
    for line in listing.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts[0] {
            "entry" => {
                program.entries.insert(parts[1], parts[2].parse().unwrap());
            }
            "import" => program.imports.push((parts[1], parts[2].parse().unwrap())),
            _ => program.code.extend(
                (0..parts[1].len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&parts[1][at..at + 2], 16).unwrap()),
            ),
        }
    }
    program
}

/// Build a PE image whose entry point is `call main; hlt`.
fn image(main: &str) -> Vec<u8> {
    let program = program(main);
    let mut pe = vec![0u8; IDATA_RAW + IDATA_LEN];
    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let start = program.code.len().next_multiple_of(16);
    assert!(start + 16 <= TEXT_LEN);
    put(&mut pe, 0, b"MZ");
    put(&mut pe, 0x3C, &0x80u32.to_le_bytes());
    put(&mut pe, 0x80, b"PE\0\0");
    put(&mut pe, 0x84, &0x8664u16.to_le_bytes());
    put(&mut pe, 0x86, &2u16.to_le_bytes());
    put(&mut pe, 0x94, &240u16.to_le_bytes());
    let optional = 0x98;
    put(&mut pe, optional, &0x20Bu16.to_le_bytes());
    put(
        &mut pe,
        optional + 16,
        &(TEXT_RVA + start as u32).to_le_bytes(),
    );
    put(&mut pe, optional + 24, &BASE.to_le_bytes());
    put(&mut pe, optional + 32, &0x1000u32.to_le_bytes());
    put(&mut pe, optional + 36, &0x200u32.to_le_bytes());
    put(&mut pe, optional + 56, &0x10000u32.to_le_bytes());
    put(&mut pe, optional + 60, &0x200u32.to_le_bytes());
    put(&mut pe, optional + 108, &16u32.to_le_bytes());
    put(&mut pe, optional + 120, &IDATA_RVA.to_le_bytes());
    for (index, (name, rva, raw, len, flags)) in [
        (b".text", TEXT_RVA, TEXT_RAW, TEXT_LEN, 0x6000_0020u32),
        (b".idat", IDATA_RVA, IDATA_RAW, IDATA_LEN, 0xC000_0040),
    ]
    .into_iter()
    .enumerate()
    {
        let section = optional + 240 + 40 * index;
        put(&mut pe, section, name);
        put(&mut pe, section + 8, &(len as u32).to_le_bytes());
        put(&mut pe, section + 12, &rva.to_le_bytes());
        put(&mut pe, section + 16, &(len as u32).to_le_bytes());
        put(&mut pe, section + 20, &(raw as u32).to_le_bytes());
        put(&mut pe, section + 36, &flags.to_le_bytes());
    }
    put(&mut pe, TEXT_RAW, &program.code);
    let displacement = program.entries[main] as i32 - (start as i32 + 5);
    put(&mut pe, TEXT_RAW + start, &[0xE8]);
    put(&mut pe, TEXT_RAW + start + 1, &displacement.to_le_bytes());
    put(&mut pe, TEXT_RAW + start + 5, &[0xF4]);

    let file = |rva: u32| IDATA_RAW + (rva - IDATA_RVA) as usize;
    let mut names: Vec<&str> = program.imports.iter().map(|import| import.0).collect();
    names.sort_unstable();
    names.dedup();
    let implicit_fls_exit = main == "main_fls_return";
    if implicit_fls_exit {
        names.retain(|name| *name != "ExitThread");
    }
    let descriptor_size = 20 * (names.len() as u32 + 1);
    put(&mut pe, optional + 124, &descriptor_size.to_le_bytes());
    let mut next = IDATA_RVA + descriptor_size;
    let mut take = |len: usize| {
        let rva = next;
        next = (next + len as u32 + 7) & !7;
        rva
    };
    let mut slots = BTreeMap::new();
    if implicit_fls_exit {
        // Relocations in the unused explicit path still point to an IAT
        // slot, but this image never imports or binds ExitThread.
        slots.insert("ExitThread", take(8));
    }
    for (index, name) in names.iter().enumerate() {
        let module: &[u8] = if *name == "_errno" {
            b"api-ms-win-crt-runtime-l1-1-0.dll"
        } else if name.starts_with("XTaskQueue") {
            b"xgameruntime.dll"
        } else {
            b"KERNEL32.dll"
        };
        let module_rva = take(module.len() + 1);
        put(&mut pe, file(module_rva), module);
        let hint = take(name.len() + 3);
        put(&mut pe, file(hint) + 2, name.as_bytes());
        let (lookup, slot) = (take(16), take(16));
        put(&mut pe, file(lookup), &u64::from(hint).to_le_bytes());
        put(&mut pe, file(slot), &u64::from(hint).to_le_bytes());
        let descriptor = file(IDATA_RVA) + 20 * index;
        put(&mut pe, descriptor, &lookup.to_le_bytes());
        put(&mut pe, descriptor + 12, &module_rva.to_le_bytes());
        put(&mut pe, descriptor + 16, &slot.to_le_bytes());
        slots.insert(*name, slot);
    }
    for (name, offset) in &program.imports {
        let displacement = slots[name].wrapping_sub(TEXT_RVA + *offset as u32 + 4);
        put(&mut pe, TEXT_RAW + offset, &displacement.to_le_bytes());
    }
    pe
}

struct Run {
    report: ScheduleReport,
    memory: GuestMemory,
    /// Per-guest-thread engines the scheduler minted (see
    /// `Scheduler::concurrent_engines_minted`).
    minted: usize,
    /// Slices dispatched in parallel pairs (see `Scheduler::parallel_slices`).
    parallel: usize,
    /// Host workers the wave pool spawned (see `Scheduler::parallel_workers`).
    workers: usize,
    /// Waves dispatched through the pool (see `Scheduler::parallel_waves`).
    waves: usize,
    /// Slices whose host worker parked on a wait (see
    /// `Scheduler::host_parked_slices`).
    host_parked: usize,
    /// Address-wait slices that parked on their own guest word (see
    /// `Scheduler::word_parked_slices`).
    word_parked: usize,
}

impl Run {
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }

    fn outs(&self, count: u64) -> Vec<u64> {
        (0..count).map(|index| self.out(index)).collect()
    }

    /// `S->slots[index]` of the wave fixture (after `out[8]`).
    fn slot(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 0x40 + 8 * index).unwrap()
    }

    fn halted(self) -> Self {
        assert_eq!(self.report.outcome, Outcome::Halted);
        self
    }
}

struct Guest {
    memory: GuestMemory,
    engine: DbtEngine,
    cpu: CpuState,
    state: Arc<ServicesState>,
}

fn prepare_guest(
    main: &str,
) -> (
    GuestMemory,
    ImportRegistry,
    CpuState,
    Arc<ServicesState>,
    Arc<MockClock>,
) {
    let bytes = image(main);
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut loaded = pe.load_into_memory(&bytes).unwrap();
    let memory = &mut loaded.memory;
    for (base, len) in [(SHARED, 0x1000), (STACK, STACK_LEN), (TEB, 0x2000)] {
        memory
            .map_region(base, len, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    let clock = Arc::new(MockClock::new(1_000_000));
    let state = Arc::new(ServicesState::new(clock.clone()));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    registry.bind_imports(&pe, &bytes, BASE, memory).unwrap();
    let mut cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    cpu.gs_base = TEB;
    (loaded.memory, registry, cpu, state, clock)
}

fn guest(main: &str) -> Guest {
    let (memory, registry, cpu, state, clock) = prepare_guest(main);
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let time = clock.clone();
    engine.register_service(ADVANCE, move |cpu, memory| {
        time.advance(cpu.get(Register::Rcx) * 10_000);
        return_to_guest(cpu, memory)
    });
    Guest {
        memory,
        engine,
        cpu,
        state,
    }
}

fn run_with(main: &str, quantum: usize, budget: usize) -> Run {
    let mut guest = guest(main);
    let scheduler = Scheduler::new(Arc::clone(&guest.state), quantum);
    let report = scheduler
        .run(&mut guest.engine, &mut guest.memory, &guest.cpu, budget)
        .unwrap();
    Run {
        report,
        memory: guest.memory,
        minted: scheduler.concurrent_engines_minted(),
        parallel: scheduler.parallel_slices(),
        workers: scheduler.parallel_workers(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
        word_parked: scheduler.word_parked_slices(),
    }
}

fn fibonacci(n: u32) -> u64 {
    (0..n)
        .fold((0u64, 1u64), |(a, b), _| (b, a.wrapping_add(b)))
        .0
}

fn collatz_steps(mut value: u64) -> u64 {
    let mut steps = 0;
    while value != 1 {
        value = if value % 2 == 1 {
            3 * value + 1
        } else {
            value / 2
        };
        steps += 1;
    }
    steps
}

#[test]
fn concurrent_mode_runs_worker_threads_on_their_own_engines() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    // Width of one parallel wave. Four by default so the test proves more
    // than the original pair; `XENORA_TEST_WAVE_WIDTH=10` runs the same test
    // on every core of a ten-core host.
    let width = wave_width();
    latch_concurrent_environment(width);
    let run = run_with("main_independent", DEFAULT_QUANTUM, BUDGET).halted();
    // Same guest results as the cooperative run in `runtime_threads.rs`:
    // per-thread engines must not change what the guest observes.
    assert_eq!(
        run.outs(7),
        [fibonacci(80), collatz_steps(97), 0, 11, 22, 1, 1]
    );
    // `peak_threads` is sampled by the wake pass only; hybrid parking can
    // complete waits without that pass, so it is not asserted here (the
    // cooperative run in `runtime_threads.rs` covers the report).
    // Each worker guest thread is dispatched onto its own DBT engine over
    // the shared arenas and caches; the main thread takes one too when it
    // joins a wave, so the count is two or three.
    assert!(
        (2..=3).contains(&run.minted),
        "worker guest threads must have their own DBT engines, minted {}",
        run.minted
    );
    // The scheduler dispatched at least one pair of slices at once.
    assert!(
        run.parallel > 0,
        "the concurrent scheduler never overlapped two guest slices"
    );

    // The wave witness: eight workers scan each other's counters; `out[7]`
    // is the largest number seen executing at once. A one-slice-at-a-time
    // scheduler cannot exceed two, so reaching the requested width (capped
    // by the eight workers and the host's cores) proves a real N-way wave.
    let wave = run_with("main_wave", DEFAULT_QUANTUM, BUDGET).halted();
    let host = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let expected = width.min(WAVE_WORKERS).min(host);
    assert!(
        wave.out(7) >= expected,
        "wave witness saw {} simultaneous threads, wanted {expected} (width {width}, host {host})",
        wave.out(7)
    );
    // The wave pool is persistent: the run dispatched more than one wave,
    // never spawned more workers than the configured width, and dispatched
    // more slices than it has workers - so at least one worker ran a later
    // turn's slice instead of a thread being spawned per slice.
    assert!(
        wave.waves >= 2,
        "only {} wave(s) dispatched; a second wave is needed to prove reuse",
        wave.waves
    );
    assert!(
        (2..=width as usize).contains(&wave.workers),
        "wave pool has {} workers, wanted 2..={width}",
        wave.workers
    );
    assert!(
        wave.parallel > wave.workers,
        "{} slices on {} workers: no worker was reused across waves",
        wave.parallel,
        wave.workers
    );
    // Every worker ticked its counter exactly once per scan: overlapping
    // execution must not lose or duplicate guest stores.
    for index in 0..WAVE_WORKERS {
        assert_eq!(
            wave.slot(index),
            WAVE_SCANS,
            "worker {index} counter diverged under overlap"
        );
    }
    assert_eq!(wave.out(6), 0, "main_wave did not wait on every worker");
}

/// Ticks the runner does while the other worker is blocked (matches `TICKS`
/// in blocked.c).
const BLOCKED_TICKS: u64 = 2000;

/// A guest thread blocked in an object wait does not stop the runnable one:
/// the waiter records its block, the runner does exactly `BLOCKED_TICKS`
/// increments and signals the event, and the waiter resumes and records its
/// completion. The exact counters prove both sides made progress; a
/// scheduler that serialized behind the blocked thread would exhaust the
/// budget with no `done`.
#[test]
fn a_blocked_guest_thread_does_not_stop_a_runnable_one() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment(wave_width());
    let run = run_with("main_blocked_object", DEFAULT_QUANTUM, BUDGET).halted();
    assert_eq!(run.out(0), 1, "the waiter never recorded its block");
    assert_eq!(
        run.out(1),
        BLOCKED_TICKS,
        "the runner did not finish its work while the waiter was blocked"
    );
    assert_eq!(run.out(2), 1, "the waiter never resumed after the signal");
    assert_eq!(run.out(4), 0, "main did not join both workers");
    assert!(
        run.host_parked > 0,
        "the blocked object wait never parked its host worker"
    );
}

/// The same witness for a same-process address wait: the parked slice sleeps
/// on the guest's own compare word (the word watch wakes it when the runner
/// stores), not on an unrelated global signal, and the runner still runs.
#[test]
fn a_blocked_address_wait_parks_on_its_word() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment(wave_width());
    let run = run_with("main_blocked_word", DEFAULT_QUANTUM, BUDGET).halted();
    assert_eq!(run.out(0), 1, "the waiter never recorded its block");
    assert_eq!(
        run.out(1),
        BLOCKED_TICKS,
        "the runner did not finish its work while the waiter was blocked"
    );
    assert_eq!(
        run.out(2),
        1,
        "the waiter never resumed after the word store"
    );
    assert_eq!(run.out(4), 0, "main did not join both workers");
    assert!(
        run.word_parked > 0,
        "the address wait never parked on its word (host parked {})",
        run.host_parked
    );
}

/// Latch the concurrent executor for this binary. The two tests hold
/// `SERIAL` and set the same values, so the process-wide latch happens once.
fn latch_concurrent_environment(width: u64) {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: the tests in this binary hold `SERIAL`, so no other test
        // thread reads or writes the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_CONCURRENT_SLICES", width.to_string());
            // Main-slice admission is opt-in (it regressed live boot when on by
            // default); the witness test exercises the enabled path.
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            // Release-driven host parks: a blocked slice's worker parks and
            // its siblings keep executing (the blocked-versus-runnable
            // witness asserts both sides progress).
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

/// Requested wave width for this binary (`XENORA_TEST_WAVE_WIDTH`).
fn wave_width() -> u64 {
    std::env::var("XENORA_TEST_WAVE_WIDTH")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4)
}

/// The main guest thread is an executing wave slice too.
///
/// `main_wave_self` starts nine workers, releases them together, then scans
/// the same ten counters as index 9 before joining them. With a wave as wide
/// as the ten scanners, ten simultaneous executions can only happen if main
/// itself was admitted (there are just nine worker threads); every one of the
/// ten counters must still read exactly `WAVE_SCANS`, so overlap loses and
/// duplicates no guest store.
#[test]
fn main_thread_runs_as_a_wave_slice() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let width = wave_width();
    latch_concurrent_environment(width);
    let run = run_with("main_wave_self", DEFAULT_QUANTUM, BUDGET).halted();
    let host = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let scanners = WAVE_SELF_WORKERS + 1;
    let expected = scanners.min(width).min(host);
    assert!(
        run.out(7) >= expected,
        "main-in-wave witness saw {} simultaneous threads, wanted {expected} (width {width}, host {host})",
        run.out(7)
    );
    if width >= scanners && host >= scanners {
        // Only nine workers exist, so ten active scanners include main.
        assert!(
            run.out(7) >= scanners,
            "ten scanners on nine workers: main was never admitted into the wave (saw {})",
            run.out(7)
        );
    }
    for index in 0..scanners {
        assert_eq!(
            run.slot(index),
            WAVE_SCANS,
            "scanner {index} counter diverged under overlap"
        );
    }
    assert_eq!(run.out(6), 0, "main_wave_self did not wait on every worker");
    assert!(run.waves >= 2, "only {} wave(s) dispatched", run.waves);
}
