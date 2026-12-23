// SPDX-License-Identifier: GPL-3.0-or-later

//! Unmediated-blocking witness for the guest thread model.
//!
//! The guest program (`main_unmediated`, compiled by `threads/compile.py`
//! from the same flags as the other thread listings) starts eight waiter
//! guest threads, each with its own auto-reset event, plus one runner thread.
//! Every waiter records the handle it is about to block on and then blocks;
//! the runner only proceeds once all eight have recorded their block, ticks
//! its progress counter `TICKS` times while they are all blocked, and then
//! releases all eight events in one pass without waiting between releases.
//! Afterwards it spins until all eight waiters recorded their wake.
//!
//! The assertions are exact:
//!
//! - the runner saw all eight blocked at once (`peak`) and the eight wait
//!   targets are distinct handles;
//! - the runner executed while they were blocked (its tick counter reached
//!   exactly `TICKS` before the release pass);
//! - every waiter woke from that single release pass (`passes == 1`,
//!   `released == 8`, all eight `done` flags), so no release needed an
//!   intervening scheduler dispatch turn to make its waiter proceed;
//! - the run also parked host workers on those waits in the concurrent
//!   executor, which is the mechanism the single pass relies on.
//!
//! The whole scheduled run executes on a helper thread supervised with a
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
use xenora_loader::memory::MemoryPermissions;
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
/// Wall-clock bound for one scheduled run: a lost wakeup parks a guest
/// thread forever, which this turns into a failure instead of a hang.
const LIMIT: Duration = Duration::from_secs(120);

/// Waiters the guest program starts (matches `N`).
const N: u64 = 8;
/// Runner ticks made while all waiters are blocked (matches `TICKS`).
const TICKS: u64 = 2000;
/// Offsets in `struct unmediated_shared` (8-byte fields).
const PEAK: u64 = 0x00;
const TICKS_FIELD: u64 = 0x08;
const TICKS_AT_RELEASE: u64 = 0x10;
const RELEASED: u64 = 0x18;
const PASSES: u64 = 0x20;
const SPINS: u64 = 0x28;
const FINISHED: u64 = 0x30;
const JOINED: u64 = 0x38;
const BLOCKED: u64 = 0x40;
const DONE: u64 = 0x80;
const WAITED_ON: u64 = 0xC0;
const EVENTS: u64 = 0x100;

/// Compiler output for `main_unmediated`, in the listing format of
/// `threads/compile.py` (`code`, `entry`, `import` lines).
const LISTING: &str = r#"entry main_unmediated 0
import CreateEventA 19
import CreateThread 69
import CreateThread 159
import WaitForMultipleObjects 195
import CloseHandle 212
import WaitForSingleObject 339
import SetEvent 482
code 41565657534883ec38bb0001050031f6488b3d00000000660f1f840000000000
code 31c931d24531c04531c9ffd7488904f348ffc64883fe0875e731f6488d3dde00
code 00004c8b35000000000f1f800000000048c744242800000000c7442420000000
code 0031c931d24989f84989f141ffd6488944f34048ffc64883fe0875d448c74424
code 2800000000c7442420000000004c8d05dc00000031f631c931d24531c9ff1500
code 0000004889042580010500ba40010500b90900000041b80100000041b9ffffff
code ffff150000000089c04889042538000500488b3d000000000f1f840000000000
code 488b0cf3ffd748ffc64883fe0875f131f66666666666662e0f1f840000000000
code 488b4cf340ffd748ffc64883fe0975f04883c4385b5f5e415ec3660f1f440000
code 564883ec204889ce488b04cd00010500488904cdc000050048c704cd40000500
code 01000000488b0ccd00010500baffffffffff150000000048c704f58000050001
code 00000031c04883c4205ec30f1f4400005657534883ec20be4000050031c031c9
code 488b14c64801d148ffc04883f80875f0b8000000004883f908b90000000075e0
code 48c704250000050008000000b8d00700006666666666662e0f1f840000000000
code 48ff04250800050048ffc875f3488b042508000500488904251000050031ff48
code 8b1d00000000662e0f1f840000000000488b8cfec0000000ffd348ff04251800
code 050048ffc74883ff0875e548c704252000050001000000660f1f840000000000
code 31c031c9488b54c6404801d148ffc04883f80875ef4883f908740a48ff042528
code 000500ebdb48c70425300005000100000031c04883c4205b5f5ec3
"#;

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
    for line in LISTING.lines() {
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
    memory: xenora_loader::memory::GuestMemory,
    /// Slices dispatched in parallel pairs (see `Scheduler::parallel_slices`).
    parallel: usize,
    /// Host workers the wave pool spawned.
    workers: usize,
    /// Waves dispatched through the persistent pool.
    waves: usize,
    /// Slices whose host worker parked on a wait.
    host_parked: usize,
}

impl Run {
    fn out(&self, offset: u64) -> u64 {
        self.memory.read_u64(SHARED + offset).unwrap()
    }

    fn halted(self) -> Self {
        eprintln!(
            "scheduler: parallel slices={} workers={} waves={} host-parked={} \
             turns={} instructions={} peak={} ticks={} released={} passes={} \
             spins={} joined={}",
            self.parallel,
            self.workers,
            self.waves,
            self.host_parked,
            self.report.turns,
            self.report.instructions,
            self.out(PEAK),
            self.out(TICKS_FIELD),
            self.out(RELEASED),
            self.out(PASSES),
            self.out(SPINS),
            self.out(JOINED),
        );
        assert_eq!(
            self.report.outcome,
            Outcome::Halted,
            "the guest did not finish: a waiter was left blocked after its \
             event was signaled (peak={}, ticks={}, released={}, passes={}, \
             joined={}, parallel={}, parked={})",
            self.out(PEAK),
            self.out(TICKS_FIELD),
            self.out(RELEASED),
            self.out(PASSES),
            self.out(JOINED),
            self.parallel,
            self.host_parked,
        );
        self
    }
}

/// Run the guest program on a helper thread and fail if it does not report
/// within [`LIMIT`]. A stuck run cannot be joined, so it is left detached
/// when the timeout fires; the test process exits after the failure.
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
    let cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let report = scheduler.run(&mut engine, memory, &cpu, BUDGET).unwrap();
    Run {
        report,
        memory: loaded.memory,
        parallel: scheduler.parallel_slices(),
        workers: scheduler.parallel_workers(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
    }
}

/// Latch the concurrent executor with enough wave width for eight parked
/// waiters plus the runner and main thread.
fn latch_concurrent_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: this binary has one test, so no other test thread reads or
        // writes the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_CONCURRENT_SLICES", "16");
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            // Release-driven host parks: a blocked slice's worker parks and
            // its siblings keep executing.
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

#[test]
fn eight_waiters_block_at_once_and_wake_from_one_runner_pass() {
    latch_concurrent_environment();
    let run = run_with("main_unmediated").halted();

    // The runner observed all eight waiters blocked at the same instant,
    // after none of them had been released.
    assert_eq!(
        run.out(PEAK),
        N,
        "the runner never saw all {N} waiters blocked at once"
    );
    for index in 0..N {
        assert_eq!(
            run.out(BLOCKED + 8 * index),
            1,
            "waiter {index} never recorded its block"
        );
    }

    // Each waiter blocked on its own event, and all events are distinct
    // wait targets.
    let mut targets = Vec::new();
    for index in 0..N {
        let waited = run.out(WAITED_ON + 8 * index);
        let event = run.out(EVENTS + 8 * index);
        assert_eq!(
            waited, event,
            "waiter {index} recorded a different wait target than its event"
        );
        assert_ne!(event, 0, "waiter {index} had no event handle");
        targets.push(event);
    }
    let mut distinct = targets.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        N as usize,
        "the wait targets were not distinct: {targets:x?}"
    );

    // The runner executed while every waiter was blocked: it completed its
    // whole tick loop before starting the release pass.
    assert_eq!(
        run.out(TICKS_AT_RELEASE),
        TICKS,
        "the runner did not run its tick loop while all waiters were blocked"
    );
    assert_eq!(run.out(TICKS_FIELD), TICKS);

    // One release pass woke every waiter. If a release needed a scheduler
    // dispatch turn before its waiter could proceed, the runner could not
    // have observed all eight wakes from the single pass it recorded.
    assert_eq!(run.out(PASSES), 1, "the runner made more than one pass");
    assert_eq!(
        run.out(RELEASED),
        N,
        "the runner did not release every event in its one pass"
    );
    for index in 0..N {
        assert_eq!(
            run.out(DONE + 8 * index),
            1,
            "waiter {index} never woke from the runner's release pass"
        );
    }
    assert_eq!(run.out(FINISHED), 1, "the runner never saw all wakes");
    assert_eq!(run.out(JOINED), 0, "main's join did not report success");

    // The concurrent executor really overlapped slices and parked host
    // workers on the waits; the single-pass wake is what released them.
    assert!(
        run.parallel > 0,
        "the scheduler never overlapped two guest slices"
    );
    assert!(
        run.workers >= 2,
        "wave pool spawned {} workers",
        run.workers
    );
    assert!(
        run.host_parked >= N as usize,
        "only {} parked slice(s) for {N} simultaneous waits",
        run.host_parked
    );
}
