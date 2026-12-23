// SPDX-License-Identifier: GPL-3.0-or-later

//! Zero-scheduler-turn target for a four-waiter handoff.
//!
//! Four guest threads each block on their own event object; one releaser
//! guest thread waits until all four are parked and then signals every event.
//! The guests record their progress through a host `REPORT` service, and the
//! shared block counts the waiters that resumed. If the handoff completes
//! with `ScheduleReport::turns == 0`, the progress needed no scheduler turns.
//!
//! # Current state (no direct mode yet)
//!
//! `crates/loader/src/scheduler.rs` has no direct-execution switch. The
//! execution-mode switches it reads are `XENORA_THREADS` (`concurrent` by
//! default, with `cooperative` and `host` as opt-outs),
//! `XENORA_CONCURRENT_PAIR`, `XENORA_MAIN_WAVE_SLICE` and
//! `XENORA_PREEMPTIVE_WAITS`; none of them lets a run finish with zero turns,
//! because the turn loop charges one turn per dispatched slice
//! (`report.turns += 1` in `scheduler.rs`). The active test below therefore
//! records the observed count and asserts only what is true today. The target
//! (`turns == 0`) is the `#[ignore]`d test: un-ignore it when a direct mode
//! exists, and retire the documenting test with it.
//!
//! The run is bounded by a wall-clock supervisor. If it wedges, the
//! supervisor prints each waiter's last recorded state instead of hanging.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use xenora_loader::cpu::{CpuState, ExitReason, Register};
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

/// Host service the guests call to record `(index, phase, value)`.
const REPORT: u64 = 0x6_0000;

/// Guest waiters (matches `WAITERS` in the listing source).
const WAITERS: u64 = 4;

/// `main_zero_turns` and its workers, compiled by
/// `crates/loader/tests/threads/compile.py` from this source:
///
/// ```c
/// typedef unsigned long long u64;
/// typedef unsigned int u32;
/// typedef void *HANDLE;
/// typedef u32 (*START)(void *);
///
/// #define IMPORT __declspec(dllimport)
/// IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
/// IMPORT u32 WaitForMultipleObjects(u32, const HANDLE *, int, u32);
/// IMPORT u32 WaitForSingleObject(HANDLE, u32);
/// IMPORT HANDLE CreateEventA(void *, int, int, const char *);
/// IMPORT int SetEvent(HANDLE);
/// IMPORT int CloseHandle(HANDLE);
///
/// #define INFINITE 0xFFFFFFFFu
/// #define WAITERS 4
/// #define REPORT ((void (*)(u64, u64, u64))0x60000)
///
/// struct no_turns_shared {
///     volatile u64 blocked;
///     volatile u64 released;
///     volatile u64 out[8];
///     HANDLE events[WAITERS];
///     HANDLE threads[WAITERS];
///     HANDLE releaser;
/// };
/// #define S ((struct no_turns_shared *)0x50000)
///
/// static u32 waiter(void *parameter) {
///     u64 index = (u64)parameter;
///     S->blocked = S->blocked + 1;
///     REPORT(index, 1, 0);
///     WaitForSingleObject(S->events[index], INFINITE);
///     REPORT(index, 2, 0);
///     S->released = S->released + 1;
///     return 0;
/// }
///
/// static u32 releaser(void *parameter) {
///     (void)parameter;
///     while (S->blocked < WAITERS) {
///     }
///     for (u64 i = 0; i < WAITERS; i++) SetEvent(S->events[i]);
///     return 0;
/// }
///
/// void main_zero_turns(void) {
///     for (u64 i = 0; i < WAITERS; i++) S->events[i] = CreateEventA(0, 0, 0, 0);
///     for (u64 i = 0; i < WAITERS; i++)
///         S->threads[i] = CreateThread(0, 0, waiter, (void *)i, 0, 0);
///     S->releaser = CreateThread(0, 0, releaser, 0, 0, 0);
///     S->out[0] = WaitForMultipleObjects(WAITERS, S->threads, 1, INFINITE);
///     S->out[1] = WaitForSingleObject(S->releaser, INFINITE);
///     S->out[2] = S->released;
///     for (u64 i = 0; i < WAITERS; i++) {
///         CloseHandle(S->threads[i]);
///         CloseHandle(S->events[i]);
///     }
///     CloseHandle(S->releaser);
/// }
/// ```
const LISTING: &str = r#"entry main_zero_turns 0
import CreateEventA 19
import CreateThread 69
import CreateThread 159
import WaitForMultipleObjects 195
import WaitForSingleObject 224
import CloseHandle 257
import CloseHandle 304
import WaitForSingleObject 367
import SetEvent 451
code 41565657534883ec38bb5000050031f6488b3d00000000660f1f840000000000
code 31c931d24531c04531c9ffd7488904f348ffc64883fe0475e731f6488d3dfe00
code 00004c8b35000000000f1f800000000048c744242800000000c7442420000000
code 0031c931d24989f84989f141ffd6488944f32048ffc64883fe0475d448c74424
code 2800000000c7442420000000004c8d050c01000031f631c931d24531c9ff1500
code 0000004889042590000500ba70000500b90400000041b80100000041b9ffffff
code ffff150000000089c04889042510000500488b0c2590000500baffffffffff15
code 0000000089c04889042518000500488b0425080005004889042520000500488b
code 3d0000000066662e0f1f840000000000488b4cf320ffd7488b0cf3ffd748ffc6
code 4883fe0475ea488b0c2590000500ff15000000004883c4385b5f5e415ec36690
code 56574883ec284889ce48ff042500000500bf00000600ba010000004531c0ffd7
code 488b0cf550000500baffffffffff1500000000ba020000004889f14531c0ffd7
code 48ff04250800050031c04883c4285f5ec36666666666662e0f1f840000000000
code 56574883ec28662e0f1f840000000000488b0425000005004883f80472f231f6
code 488b3d00000000660f1f840000000000488b0cf550000500ffd748ffc64883fe
code 0475ed31c04883c4285f5ec3
"#;

/// Wall-clock bound for the run. `BUDGET` also bounds instructions, but a
/// bookkeeping wedge can spin without charging useful work.
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(100);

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

/// Build a PE image whose entry point is `call main_zero_turns; hlt`.
fn image() -> Vec<u8> {
    let program = program();
    let main = "main_zero_turns";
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
}

impl Run {
    /// `out[]` starts after `blocked` and `released` in the guest struct.
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 16 + 8 * index).unwrap()
    }

    fn released(&self) -> u64 {
        self.memory.read_u64(SHARED + 8).unwrap()
    }
}

/// One waiter's last reported phase: 0 not started, 1 parked, 2 released.
fn describe(phase: u64) -> &'static str {
    match phase {
        0 => "not started",
        1 => "blocked in its own event wait",
        2 => "released and returned",
        _ => "unknown phase",
    }
}

fn waiter_states(progress: &[AtomicU64]) -> String {
    progress
        .iter()
        .enumerate()
        .map(|(index, phase)| {
            format!(
                "waiter {index}: {}",
                describe(phase.load(Ordering::Relaxed))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run the guest on a worker thread, bounded by [`SUPERVISOR_TIMEOUT`]. On a
/// wedge, dump every waiter's last recorded state instead of hanging.
fn run_bounded(progress: &Arc<Vec<AtomicU64>>) -> Run {
    let reported = Arc::clone(progress);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(run_guest(reported));
    });
    match receiver.recv_timeout(SUPERVISOR_TIMEOUT) {
        Ok(run) => run,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "supervisor: the handoff run did not return within \
             {SUPERVISOR_TIMEOUT:?}; last recorded guest state:\n{}",
            waiter_states(progress)
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("supervisor: the guest worker panicked before returning a result")
        }
    }
}

fn run_guest(progress: Arc<Vec<AtomicU64>>) -> Run {
    let bytes = image();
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
    engine.register_service(REPORT, move |cpu, memory| {
        let index = cpu.get(Register::Rcx) as usize;
        let phase = cpu.get(Register::Rdx);
        if let Some(slot) = progress.get(index) {
            slot.store(phase, Ordering::Relaxed);
        }
        return_to_guest(cpu, memory)
    });
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let report = scheduler
        .run(&mut engine, &mut loaded.memory, &cpu, BUDGET)
        .unwrap();
    Run {
        report,
        memory: loaded.memory,
    }
}

fn four_waiter_progress() -> Arc<Vec<AtomicU64>> {
    Arc::new((0..WAITERS).map(|_| AtomicU64::new(0)).collect())
}

/// The handoff must complete: every waiter parks, the releaser signals all
/// four, every waiter resumes, and both joins return. This test documents the
/// turn count the current scheduler charges; it deliberately does not assert
/// the zero-turn target, because no direct mode exists yet (see the module
/// docs and the ignored test below).
#[test]
fn four_waiter_handoff_documents_current_turn_count() {
    let progress = four_waiter_progress();
    let run = run_bounded(&progress);

    assert_eq!(
        run.report.outcome,
        Outcome::Halted,
        "the guest did not finish: outcome {:?}",
        run.report.outcome
    );
    assert_eq!(run.released(), WAITERS, "not every waiter resumed");
    assert_eq!(
        run.out(0),
        0,
        "WaitForMultipleObjects did not join the waiters"
    );
    assert_eq!(run.out(1), 0, "the releaser thread was not joined");

    let turns = run.report.turns;
    eprintln!(
        "[direct-mode-turns] four-waiter handoff completed: turns={turns} \
         instructions={} peak_threads={} (target: turns == 0 with a direct mode)",
        run.report.instructions, run.report.peak_threads
    );

    // True whether or not a direct mode exists: every charged turn dispatches
    // at least one instruction, so turns can never exceed instructions (a
    // future direct mode's turns == 0 satisfies this too).
    assert!(
        turns <= run.report.instructions,
        "turns ({turns}) exceeded instructions ({})",
        run.report.instructions
    );
}

/// The target: once the scheduler gains a direct-execution mode, the same
/// four-waiter handoff must complete with `ScheduleReport::turns == 0`.
/// Ignored today because `scheduler.rs` has no such switch and charges a turn
/// per dispatched slice; un-ignore this when the switch lands.
#[test]
#[ignore = "target: needs a direct mode in scheduler.rs; today every dispatched slice charges a turn"]
fn four_waiter_handoff_targets_zero_scheduler_turns() {
    let progress = four_waiter_progress();
    let run = run_bounded(&progress);

    assert_eq!(
        run.report.outcome,
        Outcome::Halted,
        "the guest did not finish: outcome {:?}",
        run.report.outcome
    );
    assert_eq!(run.released(), WAITERS, "not every waiter resumed");
    assert_eq!(
        run.out(0),
        0,
        "WaitForMultipleObjects did not join the waiters"
    );
    assert_eq!(run.out(1), 0, "the releaser thread was not joined");

    let turns = run.report.turns;
    assert_eq!(
        turns,
        0,
        "the handoff completed, but the scheduler spent {turns} turn(s) \
         (instructions={}, peak_threads={}, outcome={:?}); per-thread state:\n{}",
        run.report.instructions,
        run.report.peak_threads,
        run.report.outcome,
        waiter_states(&progress)
    );
}
