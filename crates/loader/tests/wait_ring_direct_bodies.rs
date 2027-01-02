// SPDX-License-Identifier: GPL-3.0-or-later

//! Saturation and recovery of a 32-record wait ring while many direct-style
//! guest bodies run.
//!
//! The guest program models a 32-record wait-registration ring in shared
//! guest memory: a free count and an in-use bitmap track the 32 records, and
//! each worker checks a record out across a real wait, then checks it back
//! in. Thirty-two workers run under the concurrent executor's defaults, so
//! each wave body is one of the token-free host bodies the direct executor is
//! built from. Each worker alternates between the two wait shapes the runtime
//! parks directly:
//!
//! - even rounds wait on its own auto-reset event (a kernel object);
//! - odd rounds wait on its own 4-byte guest word with `WaitOnAddress`, woken
//!   by the waker's store plus `WakeByAddressAll` (the Mach ULW word park).
//!
//! A waker thread lets a whole round arrive, signals every waiter, and waits
//! for the round to drain before the next one. Every round therefore checks
//! out all 32 records and brings all 32 bodies to their wait. If the runtime
//! loses a wake, a worker never returns from its wait, the round never
//! drains, and the run cannot halt.
//!
//! After the threads exit the test asserts the ring is whole again: the free
//! count is back to 32, the checked-out count is zero, no record bit remains
//! set, and the peak checkout was the full 32. The instruction budget bounds
//! the run deterministically so a stopped run still returns its memory and
//! can be dumped; a wall-clock supervisor only catches a true host wedge. On
//! failure the dump names the ring state and every worker's phase, round and
//! held record instead of hanging.
//!
//! This is a regression guard: a pass says no stall was observed in this run,
//! not that a lost wake is impossible.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use xenora_loader::cpu::CpuState;
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{Outcome, ScheduleReport, Scheduler, DEFAULT_QUANTUM};
use xenora_loader::services::{register_standard_services, MockClock, ServicesState};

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
const SHARED_LEN: usize = 0x4000;
const BUDGET: usize = 100_000_000;

/// Records in the wait ring (matches `RING` in the guest source).
const RING: u64 = 32;
/// Rounds every worker runs (matches `ROUNDS`).
const ROUNDS: u64 = 12;
/// Waits the ring must complete: one per worker per round.
const WAITS: u64 = RING * ROUNDS;

/// Supervisor bound. A lost wake parks a worker forever; this turns it into a
/// reported failure instead of a hung test.
const LIMIT: Duration = Duration::from_secs(180);

// Offsets in the guest's flat shared block (`volatile u64 *S` in the source).
const OUT_STATUS: u64 = 0;
const FREE_TOP: u64 = 17;
const CHECKED_OUT: u64 = 50;
const MAX_CHECKED: u64 = 51;
const IN_USE: u64 = 52;
const BLOCKED: u64 = 53;
const WAITS_DONE: u64 = 54;
const WOKE: u64 = 55;
const ERRORS: u64 = 56;
const WAKER_DONE: u64 = 57;
const WAKER_ROUND: u64 = 58;
const RECORD: u64 = 256;
const ROUND_OF: u64 = 288;
const PHASE: u64 = 320;

/// `main_wait_ring` plus its 32 workers and the waker, compiled with
/// `crates/loader/tests/threads/compile.py`'s flags from this source:
///
/// ```c
/// typedef unsigned long long u64;
/// typedef unsigned int u32;
/// typedef void *HANDLE;
/// typedef u32 (*START)(void *);
///
/// #define IMPORT __declspec(dllimport)
/// IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
/// IMPORT u32 WaitForSingleObject(HANDLE, u32);
/// IMPORT u32 WaitForMultipleObjects(u32, const HANDLE *, int, u32);
/// IMPORT HANDLE CreateEventA(void *, int, int, const char *);
/// IMPORT int SetEvent(HANDLE);
/// IMPORT int CloseHandle(HANDLE);
/// IMPORT int WaitOnAddress(volatile void *, void *, u64, u32);
/// IMPORT void WakeByAddressAll(void *);
///
/// #define INFINITE 0xFFFFFFFFu
/// #define RING 32
/// #define ROUNDS 12
/// #define S ((volatile u64 *)0x50000)
///
/// /* Flat shared layout (u64 slots). */
/// #define FREE_TOP 17
/// #define FREE_LIST 18
/// #define CHECKED_OUT 50
/// #define MAX_CHECKED 51
/// #define IN_USE 52
/// #define BLOCKED 53
/// #define WAITS 54
/// #define WOKE 55
/// #define ERRORS 56
/// #define WAKER_DONE 57
/// #define WAKER_ROUND 58
/// #define ARRIVED 64
/// #define LEFT 96
/// #define WORD 128
/// #define EXPECTED 160
/// #define EVENTS 192
/// #define THREADS 224
/// #define RECORD 256
/// #define ROUND_OF 288
/// #define PHASE 320
/// #define WAKER 353
///
/// static u64 ring_acquire(u64 worker) {
///     u64 free;
///     do {
///         free = __atomic_load_n(&S[FREE_TOP], __ATOMIC_RELAXED);
///     } while (free == 0 ||
///              !__atomic_compare_exchange_n(&S[FREE_TOP], &free, free - 1, 0,
///                                           __ATOMIC_ACQ_REL, __ATOMIC_RELAXED));
///     u64 idx = worker;
///     __atomic_or_fetch(&S[IN_USE], 1ull << idx, __ATOMIC_RELAXED);
///     u64 now = __atomic_add_fetch(&S[CHECKED_OUT], 1, __ATOMIC_RELAXED);
///     __atomic_store_n(&S[RECORD + worker], idx, __ATOMIC_RELAXED);
///     u64 max = __atomic_load_n(&S[MAX_CHECKED], __ATOMIC_RELAXED);
///     while (now > max &&
///            !__atomic_compare_exchange_n(&S[MAX_CHECKED], &max, now, 0,
///                                         __ATOMIC_RELAXED, __ATOMIC_RELAXED)) {
///     }
///     return idx;
/// }
///
/// static void ring_release(u64 worker, u64 idx) {
///     if ((__atomic_load_n(&S[IN_USE], __ATOMIC_RELAXED) & (1ull << idx)) == 0)
///         __atomic_fetch_add(&S[ERRORS], 1, __ATOMIC_RELAXED);
///     __atomic_and_fetch(&S[IN_USE], ~(1ull << idx), __ATOMIC_RELAXED);
///     __atomic_store_n(&S[RECORD + worker], RING, __ATOMIC_RELAXED);
///     __atomic_sub_fetch(&S[CHECKED_OUT], 1, __ATOMIC_RELAXED);
///     __atomic_add_fetch(&S[FREE_TOP], 1, __ATOMIC_RELEASE);
/// }
///
/// static u32 worker(void *parameter) {
///     u64 index = (u64)parameter;
///     for (u64 round = 0; round < ROUNDS; round++) {
///         u64 idx = ring_acquire(index);
///         S[ROUND_OF + index] = round;
///         S[PHASE + index] = 1;
///         u32 expected = 0;
///         if ((round & 1) != 0) {
///             expected = __atomic_load_n(&S[WORD + index], __ATOMIC_RELAXED);
///             __atomic_store_n(&S[EXPECTED + index], expected, __ATOMIC_RELEASE);
///         }
///         __atomic_store_n(&S[ARRIVED + index], round + 1, __ATOMIC_RELEASE);
///         __sync_fetch_and_add(&S[BLOCKED], 1);
///         if ((round & 1) == 0) {
///             WaitForSingleObject((HANDLE)S[EVENTS + index], INFINITE);
///         } else {
///             while (WaitOnAddress((volatile u32 *)&S[WORD + index], &expected, 4, INFINITE) == 0) {
///                 expected = __atomic_load_n(&S[WORD + index], __ATOMIC_RELAXED);
///             }
///         }
///         __sync_fetch_and_sub(&S[BLOCKED], 1);
///         __atomic_store_n(&S[LEFT + index], round + 1, __ATOMIC_RELEASE);
///         S[WAITS]++;
///         S[WOKE]++;
///         S[PHASE + index] = 2;
///         ring_release(index, idx);
///     }
///     return 0;
/// }
///
/// static u32 waker(void *parameter) {
///     (void)parameter;
///     for (u64 round = 0; round < ROUNDS; round++) {
///         __atomic_store_n(&S[WAKER_ROUND], round + 1, __ATOMIC_RELEASE);
///         for (u64 i = 0; i < RING; i++) {
///             while (__atomic_load_n(&S[ARRIVED + i], __ATOMIC_ACQUIRE) < round + 1) {
///             }
///         }
///         __atomic_store_n(&S[WAKER_ROUND], 100 + round, __ATOMIC_RELEASE);
///         for (u64 i = 0; i < RING; i++) {
///             if ((round & 1) == 0) {
///                 SetEvent((HANDLE)S[EVENTS + i]);
///             } else {
///                 __atomic_store_n(&S[WORD + i], __atomic_load_n(&S[EXPECTED + i], __ATOMIC_ACQUIRE) + 1, __ATOMIC_RELEASE);
///                 WakeByAddressAll((void *)&S[WORD + i]);
///             }
///         }
///         __atomic_store_n(&S[WAKER_ROUND], 200 + round, __ATOMIC_RELEASE);
///         for (u64 i = 0; i < RING; i++) {
///             while (__atomic_load_n(&S[LEFT + i], __ATOMIC_ACQUIRE) < round + 1) {
///             }
///         }
///         __atomic_store_n(&S[WAKER_ROUND], 300 + round, __ATOMIC_RELEASE);
///     }
///     __atomic_store_n(&S[WAKER_DONE], 1, __ATOMIC_RELEASE);
///     return 0;
/// }
///
/// void main_wait_ring(void) {
///     for (u64 i = 0; i < RING; i++) S[FREE_LIST + i] = i;
///     S[FREE_TOP] = RING;
///     for (u64 i = 0; i < RING; i++) S[EVENTS + i] = (u64)CreateEventA(0, 0, 0, 0);
///     for (u64 i = 0; i < RING; i++)
///         S[THREADS + i] = (u64)CreateThread(0, 0, (START)worker, (void *)i, 0, 0);
///     S[WAKER] = (u64)CreateThread(0, 0, (START)waker, 0, 0, 0);
///     HANDLE joins[RING + 1];
///     for (u64 i = 0; i < RING; i++) joins[i] = (HANDLE)S[THREADS + i];
///     joins[RING] = (HANDLE)S[WAKER];
///     S[0] = WaitForMultipleObjects(RING + 1, joins, 1, INFINITE);
///     S[1] = S[WAITS];
///     S[2] = S[WOKE];
///     S[3] = S[MAX_CHECKED];
///     S[4] = S[FREE_TOP];
///     S[5] = S[CHECKED_OUT];
///     S[6] = S[IN_USE];
///     S[7] = S[ERRORS];
///     for (u64 i = 0; i < RING; i++) {
///         CloseHandle((HANDLE)S[THREADS + i]);
///         CloseHandle((HANDLE)S[EVENTS + i]);
///     }
///     CloseHandle((HANDLE)S[WAKER]);
/// }
/// ```
const LISTING: &str = r#"entry main_wait_ring 0
import CreateEventA 66
import CreateThread 121
import CreateThread 206
import WaitForMultipleObjects 282
import CloseHandle 418
import CloseHandle 464
import WaitOnAddress 561
import WaitForSingleObject 813
import SetEvent 983
import WakeByAddressAll 990
code 41565657534881ec38010000bb0007050031c0666666662e0f1f840000000000
code 488984c390f9ffff48ffc04883f82075ef48c70425880005002000000031f648
code 8b3d00000000662e0f1f84000000000031c931d24531c04531c9ffd7488984f3
code 00ffffff48ffc64883fe2075e331f6488d3d7a0100004c8b35000000000f1f00
code 48c744242800000000c74424200000000031c931d24989f84989f141ffd64889
code 04f348ffc64883fe2075d548c744242800000000c7442420000000004c8d05fd
code 02000031f631c931d24531c9ff150000000048890425080b0500660f1f440000
code 488b04f3488944f43048ffc64883fe2075ee488b0425080b0500488984243001
code 0000488d542430b92100000041b80100000041b9ffffffffff150000000089c0
code 4889042500000500488b0425b00105004889042508000500488b0425b8010500
code 4889042510000500488b0425980105004889042518000500488b042588000500
code 4889042520000500488b0425900105004889042528000500488b0425a0010500
code 4889042530000500488b0425c0010500488904253800050048c7c600ffffff48
code 8b3d00000000662e0f1f840000000000488b8c3300010000ffd7488b0c33ffd7
code 4883c60875ea488b0c25080b0500ff15000000004881c4380100005b5f5e415e
code c36666666666662e0f1f8400000000004157415641554154565755534883ec28
code 4889ce41be0100000049d3e64c8d3ccd00000500488d3ccd0004050049c7c4fe
code ffffff49d3c44531ed488d5c2424488b2d00000000eb39f04c212425a0010500
code 49c7870008000020000000f048ff0c2590010500f048ff0425880005004983fd
code 0c0f843a010000660f1f840000000000488b0425880005004885c074f3488d48
code fff0480fb10c258800050075e3f04c093425a0010500b901000000f0480fc10c
code 259001050048ffc14989b700080000488b042598010500660f1f840000000000
code 4839c1760cf0480fb10c259801050075ef4d89af0009000049c787000a000001
code 000000c74424240000000041f6c5017414498b87000400008944242489c04989
code 87000500004489e849ffc54d89af00020000f048ff0425a8010500a801756149
code 8b8f00060000baffffffffff1500000000f048ff0c25a80105004d89af000300
code 0048ff0425b001050048ff0425b801050049c787000a000002000000488b0425
code a00105004c85f00f85cafefffff048ff0425c0010500e9bcfeffff0f1f440000
code 41b8040000004889f94889da41b9ffffffffffd585c07599488b0789442424eb
code df31c04883c4285b5d5f5e415c415d415e415fc36666662e0f1f840000000000
code 4157415641545657534883ec28be0004050031db488b3d000000004c8b350000
code 000066666666662e0f1f8400000000004c8d7b014c893c25d001050031c06690
code 488b8cc600feffff4839d976f348ffc04883f82075ea488d436448890425d001
code 05004531e4eb2c660f1f8400000000004a8d0c264a8b84260001000048ffc04a
code 89042641ffd64983c4084981fc00010000741df6c30175d84a8b8c2600020000
code ffd7ebe26666662e0f1f840000000000488d83c800000048890425d001050031
code c06666666666662e0f1f840000000000488b8cc600ffffff4839d976f348ffc0
code 4883f82075ea4881c32c01000048891c25d00105004c89fb4983ff0c0f852eff
code ffff48c70425c80105000100000031c04883c4285b5f5e415c415e415fc3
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
    /// Slices dispatched in parallel across host bodies.
    parallel: usize,
    /// Slices whose host body parked on a wait.
    host_parked: usize,
}

impl Run {
    fn word(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }

    /// Ring state and every worker's last wait target, read from the guest
    /// memory a finished run returned. This is the supervisor's report on a
    /// failure: the ring's free and checked-out counts, the record bitmap,
    /// and the phase, round and held record of each of the 32 workers.
    fn dump(&self) -> String {
        let mut text = format!(
            "outcome={:?} turns={} instructions={} parallel={} host_parked={}\n\
             ring free={} checked_out={} max_checked={} in_use={:#x} blocked={} \
             waits={} woke={} errors={} waker_done={} waker_round={}",
            self.report.outcome,
            self.report.turns,
            self.report.instructions,
            self.parallel,
            self.host_parked,
            self.word(FREE_TOP),
            self.word(CHECKED_OUT),
            self.word(MAX_CHECKED),
            self.word(IN_USE),
            self.word(BLOCKED),
            self.word(WAITS_DONE),
            self.word(WOKE),
            self.word(ERRORS),
            self.word(WAKER_DONE),
            self.word(WAKER_ROUND),
        );
        for worker in 0..RING {
            text.push_str(&format!(
                "\n  worker {worker}: phase={} round={} record={}",
                self.word(PHASE + worker),
                self.word(ROUND_OF + worker),
                self.word(RECORD + worker),
            ));
        }
        text
    }
}

/// Run the guest on a helper thread and fail if it does not report within
/// [`LIMIT`]. The instruction budget is the deterministic bound that lets a
/// failed run return and be dumped; this wall-clock bound only catches a true
/// host wedge, in which case the helper still owns the guest memory and the
/// ring state cannot be read from here.
fn run_with(main: &str) -> Run {
    let (sender, receiver) = mpsc::channel();
    let running = main.to_owned();
    let helper = thread::spawn(move || {
        let _ = sender.send(run_inner(&running));
    });
    match receiver.recv_timeout(LIMIT) {
        Ok(run) => {
            helper.join().expect("the guest run thread panicked");
            run
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "supervisor: {main} did not finish within {LIMIT:?}: the wait ring \
             or a guest body is wedged. The helper thread is detached and still \
             owns the guest memory, so its ring state cannot be read here."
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
    for (base, len) in [(SHARED, SHARED_LEN), (STACK, STACK_LEN), (TEB, 0x2000)] {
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
        host_parked: scheduler.host_parked_slices(),
    }
}

/// Select the concurrent executor and leave every all-cores switch at its
/// default: no pair, main-wave, slice-width or preemptive override, and the
/// default token-free host bodies.
fn latch_concurrent_environment() {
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
            std::env::remove_var("XENORA_HOST_FREE_THREADS");
        }
    });
}

#[test]
fn the_32_record_wait_ring_drains_under_concurrent_waiters() {
    latch_concurrent_environment();
    let run = run_with("main_wait_ring");
    eprintln!(
        "turns={} instructions={} parallel={} host-parked={}",
        run.report.turns, run.report.instructions, run.parallel, run.host_parked,
    );

    assert_eq!(
        run.report.outcome,
        Outcome::Halted,
        "the wait ring did not drain:\n{}",
        run.dump()
    );
    assert_eq!(run.word(OUT_STATUS), 0, "main's join returned an error");
    assert_eq!(
        run.word(ERRORS),
        0,
        "a record was released while not checked out"
    );
    assert_eq!(run.word(WAITS_DONE), WAITS, "workers completed fewer waits");
    assert_eq!(
        run.word(WOKE),
        WAITS,
        "workers woke fewer times than they waited"
    );
    assert_eq!(run.word(BLOCKED), 0, "a worker is still counted as blocked");
    assert_eq!(
        run.word(MAX_CHECKED),
        RING,
        "the ring never had all 32 records checked out at once"
    );
    assert_eq!(
        run.word(FREE_TOP),
        RING,
        "the ring's free count did not return to full"
    );
    assert_eq!(run.word(CHECKED_OUT), 0, "a record is still checked out");
    assert_eq!(run.word(IN_USE), 0, "a record bit is still set");
    assert_eq!(
        run.word(WAKER_DONE),
        1,
        "the waker did not finish every round"
    );
    for worker in 0..RING {
        assert_eq!(
            run.word(PHASE + worker),
            2,
            "worker {worker} did not finish its last round"
        );
    }
    assert!(
        run.parallel > 0,
        "the concurrent executor never overlapped two host bodies"
    );
    assert!(
        run.host_parked > 0,
        "no host body ever parked on a wait, so the blocking path was not exercised"
    );
}
