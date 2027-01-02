// SPDX-License-Identifier: GPL-3.0-or-later

//! Serialized 1:1 host-park stress for the all-cores wave executor.
//!
//! The ordinary 1:1 stress lets eight workers race around a token ring, so
//! every handoff interleaves with several others and a wedge is
//! timing-dependent. This variant removes that freedom: each of three pairs
//! passes one token back and forth in a fixed order, so a pair has exactly one
//! runnable side at a time and every hop is one park followed by one wake and
//! one drain:
//!
//! - pair 0 hands off through a counting semaphore (`WaitForSingleObject`);
//! - pair 1 through an auto-reset event (`WaitForSingleObject`);
//! - pair 2 through an addressable guest word (`WaitOnAddress`, woken by the
//!   partner's store plus `WakeByAddressSingle`).
//!
//! With three pairs, a wave still dispatches one runnable slice per pair
//! (three slices) while the partners are parked, so the park/wake/drain
//! sequence of each pair is serialized without collapsing the run to the
//! cooperative single-slice path. The guest verifies the fixed handoff order
//! (a side only runs when the token says so) and counts every hop, so a lost
//! wake stalls a pair and a broken handoff increments the error count.
//!
//! The run executes on a helper thread under a bounded supervisor. Each
//! worker reports its phase, round and wait mechanism, and on timeout the
//! supervisor prints every worker's last report plus the scheduler's
//! lock-free counters. `XENORA_CIX_SCHED_TRACE=1` additionally starts the
//! scheduler's own bookkeeping watchdog, which reads the thread table and the
//! host-parked set from a separate thread and prints the ready-queue /
//! host_parked snapshot when the violating shape persists, so a wedge inside a
//! dispatched wave (where the turn loop no longer returns) still leaves the
//! queue snapshot in the log.
//!
//! A pass is a regression guard: it says this serialized shape did not stall in
//! this run, not that the all-cores wedge is impossible.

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

/// Pairs in the ring and rounds each side runs (matches the listing source).
const PAIRS: u64 = 3;
const ROUNDS: u64 = 1200;
const WORKERS: u64 = PAIRS * 2;
/// Handoffs the ring must record: every side of every pair, every round.
const HOPS: u64 = WORKERS * ROUNDS;

/// Offsets of `out[]`/fields in the guest's shared block.
const OUT_HOPS: u64 = 0;
const OUT_ERRORS: u64 = 1;
const OUT_JOINED: u64 = 4;
const OUT_COMPLETED: u64 = 5;

/// Supervisor bound for the run. The scheduler is also bounded by `BUDGET`
/// instructions, but a bookkeeping wedge can spin without charging useful
/// work, so the test gives up after this long.
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(120);

/// `main_serialized` plus its workers, compiled by the repository's guest
/// listing tool (clang, the same freestanding flags as `threads/compile.py`)
/// from this source:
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
/// #define PAIRS 3
/// #define ROUNDS 1200
/// struct serialized_shared {
///     volatile u64 out[16];
///     volatile u64 errors;
///     volatile u64 hops;
///     volatile u64 turn[PAIRS];
///     volatile u64 slots[PAIRS * 2];
///     volatile u32 words[PAIRS][2];
///     HANDLE sem[PAIRS][2];
///     HANDLE event[PAIRS][2];
///     HANDLE threads[PAIRS * 2];
/// };
/// #define S ((struct serialized_shared *)0x50000)
/// #define REPORT ((void (*)(u64, u64, u64))0x60000)
///
/// /* One mechanism per pair, fixed for the whole run: pair 0 a semaphore,
///    pair 1 an auto-reset event, pair 2 an addressable guest word. */
/// static void signal_next(int pair, int next) {
///     if (pair == 0) {
///         ReleaseSemaphore(S->sem[pair][next], 1, 0);
///     } else if (pair == 1) {
///         SetEvent(S->event[pair][next]);
///     } else {
///         __atomic_add_fetch(&S->words[pair][next], 1, __ATOMIC_RELEASE);
///         WakeByAddressSingle((void *)&S->words[pair][next]);
///     }
/// }
///
/// static u32 worker(void *parameter) {
///     u64 index = (u64)parameter;
///     int pair = (int)(index >> 1);
///     int side = (int)(index & 1);
///     u32 seen = 0;
///     for (u64 round = 0; round < ROUNDS; round++) {
///         REPORT(index, 1, round);
///         /* The first side of a pair starts holding the token, so its first
///            round has no wait; every later round (both sides) consumes exactly
///            one handoff from its partner. That keeps the first wave free of an
///            already-satisfied wait. */
///         if (round != 0 || side != 0) {
///             if (pair == 0) {
///                 if (WaitForSingleObject(S->sem[pair][side], INFINITE) != 0)
///                     __atomic_add_fetch(&S->errors, 1, __ATOMIC_RELAXED);
///             } else if (pair == 1) {
///                 if (WaitForSingleObject(S->event[pair][side], INFINITE) != 0)
///                     __atomic_add_fetch(&S->errors, 1, __ATOMIC_RELAXED);
///             } else {
///                 while (__atomic_load_n(&S->words[pair][side], __ATOMIC_ACQUIRE) == seen) {
///                     if (WaitOnAddress(&S->words[pair][side], &seen, 4, INFINITE) == 0) {
///                         __atomic_add_fetch(&S->errors, 1, __ATOMIC_RELAXED);
///                         break;
///                     }
///                 }
///                 seen = __atomic_load_n(&S->words[pair][side], __ATOMIC_ACQUIRE);
///             }
///         }
///         REPORT(index, 2, round);
///         if (__atomic_load_n(&S->turn[pair], __ATOMIC_ACQUIRE) != (u64)side)
///             __atomic_add_fetch(&S->errors, 1, __ATOMIC_RELAXED);
///         __atomic_add_fetch(&S->slots[index], 1, __ATOMIC_RELAXED);
///         __atomic_add_fetch(&S->hops, 1, __ATOMIC_RELAXED);
///         int next = side ^ 1;
///         __atomic_store_n(&S->turn[pair], (u64)next, __ATOMIC_RELEASE);
///         signal_next(pair, next);
///         REPORT(index, 3, round);
///     }
///     REPORT(index, 4, ROUNDS);
///     return 0;
/// }
///
/// void main_serialized(void) {
///     for (int pair = 0; pair < PAIRS; pair++) {
///         for (int side = 0; side < 2; side++) {
///             S->sem[pair][side] = CreateSemaphoreA(0, 0, 1, 0);
///             S->event[pair][side] = CreateEventA(0, 0, 0, 0);
///             S->words[pair][side] = 0;
///         }
///         S->turn[pair] = 0;
///     }
///     for (int i = 0; i < PAIRS * 2; i++)
///         S->threads[i] = CreateThread(0, 0, worker, THREAD(i), 0, 0);
///     /* No pre-signal: side 0 of each pair holds the first token. */
///     for (int i = 0; i < PAIRS * 2; i++) {
///         S->out[4] += WaitForSingleObject(S->threads[i], INFINITE);
///         CloseHandle(S->threads[i]);
///     }
///     for (int pair = 0; pair < PAIRS; pair++) {
///         for (int side = 0; side < 2; side++) {
///             CloseHandle(S->sem[pair][side]);
///             CloseHandle(S->event[pair][side]);
///         }
///     }
///     S->out[0] = S->hops;
///     S->out[1] = S->errors;
///     for (int i = 0; i < PAIRS * 2; i++) S->out[5] += S->slots[i];
/// }
/// ```
const LISTING: &str = r#"entry main_serialized 0
import CreateSemaphoreA 43
import CreateEventA 50
import CreateThread 179
import WaitForSingleObject 240
import CloseHandle 247
import SetEvent 588
import WaitOnAddress 716
import WaitForSingleObject 753
import ReleaseSemaphore 869
import WakeByAddressSingle 890
code 4157415641554154565755534883ec38bef0000500bf2001050041bed8000500
code bb500105004531ff4c8b25000000004c8b2d00000000662e0f1f840000000000
code 31ed66666666662e0f1f84000000000031c931d241b8010000004531c941ffd4
code 488904ee31c931d24531c04531c941ffd5488904ef41c704ae0000000048ffc5
code 4883fd0174ca4ac784fb40ffffff0000000049ffc74883c6104883c7104983c6
code 084983ff03759931f6488d3d200100004c8b3500000000660f1f840000000000
code 48c744242800000000c74424200000000031c931d24989f84989f141ffd64889
code 04f348ffc64883fe0675d531ff4c8b3500000000488b35000000000f1f440000
code 488b0cfbbaffffffff41ffd689c04801042520000500488b0cfbffd648ffc748
code 83ff0675dbbff000050041be200105004531ff666666662e0f1f840000000000
code 4531e4666666662e0f1f8400000000004a8b0ce7ffd64b8b0ce6ffd649ffc449
code 83fc0174eb49ffc74883c7104983c6104983ff0375ca488b0425880005004889
code 042500000500488b042580000500488904250800050031c00f1f840000000000
code 488b8cc358ffffff48010c252800050048ffc04883f80675e74883c4385b5d5f
code 5e415c415d415e415fc3660f1f4400004157415641554154565755534883ec38
code 4889ce41bcd80005004989cd49d1ed89f583e501c7442424000000004963dd8d
code 04ad00000000488d3cd84881c7d800050089e883f0014889442428c1e002488d
code 04d84805d800050048894424304531f6eb3c66666666662e0f1f840000000000
code 488b442428498b4cc458ff1500000000ba030000004889f14d89f041ffd749ff
code c64981feb00400000f841501000085edb800000600410f94c7ba010000004889
code f14d89f0ffd04d85f60f94c04184c775714585ed744f4183fd014c8d7c242475
code 0f498b4cec58eb420f1f8400000000008b073b442424752541b8040000004889
code f94c89fa41b9ffffffffff150000000085c075dcf048ff0425800005008b0789
code 442424eb1d498b4cec18baffffffffff150000000085c07409f048ff04258000
code 0500ba020000004889f14d89f041bf0000060041ffd7498b44dcb84839e87409
code f048ff042580000500f049ff44f4d0f048ff042588000500488b442428498944
code dcb84183fd010f84f4feffff4585ed751f488b442428498b4cc418ba01000000
code 4531c0ff1500000000e9e2feffff6690488b4c2430f0ff01ff1500000000e9cd
code feffffb800000600ba0400000041b8b00400004889f1ffd031c04883c4385b5d
code 5f5e415c415d415e415fc3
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
    /// Slices dispatched in parallel waves.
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
}

/// Packed progress of one guest thread: phase in the high 32 bits, the round
/// in the middle 16 and the wait mechanism in the low 16. Written by the
/// guest's `REPORT` service and read by the supervisor if the run wedges.
fn pack(phase: u64, round: u64, target: u64) -> u64 {
    (phase << 32) | ((round & 0xFFFF) << 16) | (target & 0xFFFF)
}

fn describe(index: usize, packed: u64) -> String {
    let phase = packed >> 32;
    let round = (packed >> 16) & 0xFFFF;
    let pair = index as u64 / 2;
    let side = index as u64 % 2;
    let mechanism = match pair {
        0 => "semaphore",
        1 => "event",
        2 => "address word",
        _ => "unknown",
    };
    let phase = match phase {
        0 => "not started".to_owned(),
        1 => "entering wait".to_owned(),
        2 => "runnable after wait".to_owned(),
        3 => "runnable after handoff".to_owned(),
        4 => "finished".to_owned(),
        other => format!("unknown phase {other}"),
    };
    format!("worker {index} (pair {pair} side {side}, {mechanism}): {phase} round {round}")
}

/// Run the serialized guest under the all-cores configuration on a helper
/// thread and fail (rather than hang) if it does not return within
/// [`SUPERVISOR_TIMEOUT`].
fn run_with(main: &'static str) -> Run {
    latch_serialized_environment();
    let bytes = image(main);
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut loaded = pe.load_into_memory(&bytes).unwrap();
    for (base, len) in [(SHARED, 0x1000), (STACK, STACK_LEN), (TEB, 0x2000)] {
        loaded
            .memory
            .map_region(base, len, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    let clock = Arc::new(MockClock::new(1_000_000));
    let state = Arc::new(ServicesState::new(clock));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    registry
        .bind_imports(&pe, &bytes, BASE, &mut loaded.memory)
        .unwrap();
    let progress: Arc<Vec<AtomicU64>> = Arc::new((0..WORKERS).map(|_| AtomicU64::new(0)).collect());
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let reported = Arc::clone(&progress);
    engine.register_service(REPORT, move |cpu, memory| {
        let index = cpu.get(Register::Rcx) as usize;
        let phase = cpu.get(Register::Rdx);
        let value = cpu.get(Register::R8);
        if let Some(slot) = reported.get(index) {
            slot.store(pack(phase, value, 0), Ordering::Relaxed);
        }
        let rsp = cpu.get(Register::Rsp);
        cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        cpu.set(Register::Rsp, rsp + 8);
        Ok(())
    });
    let cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    let scheduler = Arc::new(Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM));
    let (sender, receiver) = mpsc::channel();
    let running = Arc::clone(&scheduler);
    let helper = std::thread::spawn(move || {
        let result = running.run(&mut engine, &mut loaded.memory, &cpu, BUDGET);
        let _ = sender.send((result, loaded.memory));
    });
    match receiver.recv_timeout(SUPERVISOR_TIMEOUT) {
        Ok((result, memory)) => {
            helper.join().expect("the guest run thread panicked");
            let report = result.expect("the scheduler returned an exit reason");
            Run {
                report,
                memory,
                parallel: scheduler.parallel_slices(),
                waves: scheduler.parallel_waves(),
                host_parked: scheduler.host_parked_slices(),
                word_parked: scheduler.word_parked_slices(),
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let states: Vec<String> = progress
                .iter()
                .enumerate()
                .map(|(index, packed)| describe(index, packed.load(Ordering::Relaxed)))
                .collect();
            // Only lock-free counters here: the wave pool mutex may be held by
            // the wedged dispatch itself, so `parallel_waves`/`workers` are
            // deliberately not called from the supervisor.
            panic!(
                "supervisor: the serialized all-cores run of {main} did not return within \
                 {SUPERVISOR_TIMEOUT:?}: the scheduler is wedged.\n\
                 scheduler atomics: parallel_slices={} host_parked={} word_parked={}\n\
                 (the CIX bookkeeping watchdog, enabled by XENORA_CIX_SCHED_TRACE=1, prints \
                 the ready-queue/host_parked snapshot on stderr while this shape persists)\n\
                 Last recorded guest state:\n{}",
                scheduler.parallel_slices(),
                scheduler.host_parked_slices(),
                scheduler.word_parked_slices(),
                states.join("\n")
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("supervisor: the {main} worker thread panicked before returning a result")
        }
    }
}

/// Latch the all-cores configuration for this binary: concurrent per-thread
/// engines, parallel waves, the main guest thread admitted as a wave slice,
/// preemptive host parking of blocked waits, and the CIX scheduler trace so
/// the bookkeeping watchdog can snapshot the queue during a wedge.
fn latch_serialized_environment() {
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
            std::env::set_var("XENORA_CIX_SCHED_TRACE", "1");
        }
    });
}

/// Three pairs pass a token back and forth for 400 rounds each, strictly one
/// side at a time, over a semaphore, an auto-reset event and an addressable
/// word. Exact counters prove every handoff woke exactly its partner in the
/// fixed order; the same run must also show parallel waves, host parking and
/// word parking.
#[test]
fn serialized_pairs_hand_off_without_a_lost_wake() {
    let started = Instant::now();
    let run = run_with("main_serialized");
    let elapsed = started.elapsed();
    eprintln!(
        "scheduler: parallel slices={} waves={} host-parked={} word-parked={} turns={} \
         instructions={} hops={} errors={} joined={} completed={} elapsed={elapsed:?}",
        run.parallel,
        run.waves,
        run.host_parked,
        run.word_parked,
        run.report.turns,
        run.report.instructions,
        run.out(OUT_HOPS),
        run.out(OUT_ERRORS),
        run.out(OUT_JOINED),
        run.out(OUT_COMPLETED),
    );
    assert_eq!(
        run.report.outcome,
        Outcome::Halted,
        "the guest did not finish: a pair was left blocked after its partner signaled \
         (hops={}, errors={}, parallel={}, parked={}, word-parked={}, waves={})",
        run.out(OUT_HOPS),
        run.out(OUT_ERRORS),
        run.parallel,
        run.host_parked,
        run.word_parked,
        run.waves,
    );
    assert!(
        elapsed < Duration::from_secs(60),
        "the serialized run took {elapsed:?}, so a wave barrier stalled"
    );
    assert!(
        run.parallel > 0,
        "the scheduler never overlapped two slices, so the serialized handoff was not exercised"
    );
    assert!(run.waves > 0, "no wave was dispatched through the pool");
    assert!(
        run.host_parked > 0,
        "no host worker parked, so preemptive parking was not exercised"
    );
    assert!(
        run.word_parked > 0,
        "no slice parked on an address word, so word waits were not exercised"
    );
    assert_eq!(run.out(OUT_HOPS), HOPS, "lost ring hops");
    assert_eq!(
        run.out(OUT_ERRORS),
        0,
        "a worker ran out of the fixed handoff order or a wait failed"
    );
    assert_eq!(run.out(OUT_JOINED), 0, "main did not join every worker");
    assert_eq!(
        run.out(OUT_COMPLETED),
        HOPS,
        "a worker ran a different number of rounds"
    );
}
