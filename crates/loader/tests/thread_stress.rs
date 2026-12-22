// SPDX-License-Identifier: GPL-3.0-or-later

//! Sustained multi-thread handoff stress for the default all-cores scheduler.
//!
//! Twelve guest threads pass one token around a ring for 600 rounds each
//! (7200 hops). Every hop waits on that worker's own object pair - a
//! semaphore for even hops, an auto-reset event for odd hops - then takes a
//! guest spinlock built from a compare-exchange, checks the token arrived in
//! turn, bumps the shared counters and hands the token on. A lost wakeup
//! leaves a worker blocked forever, and a broken lock lets two workers in at
//! once; either makes the exact counters below impossible.
//!
//! This binary deliberately leaves every all-cores switch at its default: it
//! only selects `XENORA_THREADS=concurrent` and removes the pair, wave and
//! slice-width overrides. The workload runs on a worker thread supervised by a
//! wall-clock timeout. If the run wedges, the supervisor prints each guest
//! thread's last recorded state and wait target (the guest reports progress
//! through a registered host service), so a hang names the stuck threads
//! instead of hanging the test.
//!
//! This is a regression guard, not a reproduction: it asserts the run
//! completes, so it only says "no stall was observed in this run".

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

/// Host service the guest calls to record its progress (see the listing).
const REPORT: u64 = 0x6_0000;

/// Guest threads in the ring (matches `WORKERS` in the listing source).
const WORKERS: u64 = 12;
/// Rounds each worker runs (matches `ROUNDS`).
const ROUNDS: u64 = 600;
/// Handoffs the ring must record.
const HOPS: u64 = WORKERS * ROUNDS;
/// Even hops use a semaphore, odd hops an auto-reset event.
const SEM_WAITS: u64 = HOPS / 2;
const EVENT_WAITS: u64 = HOPS / 2;

/// Offsets of `out[]` in the guest's shared block.
const OUT_HOPS: u64 = 0;
const OUT_ERRORS: u64 = 1;
const OUT_SEM_WAITS: u64 = 2;
const OUT_EVENT_WAITS: u64 = 3;
const OUT_JOINED: u64 = 4;
const OUT_COMPLETED: u64 = 5;

/// Supervisor bound for the run. The scheduler is also bounded by `BUDGET`
/// instructions, but a bookkeeping wedge can spin without charging useful
/// work, so the test gives up after this long.
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(100);

/// `main_stress` plus its workers, compiled by
/// `crates/loader/tests/threads/compile.py` from this source:
///
/// ```c
/// typedef unsigned long long u64;
/// typedef unsigned int u32;
/// typedef void *HANDLE;
/// typedef u32 (*START)(void *);
/// #define IMPORT __declspec(dllimport)
/// IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
/// IMPORT u32 WaitForMultipleObjects(u32, const HANDLE *, int, u32);
/// IMPORT u32 WaitForSingleObject(HANDLE, u32);
/// IMPORT HANDLE CreateEventA(void *, int, int, const char *);
/// IMPORT HANDLE CreateSemaphoreA(void *, int, int, const char *);
/// IMPORT int SetEvent(HANDLE);
/// IMPORT int ReleaseSemaphore(HANDLE, int, int *);
/// IMPORT int CloseHandle(HANDLE);
/// #define INFINITE 0xFFFFFFFFu
/// #define THREAD(n) ((void *)(u64)(n))
/// #define WORKERS 12
/// #define ROUNDS 600
/// struct stress_shared {
///     volatile u64 out[8];
///     volatile u64 lock;
///     volatile u64 turn;
///     volatile u64 hops;
///     volatile u64 errors;
///     volatile u64 sem_waits;
///     volatile u64 event_waits;
///     volatile u64 slots[WORKERS];
///     HANDLE sem[WORKERS];
///     HANDLE event[WORKERS];
///     HANDLE threads[WORKERS];
/// };
/// #define S ((struct stress_shared *)0x50000)
/// #define REPORT ((void (*)(u64, u64, u64))0x60000)
/// static void lock_acquire(void) {
///     for (;;) {
///         u64 expected = 0;
///         if (__atomic_compare_exchange_n(&S->lock, &expected, 1, 0,
///                                         __ATOMIC_ACQUIRE, __ATOMIC_RELAXED))
///             return;
///         while (S->lock) {}
///     }
/// }
/// static void lock_release(void) {
///     __atomic_store_n(&S->lock, 0, __ATOMIC_RELEASE);
/// }
/// static u32 worker(void *parameter) {
///     u64 index = (u64)parameter;
///     HANDLE waits[2];
///     waits[0] = S->sem[index];
///     waits[1] = S->event[index];
///     for (u64 round = 0; round < ROUNDS; round++) {
///         u64 hop = round * WORKERS + index;
///         REPORT(index, 1, round);
///         u32 which = WaitForMultipleObjects(2, waits, 0, INFINITE);
///         REPORT(index, 2, which);
///         lock_acquire();
///         if (S->turn != index) S->errors++;
///         S->hops++;
///         if (which == 0) S->sem_waits++;
///         else if (which == 1) S->event_waits++;
///         else S->errors++;
///         S->turn = (index + 1) % WORKERS;
///         S->slots[index]++;
///         lock_release();
///         u64 next_hop = hop + 1;
///         u64 next = (index + 1) % WORKERS;
///         if ((next_hop & 1) == 0) ReleaseSemaphore(S->sem[next], 1, 0);
///         else SetEvent(S->event[next]);
///     }
///     REPORT(index, 3, ROUNDS);
///     return 0;
/// }
/// void main_stress(void) {
///     for (u64 i = 0; i < WORKERS; i++) {
///         S->sem[i] = CreateSemaphoreA(0, 0, 1, 0);
///         S->event[i] = CreateEventA(0, 0, 0, 0);
///     }
///     for (u64 i = 0; i < WORKERS; i++)
///         S->threads[i] = CreateThread(0, 0, worker, THREAD(i), 0, 0);
///     ReleaseSemaphore(S->sem[0], 1, 0);
///     for (u64 i = 0; i < WORKERS; i++)
///         S->out[4] += WaitForSingleObject(S->threads[i], INFINITE);
///     for (u64 i = 0; i < WORKERS; i++) {
///         S->out[5] += S->slots[i];
///         CloseHandle(S->threads[i]);
///         CloseHandle(S->sem[i]);
///         CloseHandle(S->event[i]);
///     }
///     S->out[0] = S->hops;
///     S->out[1] = S->errors;
///     S->out[2] = S->sem_waits;
///     S->out[3] = S->event_waits;
/// }
/// ```
const LISTING: &str = r#"entry main_stress 0
import CreateSemaphoreA 19
import CreateEventA 26
import CreateThread 94
import ReleaseSemaphore 175
import WaitForSingleObject 182
import CloseHandle 227
import WaitForMultipleObjects 474
import SetEvent 487
import ReleaseSemaphore 713
code 41565657534883ec38bb9001050031f6488b3d000000004c8b35000000006690
code 31c931d241b8010000004531c9ffd7488984f340ffffff31c931d24531c04531
code c941ffd6488944f3a048ffc64883fe0c75ce31f6488d3d150100004c8b350000
code 000066666666662e0f1f84000000000048c744242800000000c7442420000000
code 0031c931d24989f84989f141ffd6488904f348ffc64883fe0c75d5488b0c25d0
code 00050031f6ba010000004531c0ff1500000000488b3d00000000660f1f440000
code 488b0cf3baffffffffffd789c0480104252000050048ffc64883fe0c75e231f6
code 488b3d00000000660f1f840000000000488b84f3e0feffff4801042528000500
code 488b0cf3ffd7488b8cf340ffffffffd7488b4cf3a0ffd748ffc64883fe0c75d0
code 488b0425500005004889042500000500488b0425580005004889042508000500
code 488b0425600005004889042510000500488b0425680005004889042518000500
code 4883c4385b5f5e415ec3660f1f4400004157415641554154565755534883ec38
code 4889ce41bed0000500488b04cdd00005004889442420488b04cd300105004889
code 442428488d410148b9abaaaaaaaaaaaaaa48f7e148d1ea4883e2fc488d045248
code f7d84c8d3c0649ffc731ff41bc0100000041bd00000600488b1d00000000eb1b
code 4b8b4cfe60ff150000000048ffc74881ff580200000f84d7000000ba01000000
code 4889f14989f841ffd5b902000000488d5424204531c041b9ffffffffffd389c5
code 4189c0ba020000004889f141ffd5669031c0f04c0fb12425400005007412488b
code 0425400005004885c075f3ebe30f1f00488b0425480005004839f0740848ff04
code 255800050048ff04255000050083fd01740e85ed751a48ff042560000500eb18
code 48ff042568000500eb0e660f1f44000048ff0425580005004c893c2548000500
code 49ff44f6a048c70425400005000000000040f6c6010f8425ffffff4b8b0cfeba
code 010000004531c0ff1500000000e919ffffffb800000600ba0300000041b85802
code 00004889f1ffd031c04883c4385b5d5f5e415c415d415e415fc3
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
    memory: GuestMemory,
    /// Slices dispatched in parallel (see `Scheduler::parallel_slices`).
    parallel: usize,
    /// Waves dispatched through the persistent pool.
    waves: usize,
    /// Slices whose host worker parked on a wait.
    host_parked: usize,
}

impl Run {
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }

    fn halted(self) -> Self {
        eprintln!(
            "scheduler: parallel slices={} waves={} host-parked={} turns={} instructions={} \
             hops={} errors={} sem-waits={} event-waits={} joined={} completed={}",
            self.parallel,
            self.waves,
            self.host_parked,
            self.report.turns,
            self.report.instructions,
            self.out(OUT_HOPS),
            self.out(OUT_ERRORS),
            self.out(OUT_SEM_WAITS),
            self.out(OUT_EVENT_WAITS),
            self.out(OUT_JOINED),
            self.out(OUT_COMPLETED),
        );
        assert_eq!(
            self.report.outcome,
            Outcome::Halted,
            "the guest did not finish: a thread was left blocked after its object \
             was signaled (hops={}, errors={}, sem-waits={}, event-waits={}, \
             parallel={}, parked={}, waves={})",
            self.out(OUT_HOPS),
            self.out(OUT_ERRORS),
            self.out(OUT_SEM_WAITS),
            self.out(OUT_EVENT_WAITS),
            self.parallel,
            self.host_parked,
            self.waves,
        );
        self
    }
}

/// Packed progress of one guest thread: phase in the high 32 bits, round in
/// the middle 16 and the wait target in the low 16. Written by the guest's
/// `REPORT` service and read by the supervisor if the run wedges.
fn pack(phase: u64, round: u64, target: u64) -> u64 {
    (phase << 32) | ((round & 0xFFFF) << 16) | (target & 0xFFFF)
}

fn describe(packed: u64) -> String {
    let phase = packed >> 32;
    let round = (packed >> 16) & 0xFFFF;
    let target = packed & 0xFFFF;
    match phase {
        0 => "not started".to_owned(),
        1 => format!(
            "blocked in handoff wait on {} (round {round})",
            if target == 0 { "semaphore" } else { "event" }
        ),
        2 => format!(
            "runnable, spinning for the guest spinlock after object index {target} (round {round})"
        ),
        3 => format!("finished {round} rounds"),
        other => format!("unknown phase {other} (round {round}, target {target})"),
    }
}

/// Run the guest under the all-cores defaults on a worker thread and fail
/// (rather than hang) if it does not return within [`SUPERVISOR_TIMEOUT`].
fn run_with(main: &'static str) -> Run {
    let progress: Arc<Vec<AtomicU64>> = Arc::new((0..WORKERS).map(|_| AtomicU64::new(0)).collect());
    let (sender, receiver) = mpsc::channel();
    let reported = Arc::clone(&progress);
    std::thread::spawn(move || {
        let _ = sender.send(run_guest(main, reported));
    });
    match receiver.recv_timeout(SUPERVISOR_TIMEOUT) {
        Ok(run) => run,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let states: Vec<String> = progress
                .iter()
                .enumerate()
                .map(|(index, packed)| {
                    format!(
                        "worker {index}: {}",
                        describe(packed.load(Ordering::Relaxed))
                    )
                })
                .collect();
            panic!(
                "supervisor: the all-cores run of {main} did not return within \
                 {SUPERVISOR_TIMEOUT:?}: the scheduler is wedged. Last recorded guest state:\n{}",
                states.join("\n")
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("supervisor: the {main} worker thread panicked before returning a result")
        }
    }
}

fn run_guest(main: &'static str, progress: Arc<Vec<AtomicU64>>) -> Run {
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
    engine.register_service(REPORT, move |cpu, memory| {
        let index = cpu.get(Register::Rcx) as usize;
        let phase = cpu.get(Register::Rdx);
        let target = cpu.get(Register::R8);
        if let Some(slot) = progress.get(index) {
            // Phase 1 reports the round (the wait object follows from the hop
            // parity); phase 2 reports which object the wait returned, so the
            // round is carried forward from the last report; phase 3 reports
            // the final round count.
            let previous = slot.load(Ordering::Relaxed);
            let (round, wait_target) = match phase {
                1 => (target, (target * WORKERS + index as u64) & 1),
                2 => ((previous >> 16) & 0xFFFF, target),
                3 => (target, 0),
                _ => (target, target),
            };
            slot.store(pack(phase, round, wait_target), Ordering::Relaxed);
        }
        let rsp = cpu.get(Register::Rsp);
        cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        cpu.set(Register::Rsp, rsp + 8);
        Ok(())
    });
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let report = scheduler.run(&mut engine, memory, &cpu, BUDGET).unwrap();
    Run {
        report,
        memory: loaded.memory,
        parallel: scheduler.parallel_slices(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
    }
}

/// Select the concurrent executor and leave every all-cores switch at its
/// default: no pair, main-wave or slice-width override. This is the default
/// configuration, made independent of the launching shell.
fn latch_all_cores_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: this binary has a single test and the supervisor worker is
        // spawned only after this returns, so no other thread reads or writes
        // the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::remove_var("XENORA_CONCURRENT_PAIR");
            std::env::remove_var("XENORA_MAIN_WAVE_SLICE");
            std::env::remove_var("XENORA_CONCURRENT_SLICES");
            std::env::remove_var("XENORA_PREEMPTIVE_WAITS");
        }
    });
}

/// Twelve guest threads hand a token around under one spinlock for 7200
/// hops, alternating semaphore and event handoffs. Exact counters prove every
/// handoff woke exactly its waiter and no two workers entered the critical
/// section at once; a stall cannot halt the run at all.
#[test]
fn many_guest_threads_hand_off_without_stalling() {
    latch_all_cores_environment();
    let run = run_with("main_stress").halted();
    assert!(
        run.parallel > 0,
        "the all-cores scheduler never overlapped two slices, so the handoff contention was not exercised"
    );
    assert_eq!(run.out(OUT_HOPS), HOPS, "lost ring hops");
    assert_eq!(
        run.out(OUT_ERRORS),
        0,
        "a worker saw the token out of turn or woke on neither object"
    );
    assert_eq!(
        run.out(OUT_SEM_WAITS),
        SEM_WAITS,
        "semaphore handoffs diverged"
    );
    assert_eq!(
        run.out(OUT_EVENT_WAITS),
        EVENT_WAITS,
        "event handoffs diverged"
    );
    assert_eq!(run.out(OUT_JOINED), 0, "main did not join every worker");
    assert_eq!(
        run.out(OUT_COMPLETED),
        HOPS,
        "a worker ran a different number of rounds"
    );
}
