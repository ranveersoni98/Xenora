// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-width scaling witness for the concurrent scheduler.
//!
//! The same guest program runs at wave widths 1, 2, 4, 8, 16, 32 and 64. It
//! starts 64 workers that each do identical private arithmetic and then the
//! same number of shared atomic increments. A counting semaphore admits
//! exactly `width` workers at a time, so the guest work is fixed while the
//! number of runnable slices is `width` and the remaining workers are parked
//! on the semaphore. The host writes the width into the shared block before
//! entry, so one compiled program covers every row.
//!
//! Every width is checked for the exact guest result (each worker's private
//! accumulator, the shared sum and the joined checksum). The printed table
//! reports wall time, scheduler turns, guest instructions and the overlap
//! diagnostics so the scaling curve can be read next to the contention.
//!
//! One test in one binary: the execution mode is latched process-globally by
//! the first scheduler, and every row here shares that latch.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xenora_loader::cpu::CpuState;
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{DEFAULT_QUANTUM, Outcome, Scheduler};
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
/// Guest budget: the fixed workload is a few million instructions, so this
/// only turns a wedge into a report instead of a hang.
const BUDGET: usize = 200_000_000;

/// Workers the guest program starts (`THREADS` in the listing source).
const THREADS: u64 = 64;
/// Private loop iterations per worker (`PRIVATE_ROUNDS`).
const PRIVATE_ROUNDS: u64 = 12_000;
/// Shared atomic increments per worker (`SHARED_ADDS`).
const SHARED_ADDS: u64 = 4_000;

/// Offsets inside `struct shared` of the listing source.
const SUM: u64 = 0x240;
const WIDTH: u64 = 0x248;
const CHECKSUM: u64 = 0x250;
const SLOTS: u64 = 0x40;
const JOINED: u64 = 0x30; // out[6]

/// The original guest program, compiled by `threads/compile.py`'s toolchain
/// (clang -target x86_64-pc-windows-msvc -O1 -ffreestanding). Kept as the
/// listing the test harness places and binds, exactly like the other guest
/// thread fixtures.
const LISTING: &str = r#"entry main_scale 0
import CreateSemaphoreA 61
import CreateThread 83
import WaitForMultipleObjects 163
import CloseHandle 182
import CloseHandle 262
import WaitForSingleObject 311
import ReleaseSemaphore 400
code 41565657534883ec38bb6002050048c70425400205000000000048c704255002
code 050000000000488b14254802050031f631c941b8400000004531c9ff15000000
code 004889042558020500488d3dd00000004c8b3500000000660f1f840000000000
code 48c744242800000000c74424200000000031c931d24989f84989f141ffd64889
code 04f348ffc64883fe4075d5ba60020500b94000000041b80100000041b9ffffff
code ffff150000000089c0488904253000050031f6488b3d00000000660f1f440000
code 488b0cf3ffd748ffc64883fe4075f131c031c9666666662e0f1f840000000000
code 488b94c3e0fdffff4801d148ffc04883f84075ec48890c2550020500488b0c25
code 58020500ff15000000004883c4385b5f5e415ec36666662e0f1f840000000000
code 564883ec204889ce488b0c2558020500baffffffffff150000000031c031c990
code 4889ca4831f2488d14524801d048ffc048ffc14881f9e02e000075e4488904f5
code 40000500b8a00f00000f1f8000000000f048ff04254002050048ffc875f2488b
code 0c2558020500ba010000004531c0ff150000000031c04883c4205ec3"#;

struct Program {
    code: Vec<u8>,
    entry: usize,
    imports: Vec<(&'static str, usize)>,
}

fn program() -> Program {
    let mut program = Program {
        code: Vec::new(),
        entry: 0,
        imports: Vec::new(),
    };
    for line in LISTING.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts[0] {
            "entry" => program.entry = parts[2].parse().unwrap(),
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

/// Build the same PE32+ image shape the other guest-thread tests use, with
/// the entry point `call main_scale; hlt`.
fn image() -> Vec<u8> {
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
    let displacement = program.entry as i32 - (start as i32 + 5);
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

struct Row {
    width: u64,
    wall: Duration,
    instructions: usize,
    turns: usize,
    parallel_slices: usize,
    workers: usize,
    waves: usize,
    host_parked: usize,
    word_parked: usize,
    peak_threads: usize,
}

fn prepare() -> (GuestMemory, ImportRegistry, CpuState, Arc<ServicesState>) {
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
    let mut cpu = CpuState::new(loaded.entry_point, STACK + STACK_LEN as u64 - 0x100);
    cpu.gs_base = TEB;
    (loaded.memory, registry, cpu, state)
}

/// One worker's private accumulator: `acc += (i ^ index) * 3 + 1` over
/// `PRIVATE_ROUNDS` wrapping u64 iterations.
fn expected_slot(index: u64) -> u64 {
    (0..PRIVATE_ROUNDS).fold(0u64, |acc, i| {
        acc.wrapping_add((i ^ index).wrapping_mul(3).wrapping_add(1))
    })
}

fn run(width: u64) -> Row {
    let (mut memory, registry, cpu, state) = prepare();
    memory.write_u64(SHARED + WIDTH, width).unwrap();
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);
    let scheduler = Scheduler::new(Arc::clone(&state), DEFAULT_QUANTUM);
    let started = Instant::now();
    let report = scheduler
        .run(&mut engine, &mut memory, &cpu, BUDGET)
        .unwrap();
    let wall = started.elapsed();
    assert_eq!(
        report.outcome,
        Outcome::Halted,
        "width {width} did not halt"
    );
    assert_eq!(
        memory.read_u64(SHARED + JOINED).unwrap(),
        0,
        "width {width}: the main thread's WaitForMultipleObjects did not return WAIT_OBJECT_0"
    );
    for index in 0..THREADS {
        assert_eq!(
            memory.read_u64(SHARED + SLOTS + 8 * index).unwrap(),
            expected_slot(index),
            "width {width}: worker {index} private result diverged (lost or duplicated stores)"
        );
    }
    assert_eq!(
        memory.read_u64(SHARED + SUM).unwrap(),
        THREADS * SHARED_ADDS,
        "width {width}: shared atomic sum diverged"
    );
    let expected_checksum: u64 = (0..THREADS)
        .map(expected_slot)
        .fold(0u64, u64::wrapping_add);
    assert_eq!(
        memory.read_u64(SHARED + CHECKSUM).unwrap(),
        expected_checksum,
        "width {width}: joined checksum diverged"
    );
    Row {
        width,
        wall,
        instructions: report.instructions,
        turns: report.turns,
        parallel_slices: scheduler.parallel_slices(),
        workers: scheduler.parallel_workers(),
        waves: scheduler.parallel_waves(),
        host_parked: scheduler.host_parked_slices(),
        word_parked: scheduler.word_parked_slices(),
        peak_threads: report.peak_threads,
    }
}

#[test]
fn wave_width_scaling_table() {
    // SAFETY: this binary has one test, so nothing else reads the
    // environment while these latching switches are set.
    unsafe {
        std::env::set_var("XENORA_THREADS", "concurrent");
        std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
        std::env::set_var("XENORA_MAIN_WAVE_SLICE", "1");
        std::env::set_var("XENORA_PREEMPTIVE_WAITS", "1");
    }
    let mut rows = Vec::new();
    for width in [1u64, 2, 4, 8, 16, 32, 64] {
        rows.push(run(width));
    }
    println!(
        "{:>5} {:>10} {:>12} {:>7} {:>9} {:>8} {:>6} {:>7} {:>8} {:>6}",
        "width",
        "wall_ms",
        "instructions",
        "turns",
        "parallel",
        "workers",
        "waves",
        "parked",
        "wordpark",
        "peak"
    );
    let base = rows[0].wall.as_secs_f64();
    for row in &rows {
        println!(
            "{:>5} {:>10.1} {:>12} {:>7} {:>9} {:>8} {:>6} {:>7} {:>8} {:>6}  speedup {:.2}x",
            row.width,
            row.wall.as_secs_f64() * 1000.0,
            row.instructions,
            row.turns,
            row.parallel_slices,
            row.workers,
            row.waves,
            row.host_parked,
            row.word_parked,
            row.peak_threads,
            base / row.wall.as_secs_f64()
        );
    }
}
