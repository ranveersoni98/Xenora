// SPDX-License-Identifier: GPL-3.0-or-later

//! 1:1 host-thread stress for the all-cores wave executor.
//!
//! Eight guest threads pass one token around a ring for 300 rounds each. A
//! hop waits on one of three mechanisms, chosen by the hop number, then takes
//! a guest spinlock, checks the token arrived in turn and hands the token on:
//!
//! - hop 0 mod 3: a counting semaphore (`WaitForSingleObject`);
//! - hop 1 mod 3: an auto-reset event (`WaitForSingleObject`);
//! - hop 2 mod 3: an addressable guest word (`WaitOnAddress`, woken by the
//!   predecessor's `WakeByAddressSingle`).
//!
//! This is the all-cores configuration with overlap, the main-wave slice and
//! preemptive waits all enabled: object waits then park their wave worker on
//! the release-driven park, while address waits always park on their own
//! guest word. The same run therefore drives the persistent wave pool, host
//! parking and word waits together.
//!
//! Every assertion is an exact, interleaving-independent count. A lost wake
//! leaves a worker blocked forever; a broken spinlock lets two workers enter
//! the critical section at once; a wrong handoff mechanism skips a counter.
//! The whole run executes on a supervisor thread with a wall-clock limit and
//! each guest thread reports its wait target through a host service, so a
//! wedge fails the test with every stuck thread named instead of hanging it.
//!
//! If this passes it is a regression guard: it says no stall was observed in
//! this run, not that the v94 wedge is impossible.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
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
const BUDGET: usize = 30_000_000;

/// Host service the guest calls to record its progress (see the listing).
const REPORT: u64 = 0x6_0000;

/// Guest threads in the ring (matches `WORKERS` in the listing source).
const WORKERS: u64 = 8;
/// Rounds each worker runs (matches `ROUNDS`).
const ROUNDS: u64 = 300;
/// Handoffs the ring must record.
const HOPS: u64 = WORKERS * ROUNDS;
/// Handoffs that use each mechanism. `HOPS` is a multiple of three and the
/// first hop is a semaphore, so each mechanism gets exactly a third.
const PER_MECHANISM: u64 = HOPS / 3;

/// Offsets of `out[]` in the guest's shared block.
const OUT_HOPS: u64 = 0;
const OUT_ERRORS: u64 = 1;
const OUT_SEM_WAITS: u64 = 2;
const OUT_EVENT_WAITS: u64 = 3;
const OUT_JOINED: u64 = 4;
const OUT_COMPLETED: u64 = 5;
const OUT_WORD_WAITS: u64 = 6;
const OUT_WORD_WAKES: u64 = 7;
const OUT_WORD_RETRIES: u64 = 8;

/// Supervisor bound for the run. The scheduler is also bounded by `BUDGET`
/// instructions, but a bookkeeping wedge can spin without charging useful
/// work, so the test gives up after this long.
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(120);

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
/// IMPORT u32 WaitForSingleObject(HANDLE, u32);
/// IMPORT HANDLE CreateEventA(void *, int, int, const char *);
/// IMPORT HANDLE CreateSemaphoreA(void *, int, int, const char *);
/// IMPORT int SetEvent(HANDLE);
/// IMPORT int ReleaseSemaphore(HANDLE, int, int *);
/// IMPORT int CloseHandle(HANDLE);
/// IMPORT int WaitOnAddress(volatile void *, void *, u64, u32);
/// IMPORT void WakeByAddressSingle(void *);
/// #define INFINITE 0xFFFFFFFFu
/// #define THREAD(n) ((void *)(u64)(n))
/// #define WORKERS 8
/// #define ROUNDS 300
/// struct stress_shared {
///     volatile u64 out[12];
///     volatile u64 lock;
///     volatile u64 turn;
///     volatile u64 hops;
///     volatile u64 errors;
///     volatile u64 sem_waits;
///     volatile u64 event_waits;
///     volatile u64 word_waits;
///     volatile u64 word_wakes;
///     volatile u64 word_retries;
///     volatile u64 slots[WORKERS];
///     volatile u32 words[WORKERS];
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
///     for (u64 round = 0; round < ROUNDS; round++) {
///         u64 hop = round * WORKERS + index;
///         u64 kind = hop % 3;
///         REPORT(index, 1, (round << 2) | kind);
///         u64 retries = 0;
///         if (kind == 0) {
///             if (WaitForSingleObject(S->sem[index], INFINITE) != 0) S->errors++;
///         } else if (kind == 1) {
///             if (WaitForSingleObject(S->event[index], INFINITE) != 0) S->errors++;
///         } else {
///             u32 expected = __atomic_load_n(&S->words[index], __ATOMIC_ACQUIRE);
///             while (__atomic_load_n(&S->words[index], __ATOMIC_ACQUIRE) == expected) {
///                 if (WaitOnAddress(&S->words[index], &expected, 4, INFINITE) == 0) {
///                     S->errors++;
///                     break;
///                 }
///                 retries++;
///             }
///         }
///         REPORT(index, 2, (round << 2) | kind);
///         lock_acquire();
///         if (S->turn != index) S->errors++;
///         if (kind == 0) S->sem_waits++;
///         else if (kind == 1) S->event_waits++;
///         else S->word_waits++;
///         S->word_retries += retries;
///         S->hops++;
///         S->slots[index]++;
///         S->turn = (index + 1) % WORKERS;
///         u64 done = S->hops;
///         if (done < (u64)WORKERS * ROUNDS) {
///             u64 next = (index + 1) % WORKERS;
///             u64 next_kind = (hop + 1) % 3;
///             if (next_kind == 0) ReleaseSemaphore(S->sem[next], 1, 0);
///             else if (next_kind == 1) SetEvent(S->event[next]);
///             else {
///                 __atomic_store_n(&S->words[next], (u32)(hop + 2), __ATOMIC_RELEASE);
///                 WakeByAddressSingle((void *)&S->words[next]);
///                 S->word_wakes++;
///             }
///         }
///         lock_release();
///         REPORT(index, 3, round);
///     }
///     REPORT(index, 4, ROUNDS);
///     return 0;
/// }
/// void main_stress(void) {
///     for (u64 i = 0; i < WORKERS; i++) {
///         S->sem[i] = CreateSemaphoreA(0, 0, 1, 0);
///         S->event[i] = CreateEventA(0, 0, 0, 0);
///         S->words[i] = 0;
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
///     S->out[6] = S->word_waits;
///     S->out[7] = S->word_wakes;
///     S->out[8] = S->word_retries;
/// }
/// ```
const LISTING: &str = r#"entry main_stress 0
import CreateSemaphoreA 19
import CreateEventA 26
import CreateThread 102
import ReleaseSemaphore 175
import WaitForSingleObject 182
import CloseHandle 227
import SetEvent 495
import WaitForSingleObject 652
import WaitOnAddress 742
import ReleaseSemaphore 1029
import WakeByAddressSingle 1050
code 41565657534883ec38bb8801050031f6488b3d000000004c8b35000000006690
code 31c931d241b8010000004531c9ffd7488944f38031c931d24531c04531c941ff
code d6488944f3c0c784b360ffffff0000000048ffc64883fe0875c631f6488d3d3d
code 0100004c8b3500000000660f1f44000048c744242800000000c7442420000000
code 0031c931d24989f84989f141ffd6488904f348ffc64883fe0875d5488b0c2508
code 01050031f6ba010000004531c0ff1500000000488b3d00000000660f1f440000
code 488b0cf3baffffffffffd789c0480104252000050048ffc64883fe0875e231f6
code 488b3d00000000660f1f840000000000488b84f320ffffff4801042528000500
code 488b0cf3ffd7488b4cf380ffd7488b4cf3c0ffd748ffc64883fe0875d3488b04
code 25700005004889042500000500488b0425780005004889042508000500488b04
code 25800005004889042510000500488b0425880005004889042518000500488b04
code 25900005004889042530000500488b0425980005004889042538000500488b04
code 25a000050048890425400005004883c4385b5f5e415ec3660f1f840000000000
code 4157415641554154565755534883ec384889ce41bfe8000500488d3c8de80005
code 008d410183e0074889442428488d0485e800050048894424304531f6bd010000
code 00eb47488b442428498b4cc760ff1500000000666666662e0f1f840000000000
code 48c704256000050000000000ba030000004889f14d89f041ffd549ffc64981fe
code 2c0100000f840e0200004a8d1cf64889d848b9abaaaaaaaaaaaaaa48f7e148d1
code ea488d04524989dc4929c4b8000006004f8d2cb4ba010000004889f14d89e8ff
code d04d85e4741a4983fc017544498b4cf760eb12666666662e0f1f840000000000
code 498b4cf720baffffffffff150000000085c0746c48ff0425780005004531ffeb
code 626666666666662e0f1f8400000000008b07894424248b073b44242475424531
code ff6666666666662e0f1f84000000000041b8040000004889f9488d54242441b9
code ffffffffff150000000085c00f843901000049ffc78b073b44242474d3eb0490
code 4531ffba020000004889f14d89e841bd0000060041ffd5660f1f840000000000
code 31c0f0480fb12c25600005007412488b0425600005004885c075f3ebe30f1f00
code 488b0425680005004839f0740848ff0425780005004d85e474164983fc017520
code 48ff042588000500eb1e660f1f44000048ff042580000500eb0e660f1f440000
code 48ff0425900005004c013c25a000050048ff04257000050041bfe800050049ff
code 44f7c0488b4424284889042568000500488b042570000500483d5f0900000f87
code 3cfeffff488d4b014889c848baabaaaaaaaaaaaaaa48f7e248d1ea488d045248
code 29c14883f9010f84f7fdffff4885c9751d488b442428498b4cc720ba01000000
code 4531c0ff1500000000e9f2fdffff83c302488b4c24308919ff150000000048ff
code 042598000500e9d5fdffff48ff042578000500e9cbfeffffb800000600ba0400
code 000041b82c0100004889f1ffd031c04883c4385b5d5f5e415c415d415e415fc3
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
    /// Address-wait slices that parked on their own guest word.
    word_parked: usize,
}

impl Run {
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }

    fn halted(self) -> Self {
        eprintln!(
            "scheduler: parallel slices={} waves={} host-parked={} word-parked={} turns={} \
             instructions={} hops={} errors={} sem-waits={} event-waits={} word-waits={} \
             word-wakes={} word-retries={} joined={} completed={}",
            self.parallel,
            self.waves,
            self.host_parked,
            self.word_parked,
            self.report.turns,
            self.report.instructions,
            self.out(OUT_HOPS),
            self.out(OUT_ERRORS),
            self.out(OUT_SEM_WAITS),
            self.out(OUT_EVENT_WAITS),
            self.out(OUT_WORD_WAITS),
            self.out(OUT_WORD_WAKES),
            self.out(OUT_WORD_RETRIES),
            self.out(OUT_JOINED),
            self.out(OUT_COMPLETED),
        );
        assert_eq!(
            self.report.outcome,
            Outcome::Halted,
            "the guest did not finish: a thread was left blocked after its object \
             or word was signaled (hops={}, errors={}, sem-waits={}, event-waits={}, \
             word-waits={}, word-wakes={}, parallel={}, parked={}, word-parked={}, \
             waves={})",
            self.out(OUT_HOPS),
            self.out(OUT_ERRORS),
            self.out(OUT_SEM_WAITS),
            self.out(OUT_EVENT_WAITS),
            self.out(OUT_WORD_WAITS),
            self.out(OUT_WORD_WAKES),
            self.parallel,
            self.host_parked,
            self.word_parked,
            self.waves,
        );
        self
    }
}

/// Packed progress of one guest thread: phase in the high 32 bits, the round
/// in the middle 16 and the wait mechanism in the low 16. Written by the
/// guest's `REPORT` service and read by the supervisor if the run wedges.
fn pack(phase: u64, round: u64, target: u64) -> u64 {
    (phase << 32) | ((round & 0xFFFF) << 16) | (target & 0xFFFF)
}

fn describe(packed: u64) -> String {
    let phase = packed >> 32;
    let round = (packed >> 16) & 0xFFFF;
    let target = packed & 0xFFFF;
    let kind = match target & 3 {
        0 => "semaphore",
        1 => "event",
        2 => "address word",
        _ => "unknown",
    };
    match phase {
        0 => "not started".to_owned(),
        1 => format!("blocked entering {kind} wait (round {round})"),
        2 => format!("runnable after {kind} wait (round {round})"),
        3 => format!("runnable after handoff (round {round})"),
        4 => format!("finished {round} rounds"),
        other => format!("unknown phase {other} (round {round}, target {target})"),
    }
}

/// Run the guest under the all-cores configuration on a worker thread and
/// fail (rather than hang) if it does not return within [`SUPERVISOR_TIMEOUT`].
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
        let value = cpu.get(Register::R8);
        if let Some(slot) = progress.get(index) {
            // Phase 1 carries `(round << 2) | kind`; phase 2 repeats it; phase 3
            // carries the completed round and phase 4 the final round count.
            let (round, target) = match phase {
                1 | 2 => (value >> 2, value & 3),
                3 | 4 => (value, 0),
                _ => (value, value),
            };
            slot.store(pack(phase, round, target), Ordering::Relaxed);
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
        word_parked: scheduler.word_parked_slices(),
    }
}

/// Latch the all-cores configuration for this binary: concurrent per-thread
/// engines, parallel waves, the main guest thread admitted as a wave slice and
/// preemptive host parking of blocked object waits. The wave has no width cap,
/// so every runnable guest thread is dispatched together. Address waits park
/// on their own word regardless of the last switch.
fn latch_all_cores_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: this binary has a single test and the supervisor worker is
        // spawned only after this returns, so no other thread reads or writes
        // the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

/// Eight guest threads hand a token around for 2400 hops, rotating between a
/// semaphore, an auto-reset event and an addressable word under one spinlock.
/// Exact counters prove every handoff woke exactly its waiter and no two
/// workers entered the critical section at once; the same run must also show
/// parallel slices, host-parked slices and word-parked slices.
#[test]
fn one_to_one_threads_hand_off_through_objects_and_words() {
    latch_all_cores_environment();
    let started = Instant::now();
    let run = run_with("main_stress").halted();
    let elapsed = started.elapsed();
    // The supervisor only fires at 120 s; a stalled wave barrier used to sit
    // just under it. The ring finishes far sooner, so this catches a return of
    // the barrier stall without waiting for the supervisor.
    assert!(
        elapsed < Duration::from_secs(30),
        "the all-cores run took {elapsed:?}, so a wave barrier stalled again"
    );
    assert!(
        run.parallel > 0,
        "the all-cores scheduler never overlapped two slices, so the handoff contention was not exercised"
    );
    assert!(run.waves > 0, "no wave was dispatched through the pool");
    assert!(
        run.host_parked > 0,
        "no host worker parked, so preemptive object parking was not exercised"
    );
    assert!(
        run.word_parked > 0,
        "no slice parked on an address word, so word waits were not exercised"
    );
    assert!(
        run.host_parked > run.word_parked,
        "every host park was a word park (host-parked={}, word-parked={}), so object waits never parked",
        run.host_parked,
        run.word_parked
    );
    assert_eq!(run.out(OUT_HOPS), HOPS, "lost ring hops");
    assert_eq!(
        run.out(OUT_ERRORS),
        0,
        "a worker saw the token out of turn or a wait failed"
    );
    assert_eq!(
        run.out(OUT_SEM_WAITS),
        PER_MECHANISM,
        "semaphore handoffs diverged"
    );
    assert_eq!(
        run.out(OUT_EVENT_WAITS),
        PER_MECHANISM,
        "event handoffs diverged"
    );
    assert_eq!(
        run.out(OUT_WORD_WAITS),
        PER_MECHANISM,
        "address-word handoffs diverged"
    );
    assert_eq!(
        run.out(OUT_WORD_WAKES),
        PER_MECHANISM,
        "address-word wakes diverged"
    );
    assert_eq!(run.out(OUT_JOINED), 0, "main did not join every worker");
    assert_eq!(
        run.out(OUT_COMPLETED),
        HOPS,
        "a worker ran a different number of rounds"
    );
}
