// SPDX-License-Identifier: GPL-3.0-or-later

//! Lost-wakeup regression witness for the paired concurrent scheduler
//! (`XENORA_CONCURRENT_PAIR=1`).
//!
//! Several guest threads pass a token around a semaphore ring. Every hop
//! takes a guest spinlock, bumps a shared counter and releases the next
//! thread's semaphore. If a handoff is lost - the semaphore was signaled but
//! the waiter stayed blocked - the ring stops: that thread never runs again,
//! its neighbours drain the remaining tokens and block too, and the main
//! thread's join never returns. The run then ends in a deadlock or exhausts
//! its budget instead of recording every hop.
//!
//! The second program repeats the shape on one shared semaphore: exactly as
//! many tokens are posted as consumers wait for, so a missed wake leaves one
//! consumer blocked with a token still unspent.
//!
//! The guest code is the compiler output below, assembled from
//! `main_handoff_ring` and `main_handoff_burst` by the same listing format as
//! `threads/program.txt`. The assertions are exact counts, so a scheduler
//! that drops a wake cannot reach them.

use std::collections::BTreeMap;
use std::sync::Arc;
use xenora_loader::cpu::CpuState;
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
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

/// Workers in the semaphore ring (matches `WORKERS` in the listing source).
const RING_WORKERS: u64 = 6;
/// Rounds each ring worker runs (matches `ROUNDS`).
const RING_ROUNDS: u64 = 3000;
/// Hops the ring must record.
const RING_HOPS: u64 = RING_WORKERS * RING_ROUNDS;
/// Consumers of the shared semaphore (matches `CONSUMERS`).
const BURST_CONSUMERS: u64 = 6;
/// Waits each consumer completes (matches `WAITS_PER_CONSUMER`).
const BURST_WAITS_PER_CONSUMER: u64 = 1000;
/// Wakes the burst program must record; one token is posted per wait.
const BURST_WAKES: u64 = BURST_CONSUMERS * BURST_WAITS_PER_CONSUMER;

/// Offsets inside `struct handoff_shared` / `struct burst_shared`:
/// `out[8]` first (0x00..0x40), then the spinlock and the counters.
const OUT_HOPS: u64 = 0x00;
const OUT_DONE: u64 = 0x08;
const OUT_STALLED: u64 = 0x10;

const LISTING: &str = r#"entry main_handoff_burst 752
entry main_handoff_ring 0
import CreateSemaphoreA 21
import CreateThread 35
import CreateSemaphoreA 127
import ReleaseSemaphore 157
import WaitForSingleObject 169
import CloseHandle 201
import CloseHandle 254
import WaitForSingleObject 445
import ReleaseSemaphore 452
import ReleaseSemaphore 725
import CreateSemaphoreA 769
import CreateThread 854
import ReleaseSemaphore 915
import WaitForSingleObject 922
import CloseHandle 1002
import WaitForSingleObject 1196
import ReleaseSemaphore 1203
import ReleaseSemaphore 1445
code 415741565657534883ec30bb6000050031f64c8b3500000000488d3d60010000
code 4c8b3d00000000660f1f84000000000031c931d241b8010000004531c941ffd6
code 488904f348c744242800000000c74424200000000031c931d24989f84989f141
code ffd7488944f33048ffc64883fe0675c031c931d241b8060000004531c9ff1500
code 00000048890425c0000500488b0c2560000500ba010000004531c0ff15000000
code 00bf06000000488b35000000000f1f00488b0c25c0000500baffffffffffd648
code ffcf75ec31ff4c8b35000000000f1f00488b4cfb30baffffffffffd6488b4cfb
code 3041ffd6488b0cfb41ffd648ffc74883ff0675dc488b0c25c0000500ff150000
code 000066666666662e0f1f840000000000b80100000048870425400005004885c0
code 740f488b0425400005004885c075f3ebdf488b04254800050048890425000005
code 00488b0425500005004889042508000500488b04255800050048890425100005
code 0048c7042540000500000000004883c4305b5f5e415e415fc30f1f8000000000
code 4157415641545657534883ec284889cebb60000500488d790148b9abaaaaaaaa
code aaaaaa4889f848f7e148d1ea4883e2fe488d04524829c74531f64c8b3d000000
code 004c8b25000000000f1f840000000000488b0cf3baffffffff41ffd785c0745d
code b80100000048870425400005004885c0741e488b0425400005004885c075f3eb
code df6666666666662e0f1f84000000000048ff04255800050048c7042540000500
code 00000000eb17662e0f1f840000000000488b0425400005004885c075f3b80100
code 000048870425400005004885c075e148ff04254800050048c704254000050000
code 000000488b0cfbba010000004531c041ffd449ffc64981feb80b00000f854eff
code ffffeb196666662e0f1f840000000000488b0425400005004885c075f3b80100
code 000048870425400005004885c075e148ff04255000050048c704254000050000
code 000000488b0c25c0000500ba010000004531c0ff150000000031c04883c4285b
code 5f5e415c415e415fc30f1f800000000041565657534883ec38bb78000500488b
code 3d0000000031f631c931d241b8ffffff7f4531c9ffd7488904256000050031c9
code 31d241b8ffffff7f4531c9ffd7488904256800050031c931d241b80600000045
code 31c9ffd74889042570000500488d3d4d0100004c8b3500000000660f1f440000
code 48c744242800000000c74424200000000031c931d24989f84989f141ffd64889
code 04f348ffc64883fe0675d5bf701700004c8b3500000000488b35000000006690
code 488b0c2560000500ba010000004531c041ffd6488b0c2568000500baffffffff
code ffd648ffcf75d9bf060000000f1f4000488b0c2570000500baffffffffffd648
code ffcf75ec4531f6488b3d0000000066904a8b0cf3baffffffffffd64a8b0cf3ff
code d749ffc64983fe0675e6488b0c2560000500ffd7488b0c2568000500ffd7488b
code 0c2570000500ffd70f1f840000000000b80100000048870425400005004885c0
code 740f488b0425400005004885c075f3ebdf488b04254800050048890425000005
code 00488b0425500005004889042508000500488b04255800050048890425100005
code 0048c7042540000500000000004883c4385b5f5e415ec3660f1f840000000000
code 5657534883ec2031f6488b3d00000000488b1d00000000eb390f1f8000000000
code 48ff04254800050048c704254000050000000000488b0c2568000500ba010000
code 004531c0ffd348ffc64881fee8030000747b488b0c2560000500baffffffffff
code d76666666666662e0f1f840000000000b90100000048870c25400005004885c9
code 741e488b0c25400005004885c975f3ebdf6666666666662e0f1f840000000000
code 85c00f8478ffffff48ff042558000500e96bffffff66662e0f1f840000000000
code 488b0425400005004885c075f3b80100000048870425400005004885c075e148
code ff04255000050048c704254000050000000000488b0c2570000500ba01000000
code 4531c0ff150000000031c04883c4205b5f5ec3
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
    /// Slices dispatched in parallel pairs (see `Scheduler::parallel_slices`).
    parallel: usize,
    /// Slices whose host worker parked on a wait.
    host_parked: usize,
    /// Waves dispatched through the persistent pool.
    waves: usize,
}

impl Run {
    fn out(&self, index: u64) -> u64 {
        self.memory.read_u64(SHARED + 8 * index).unwrap()
    }

    fn halted(self) -> Self {
        eprintln!(
            "scheduler: parallel slices={} waves={} host-parked slices={} turns={} instructions={}",
            self.parallel,
            self.waves,
            self.host_parked,
            self.report.turns,
            self.report.instructions
        );
        assert_eq!(
            self.report.outcome,
            Outcome::Halted,
            "the guest did not finish: a thread was left blocked after its \
             object was signaled (out hops={} done={} stalled={}, parallel={}, \
             parked={}, waves={})",
            self.out(OUT_HOPS / 8),
            self.out(OUT_DONE / 8),
            self.out(OUT_STALLED / 8),
            self.parallel,
            self.host_parked,
            self.waves,
        );
        self
    }
}

fn run_with(main: &str) -> Run {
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
    Run {
        report,
        memory: loaded.memory,
        parallel: scheduler.parallel_slices(),
        host_parked: scheduler.host_parked_slices(),
        waves: scheduler.parallel_waves(),
    }
}

/// Latch the paired concurrent executor for this binary. Both tests hold
/// `SERIAL` and set the same values, so the process-wide latch happens once.
fn latch_concurrent_environment() {
    static LATCH: std::sync::Once = std::sync::Once::new();
    LATCH.call_once(|| {
        // SAFETY: the tests in this binary hold `SERIAL`, so no other test
        // thread reads or writes the environment while this runs.
        unsafe {
            std::env::set_var("XENORA_THREADS", "concurrent");
            std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
            std::env::set_var("XENORA_CONCURRENT_SLICES", "4");
            std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
            std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
        }
    });
}

/// The semaphore ring: every handoff must wake exactly its waiter, so the
/// ring records every hop and every worker finishes.
#[test]
fn semaphore_ring_handoff_leaves_no_worker_blocked() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment();
    let run = run_with("main_handoff_ring").halted();
    assert!(
        run.parallel > 0,
        "the paired scheduler never overlapped two slices, so the handoff race was not exercised"
    );
    assert_eq!(run.out(OUT_HOPS / 8), RING_HOPS, "lost ring hops");
    assert_eq!(
        run.out(OUT_DONE / 8),
        RING_WORKERS,
        "a ring worker never finished"
    );
    assert_eq!(
        run.out(OUT_STALLED / 8),
        0,
        "a semaphore wait returned without being signaled"
    );
}

/// One shared semaphore: as many posts as waits, so a missed wake leaves a
/// consumer blocked with its token unspent.
#[test]
fn shared_semaphore_wakes_every_consumer() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    latch_concurrent_environment();
    let run = run_with("main_handoff_burst").halted();
    assert!(
        run.parallel > 0,
        "the paired scheduler never overlapped two slices, so the handoff race was not exercised"
    );
    assert_eq!(run.out(OUT_HOPS / 8), BURST_WAKES, "lost semaphore wakes");
    assert_eq!(
        run.out(OUT_DONE / 8),
        BURST_CONSUMERS,
        "a consumer never finished"
    );
    assert_eq!(
        run.out(OUT_STALLED / 8),
        0,
        "a semaphore wait returned without being signaled"
    );
}
