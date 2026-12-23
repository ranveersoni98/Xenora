// SPDX-License-Identifier: GPL-3.0-or-later

//! A kernel-object wait must complete from the signal itself, not from a
//! later scheduler retry.
//!
//! The guest is `main_blocked_object` from `threads/blocked.txt`: one worker
//! parks in `WaitForSingleObject(event, INFINITE)`, a second worker does
//! exactly `TICKS` increments and calls `SetEvent(event)`, and main joins
//! both handles. Every counter is exact, so a lost wake cannot pass.
//!
//! The run uses the concurrent executor with release-driven host parks
//! (`XENORA_PREEMPTIVE_WAITS=1`): the blocked slice parks its host worker on
//! the waitable's own condition and the `SetEvent` slice wakes it directly,
//! instead of returning the waiter to the scheduler for a turn-based retry.
//! `Scheduler::host_parked_slices` records that park, and the turn bound
//! below records that the whole two-worker join finished in a handful of
//! dispatches rather than in a retry loop.
//!
//! This is one test in its own binary on purpose: the execution mode is
//! latched process-globally on the first scheduler, so a second test in the
//! same process could observe a half-set environment.
//!
//! The scheduled run executes on a helper thread supervised with a
//! wall-clock limit: a wedge fails the test instead of hanging it. The
//! supervisor cannot interrupt the run, so after a timeout the helper thread
//! is detached and the failing process exits; that is deliberate.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use xenora_loader::cpu::CpuState;
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{DEFAULT_QUANTUM, Outcome, ScheduleReport, Scheduler};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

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
/// Wall-clock bound for the scheduled run: a lost wakeup parks a guest
/// thread forever, which this turns into a failure instead of a hang.
const LIMIT: Duration = Duration::from_secs(120);
/// Ticks the runner does while the waiter is blocked (matches `TICKS` in
/// blocked.c).
const BLOCKED_TICKS: u64 = 2000;
/// Guest slots in `struct blocked_shared` (8-byte fields): blocked, ticks,
/// done, word, expected, joined, event, handles[2].
const BLOCKED: u64 = 0;
const TICKS_FIELD: u64 = 1;
const DONE: u64 = 2;
const JOINED: u64 = 4;
/// Dispatches the run needs in the recorded configuration.
///
/// Structural minimum in cooperative order: main sets up and blocks on the
/// join (1), the waiter runs and blocks (2), the runner ticks, signals and
/// exits (3), the woken waiter finishes (4), main's join returns and main
/// exits (5). A wake that needed a scheduler retry would add a dispatch of
/// the waiter between (3) and (4), so the bound stays at the structural
/// minimum plus one dispatch of slack for executor bookkeeping.
const MAX_TURNS: usize = 6;

struct Program {
    code: Vec<u8>,
    entries: BTreeMap<&'static str, usize>,
    imports: Vec<(&'static str, usize)>,
}

fn program() -> Program {
    let mut program = Program {
        code: Vec::new(),
        entries: BTreeMap::new(),
        imports: Vec::new(),
    };
    for line in include_str!("threads/blocked.txt").lines() {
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
    let program = program();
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
    let descriptor_size = 20 * (names.len() as u32 + 1);
    put(&mut pe, optional + 124, &descriptor_size.to_le_bytes());
    let mut next = IDATA_RVA + descriptor_size;
    let mut take = |len: usize| {
        let rva = next;
        next = (next + len as u32 + 7) & !7;
        rva
    };
    let mut slots = BTreeMap::new();
    for (index, name) in names.iter().enumerate() {
        let module: &[u8] = b"KERNEL32.dll";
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
    /// Slices dispatched in parallel pairs.
    parallel: usize,
    /// Host workers the wave pool spawned.
    workers: usize,
    /// Waves dispatched through the persistent pool.
    waves: usize,
    /// Slices whose host worker parked on a wait.
    host_parked: usize,
}

impl Run {
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }
}

/// Run the guest program on a helper thread and fail if it does not report
/// within [`LIMIT`].
fn run_with(main: &str) -> Run {
    let (sender, receiver) = mpsc::channel();
    let main = main.to_owned();
    let running = main.clone();
    let helper = thread::spawn(move || {
        let _ = sender.send(run_inner(&running));
    });
    match receiver.recv_timeout(LIMIT) {
        Ok(run) => {
            helper.join().expect("the guest run thread panicked");
            run
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "{main} did not finish within {LIMIT:?}: a wedge left a guest \
             thread blocked (the helper thread is detached)"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => match helper.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{main} ended without a scheduler report"),
        },
    }
}

fn run_inner(main: &str) -> Run {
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
    let state = Arc::new(ServicesState::new(clock));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    registry.bind_imports(&pe, &bytes, BASE, memory).unwrap();
    let mut cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    cpu.gs_base = TEB;
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let report = scheduler
        .run(&mut engine, &mut loaded.memory, &cpu, BUDGET)
        .unwrap();
    Run {
        report,
        memory: loaded.memory,
        parallel: scheduler.parallel_slices(),
        workers: scheduler.parallel_workers(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
    }
}

/// Latch the concurrent executor with enough wave width for the two workers
/// plus main, and release-driven host parks so an object wait is woken by the
/// signal rather than by a scheduler retry.
fn latch_concurrent_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: this binary has one test, so no other test thread reads or
        // writes the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_CONCURRENT_SLICES", "4");
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

#[test]
fn a_signaled_event_resumes_its_waiter_without_a_scheduler_retry() {
    latch_concurrent_environment();
    let run = run_with("main_blocked_object");
    eprintln!(
        "turns={} instructions={} parallel={} workers={} waves={} host-parked={}",
        run.report.turns,
        run.report.instructions,
        run.parallel,
        run.workers,
        run.waves,
        run.host_parked,
    );

    assert_eq!(
        run.report.outcome,
        Outcome::Halted,
        "the guest did not finish: a waiter was left blocked after its event \
         was signaled (blocked={}, ticks={}, done={}, joined={}, host-parked={})",
        run.out(BLOCKED),
        run.out(TICKS_FIELD),
        run.out(DONE),
        run.out(JOINED),
        run.host_parked,
    );
    assert_eq!(run.out(BLOCKED), 1, "the waiter never recorded its block");
    assert_eq!(
        run.out(TICKS_FIELD),
        BLOCKED_TICKS,
        "the runner did not finish its work while the waiter was blocked"
    );
    assert_eq!(run.out(DONE), 1, "the waiter never resumed after the signal");
    assert_eq!(run.out(JOINED), 0, "main did not join both workers");

    // The waiter really parked its host worker on the waitable; the signal
    // woke it directly.
    assert!(
        run.host_parked > 0,
        "the blocked object wait never parked its host worker"
    );
    // No retry loop: the two-worker join finished in the structural number
    // of dispatches (see `MAX_TURNS`).
    assert!(
        run.report.turns <= MAX_TURNS,
        "the run needed {} turns, more than the {MAX_TURNS} structural \
         dispatches documented in MAX_TURNS: a wake is being retried",
        run.report.turns
    );
}
