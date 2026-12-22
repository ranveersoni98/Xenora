// SPDX-License-Identifier: GPL-3.0-or-later

//! 1:1 host-thread progress and handoff witness for the most parallel
//! executor available today (`XENORA_THREADS=concurrent` +
//! `XENORA_CONCURRENT_PAIR=1`).
//!
//! Two synthetic guest programs share one guest page and a guest spinlock:
//!
//! - `main_ring`: four guest threads pass a token around a semaphore ring.
//!   Every hop takes the spinlock, checks that the token came from the
//!   predecessor, records the hop and releases the successor's semaphore.
//!   A lost wakeup leaves a worker blocked forever, so the ring cannot record
//!   its exact hop count and the run cannot halt.
//! - `main_pingpong`: two guest threads alternate a pair of auto-reset events
//!   under the same spinlock, checking the parity of the shared counter on
//!   every wake.
//!
//! Both tests use exact counts, so a scheduler that drops a wake or lets two
//! guest threads enter the critical section at once cannot reach them. The
//! whole scheduled run executes on a helper thread supervised with a
//! wall-clock limit: a stall fails the test instead of hanging it. The
//! supervisor cannot interrupt the run, so after a timeout the helper thread
//! is detached and the failing test process exits; that is deliberate.
//!
//! The execution mode is latched process-globally on the first scheduler, so
//! the tests serialize on `SERIAL` and set the same environment.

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

/// Serializes the tests: both latch the same process-wide execution mode.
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
/// Wall-clock bound for one scheduled run. A lost wakeup parks a guest thread
/// forever; this turns that into a test failure instead of a hang.
const LIMIT: Duration = Duration::from_secs(120);

/// Workers in the semaphore ring (matches `RING_WORKERS` in the listing).
const RING_WORKERS: u64 = 4;
/// Rounds each ring worker runs (matches `RING_ROUNDS`).
const RING_ROUNDS: u64 = 2000;
/// Hops the ring must record.
const RING_HOPS: u64 = RING_WORKERS * RING_ROUNDS;
/// Offset of the per-worker hop counters inside `struct ring_shared`.
const RING_COUNTERS: u64 = 0x68;

/// Rounds each ping-pong worker runs (matches `PING_ROUNDS`).
const PING_ROUNDS: u64 = 4000;
/// Counter value the ping-pong must reach.
const PING_TOTAL: u64 = 2 * PING_ROUNDS;

/// Compiler output for `main_ring`/`main_pingpong`, in the listing format of
/// `threads/compile.py` (`code`, `entry`, `import` lines). Both programs hand
/// work between guest threads through a semaphore/event and a spinlock.
const LISTING: &str = r#"entry main_pingpong 688
entry main_ring 0
import CreateEventA 31
import CreateSemaphoreA 86
import CreateThread 100
import ReleaseSemaphore 197
import SetEvent 211
import WaitForSingleObject 230
import WaitForMultipleObjects 260
import CloseHandle 269
import WaitForSingleObject 486
import WaitForSingleObject 513
import ReleaseSemaphore 520
import SetEvent 651
import CreateEventA 707
import CreateThread 786
import SetEvent 853
import WaitForSingleObject 872
import WaitForMultipleObjects 902
import CloseHandle 914
import WaitForSingleObject 1110
import SetEvent 1117
import SetEvent 1241
code 415741565657534883ec30bb8800050048c704254000050003000000488b3d00
code 00000031f631c9ba010000004531c04531c9ffd748890425c800050031c9ba01
code 0000004531c04531c9ffd748890425d00005004c8b3500000000488d3d5f0100
code 004c8b3d000000000f1f84000000000031c931d241b8ffffff7f4531c941ffd6
code 488944f32048c744242800000000c74424200000000031c931d24989f84989f1
code 41ffd7488904f348ffc64883fe0475c0488b0c25a80005004531ffba01000000
code 4531c0ff1500000000488b0c25c8000500ff1500000000488b0c25d0000500ba
code ffffffffff150000000089c6ba88000500b90400000041b80100000041b9ffff
code ffffff150000000089c74c8b35000000006666666666662e0f1f840000000000
code 4a8b0cfb41ffd649ffc74983ff0475f04531ff666666662e0f1f840000000000
code 4a8b4cfb2041ffd649ffc74983ff0475ef89ff89f6488b0c25c800050041ffd6
code 488b0c25d000050041ffd6488b0425500005004889042500000500488b042558
code 0005004889042508000500488b04256000050048890425100005004889342518
code 00050048893c25200005004883c4305b5f5e415e415fc3660f1f840000000000
code 41574156415541545657534883ec204889cebfa8000500488b0c25c8000500ba
code ffffffffff15000000008d5eff83e303448d76014183e60341bfd00700004c8b
code 25000000004c8b2d00000000eb306690488934254000050048ff44f7c048ff04
code 2550000500e8160300004a8b0cf7ba010000004531c041ffd549ffcf7428488b
code 0cf7baffffffff41ffd4e8b1020000488b0425400005004839d874b448ff0425
code 58000500ebaae89502000048ff042560000500488b0425600005004883f80475
code 0e488b0c25d0000500ff1500000000e8ac02000031c04883c4205b5f5e415c41
code 5d415e415fc3662e0f1f840000000000415741565657534883ec30bb60000500
code 488b3d0000000031f631c931d24531c04531c9ffd7488904257000050031c931
code d24531c04531c9ffd7488904257800050031c9ba010000004531c04531c9ffd7
code 4889042580000500488d3d210100004c8b3500000000662e0f1f840000000000
code 48c744242800000000c74424200000000031c931d24989f84989f141ffd64889
code 04f348ffc64883fe0174d5488b0c2570000500ff1500000000488b0c25800005
code 00baffffffffff150000000089c6ba60000500b90200000041b80100000041b9
code ffffffffff150000000089c74531ff4c8b3500000000662e0f1f840000000000
code 4a8b0cfb41ffd649ffc74983ff0174f089ff89f6488b0c257000050041ffd648
code 8b0c257800050041ffd6488b0c258000050041ffd6488b042548000500488904
code 2500000500488b0425500005004889042508000500488b042558000500488904
code 2510000500488934251800050048893c25200005004883c4305b5f5e415e415f
code c36666666666662e0f1f8400000000004157415641545657534883ec284889ce
code bf70000500bb010000004829cb41bea00f00004c8b3d000000004c8b25000000
code 00eb26666666662e0f1f84000000000048ff042548000500e813010000488b0c
code df41ffd449ffce742b488b0cf7baffffffff41ffd7e8b6000000488b04254800
code 050083e0014839f074c648ff042550000500ebbce89700000048ff0425580005
code 00488b0425580005004883f802750e488b0c2580000500ff1500000000e8ae00
code 000031c04883c4285b5f5e415c415e415fc366666666662e0f1f840000000000
code b80100000048870425480005004885c07510eb1d6666662e0f1f840000000000
code f390488b0425480005004885c075f1ebcfc366666666662e0f1f840000000000
code 48c704254800050000000000c30f1f00b80100000048870425400005004885c0
code 7510eb1d6666662e0f1f840000000000f390488b0425400005004885c075f1eb
code cfc366666666662e0f1f84000000000048c704254000050000000000c3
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
    /// `out[0..5]` of the guest's shared page after the run.
    outs: Vec<u64>,
    /// Per-worker hop counters of the ring (empty for the ping-pong).
    counters: Vec<u64>,
    /// Slices dispatched in parallel pairs (see `Scheduler::parallel_slices`).
    parallel: usize,
    /// Host workers the wave pool spawned.
    workers: usize,
    /// Waves dispatched through the persistent pool.
    waves: usize,
    /// Slices whose host worker parked on a wait.
    host_parked: usize,
    /// Address-wait slices that parked on their own guest word.
    word_parked: usize,
}

impl Run {
    fn out(&self, index: usize) -> u64 {
        self.outs[index]
    }

    fn halted(self) -> Self {
        eprintln!(
            "scheduler: parallel slices={} workers={} waves={} host-parked={} \
             word-parked={} turns={} instructions={} outs={:?} counters={:?}",
            self.parallel,
            self.workers,
            self.waves,
            self.host_parked,
            self.word_parked,
            self.report.turns,
            self.report.instructions,
            self.outs,
            self.counters
        );
        assert_eq!(
            self.report.outcome,
            Outcome::Halted,
            "the guest did not finish: a thread was left blocked after its \
             object was signaled (outs={:?}, counters={:?}, parallel={}, \
             parked={}, waves={})",
            self.outs,
            self.counters,
            self.parallel,
            self.host_parked,
            self.waves,
        );
        self
    }
}

/// Run one guest program on a helper thread and fail if it does not report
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
            "{main} did not finish within {LIMIT:?}: a lost wakeup left a guest \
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
    let state = Arc::new(ServicesState::new(clock.clone()));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    registry.bind_imports(&pe, &bytes, BASE, memory).unwrap();
    let cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let report = scheduler.run(&mut engine, memory, &cpu, BUDGET).unwrap();
    let outs = (0..5)
        .map(|index| loaded.memory.read_u64(SHARED + 8 * index).unwrap())
        .collect();
    let counters = if main == "main_ring" {
        (0..RING_WORKERS)
            .map(|index| {
                loaded
                    .memory
                    .read_u64(SHARED + RING_COUNTERS + 8 * index)
                    .unwrap()
            })
            .collect()
    } else {
        Vec::new()
    };
    Run {
        report,
        outs,
        counters,
        parallel: scheduler.parallel_slices(),
        workers: scheduler.parallel_workers(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
        word_parked: scheduler.word_parked_slices(),
    }
}

/// Latch the most parallel executor for this binary. Both tests hold
/// `SERIAL` and set the same values, so the process-wide latch happens once.
fn latch_concurrent_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        let width = std::thread::available_parallelism().map_or(2, |n| n.get());
        // SAFETY: the tests in this binary hold `SERIAL`, so no other test
        // thread reads or writes the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_CONCURRENT_SLICES", width.to_string());
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

/// The semaphore ring: every handoff must wake exactly its waiter, so the ring
/// records every hop, every worker runs its full share and no worker blocks.
#[test]
fn semaphore_ring_hands_off_every_hop() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment();
    let run = run_with("main_ring").halted();
    assert!(
        run.parallel > 0,
        "the paired scheduler never overlapped two slices, so no handoff race was exercised"
    );
    assert!(
        run.workers >= 2,
        "wave pool spawned {} workers",
        run.workers
    );
    assert_eq!(run.out(0), RING_HOPS, "lost ring hops");
    assert_eq!(
        run.out(1),
        0,
        "a worker saw a token from the wrong predecessor"
    );
    assert_eq!(run.out(2), RING_WORKERS, "a ring worker never finished");
    assert_eq!(
        run.out(3),
        0,
        "the completion event wait did not return its object"
    );
    assert_eq!(run.out(4), 0, "main did not join every ring worker");
    assert_eq!(
        run.counters,
        vec![RING_ROUNDS; RING_WORKERS as usize],
        "a worker ran a different number of rounds under overlap"
    );
}

/// Two guest threads alternate auto-reset events under the same spinlock;
/// parity errors or a short counter mean a wake was lost or duplicated.
#[test]
fn event_pingpong_wakes_each_side_in_turn() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment();
    let run = run_with("main_pingpong").halted();
    assert!(
        run.parallel > 0,
        "the paired scheduler never overlapped two slices, so no event wake race was exercised"
    );
    assert_eq!(run.out(0), PING_TOTAL, "lost or duplicated event wakes");
    assert_eq!(run.out(1), 0, "a worker woke out of turn");
    assert_eq!(run.out(2), 2, "a ping-pong worker never finished");
    assert_eq!(
        run.out(3),
        0,
        "the completion event wait did not return its object"
    );
    assert_eq!(run.out(4), 0, "main did not join both ping-pong workers");
}
