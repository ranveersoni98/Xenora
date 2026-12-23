// SPDX-License-Identifier: GPL-3.0-or-later

//! Scheduler mediation as a regression metric: turns per guest-thread dispatch.
//!
//! `ScheduleReport` exposes only aggregate counters (`turns`, `instructions`,
//! `peak_threads`). It has no per-thread dispatch breakdown, and the thread
//! table that would provide one is crate-private. This harness therefore makes
//! the breakdown observable from the guest side: every worker loop iteration
//! ends in `Sleep(0)`, which requests a turn switch and ends the slice, so one
//! worker dispatch executes exactly one loop iteration and the per-worker
//! iteration counters in guest memory are exact loop-body dispatch counts.
//! The dispatch that observes the loop exit is one extra slice per worker. On
//! the concurrent executor a scheduler *turn* is a wave: one turn can dispatch
//! several slices at once. `Scheduler::parallel_slices()` and
//! `parallel_waves()` expose those, so total slices are
//! `turns - parallel_waves + parallel_slices`. The ratio of turns to slices is
//! the regression metric: 1.0 means every turn dispatched exactly one slice.
//! `inner` work per iteration varies useful instructions per dispatch without
//! changing the accounting (the inner loop stays well under the 1024-instruction
//! quantum).
//!
//! Reusing the loader test harness: `crates/loader/tests/support` builds an
//! in-memory PE and a `Guest`, but it is a test target, not a library, and its
//! `scheduled` entry point only runs one import trampoline on the main thread.
//! It cannot start a multi-threaded guest at an arbitrary entry point. This
//! file therefore embeds the same kind of PE image builder directly, and the
//! guest program below is compiled once with the loader tests' clang flags
//! (`crates/loader/tests/threads/compile.py`) and embedded as a listing.
//!
//! Guest C source (regenerate the listing with the loader test compiler flags):
//!
//! ```c
//! typedef unsigned long long u64;
//! typedef unsigned int u32;
//! typedef void *HANDLE;
//! typedef u32 (*START)(void *);
//! __declspec(dllimport) HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
//! __declspec(dllimport) u32 WaitForMultipleObjects(u32, const HANDLE *, int, u32);
//! __declspec(dllimport) int CloseHandle(HANDLE);
//! __declspec(dllimport) void Sleep(u32);
//! #define MAX_WORKERS 4
//! #define OUTER 200
//! struct shared {
//!     volatile u64 iters[MAX_WORKERS];
//!     volatile u64 inner;
//!     volatile u64 workers;
//!     HANDLE threads[MAX_WORKERS];
//! };
//! #define S ((struct shared *)0x50000)
//! static u32 worker(void *parameter) {
//!     u64 index = (u64)parameter;
//!     volatile u64 sink = 0;
//!     for (u64 n = 0; n < OUTER; n++) {
//!         for (u64 k = 0; k < S->inner; k++) sink = sink + k;
//!         S->iters[index] = S->iters[index] + 1;
//!         Sleep(0);
//!     }
//!     return (u32)sink;
//! }
//! void main_turns(void) {
//!     u64 workers = S->workers;
//!     for (u64 i = 0; i < workers; i++) {
//!         S->iters[i] = 0;
//!         S->threads[i] = CreateThread(0, 0, worker, (void *)i, 0, 0);
//!     }
//!     WaitForMultipleObjects((u32)workers, S->threads, 1, 0xFFFFFFFFu);
//!     for (u64 i = 0; i < workers; i++) CloseHandle(S->threads[i]);
//! }
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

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
const BUDGET: usize = 20_000_000;
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(120);

/// Offset of `inner` in the guest `struct shared` (`iters[4]` is 32 bytes).
const INNER_OFFSET: u64 = 32;
/// Offset of `workers` in the guest `struct shared`.
const WORKERS_OFFSET: u64 = 40;

/// Entry name, import references and machine code, produced by clang from the
/// C source in the module comment. `import <name> <offset>` is the offset of a
/// 32-bit RIP-relative reference to that import's IAT slot.
const LISTING: &str = r#"entry main_turns 0
import CreateThread 46
import WaitForMultipleObjects 136
import CloseHandle 145
import WaitForMultipleObjects 197
import Sleep 253
code 415741565657534883ec30488b3425280005004885f60f849400000041be3000
code 050031ff488d1db50000004c8b3d0000000066666666662e0f1f840000000000
code 49c744fed00000000048c744242800000000c74424200000000031c931d24989
code d84989f941ffd7498904fe48ffc74839fe75cdba3000050089f141b801000000
code 41b9ffffffffff150000000031ff488b1d0000000066662e0f1f840000000000
code 498b0cfeffd348ffc74839fe75f2eb19ba3000050031c941b80100000041b9ff
code ffffffff15000000004883c4305b5f5e415e415fc366662e0f1f840000000000
code 5657534883ec3048c744242800000000488d34cd0000050031ff488b1d000000
code 00eb20666666662e0f1f84000000000048ff0631c9ffd348ffc74881ffc80000
code 007434488b0425200005004885c074e031c066666666662e0f1f840000000000
code 480144242848ffc0488b0c25200005004839c872ebebb9488b4424284883c430
code 5b5f5ec3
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

/// Build a PE32+ image whose entry point is `call main_turns; hlt`, with the
/// embedded code in `.text` and one IAT slot per imported service in `.idat`.
fn image() -> Vec<u8> {
    let program = program();
    let mut pe = vec![0u8; IDATA_RAW + IDATA_LEN];
    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let start = program.code.len().next_multiple_of(16);
    assert!(start + 16 <= TEXT_LEN, "guest code does not fit .text");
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
    let displacement = program.entries["main_turns"] as i32 - (start as i32 + 5);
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
        put(&mut pe, TEXT_RAW + *offset, &displacement.to_le_bytes());
    }
    pe
}

struct Config {
    workers: usize,
    inner: u64,
}

struct Run {
    report: xenora_loader::scheduler::ScheduleReport,
    memory: GuestMemory,
    parallel_slices: usize,
    parallel_waves: usize,
    engines_minted: usize,
}

fn run_guest(config: &Config) -> Run {
    let bytes = image();
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut loaded = pe.load_into_memory(&bytes).unwrap();
    let memory = &mut loaded.memory;
    for (base, len) in [(SHARED, 0x1000), (STACK, STACK_LEN), (TEB, 0x2000)] {
        memory
            .map_region(base, len, MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    memory.write_u64(SHARED + INNER_OFFSET, config.inner).unwrap();
    memory
        .write_u64(SHARED + WORKERS_OFFSET, config.workers as u64)
        .unwrap();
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
        .expect("the scheduler attaches");
    Run {
        report,
        memory: loaded.memory,
        parallel_slices: scheduler.parallel_slices(),
        parallel_waves: scheduler.parallel_waves(),
        engines_minted: scheduler.concurrent_engines_minted(),
    }
}

fn run_bounded(config: &Config) -> Run {
    let (sender, receiver) = mpsc::channel();
    let workers = config.workers;
    let inner = config.inner;
    std::thread::spawn(move || {
        let _ = sender.send(run_guest(&Config { workers, inner }));
    });
    match receiver.recv_timeout(SUPERVISOR_TIMEOUT) {
        Ok(run) => run,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("the guest run did not return within {SUPERVISOR_TIMEOUT:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("the guest run panicked before returning a result")
        }
    }
}

fn main() {
    println!(
        "quantum={DEFAULT_QUANTUM} outer_iterations=200 budget={BUDGET}\n\
         turns = scheduler turns (ready-queue picks; on the concurrent executor one turn is a wave)\n\
         slices = guest slices actually dispatched (serial turns + parallel slices)\n\
         per-thread = loop iterations of a worker, exact because each iteration ends in Sleep(0)\n"
    );
    println!(
        "workers inner | outcome | turns slices waves total instr peak | per-thread | turns/slice | instr/turn"
    );
    println!("{}", "-".repeat(150));
    for config in [
        Config { workers: 1, inner: 0 },
        Config { workers: 4, inner: 0 },
        Config { workers: 4, inner: 8 },
        Config { workers: 4, inner: 64 },
    ] {
        let run = run_bounded(&config);
        let mut per_thread = Vec::with_capacity(config.workers);
        for index in 0..config.workers {
            per_thread.push(
                run.memory
                    .read_u64(SHARED + 8 * index as u64)
                    .unwrap_or(u64::MAX),
            );
        }
        let loop_dispatches: u64 = per_thread.iter().sum();
        let turns = run.report.turns as u64;
        // One turn per wave, and a wave dispatches `parallel_slices` slices,
        // so the serial turns are `turns - parallel_waves`.
        let total = turns
            .saturating_sub(run.parallel_waves as u64)
            .saturating_add(run.parallel_slices as u64);
        let ratio = if total == 0 {
            f64::NAN
        } else {
            turns as f64 / total as f64
        };
        let per_turn = if turns == 0 {
            f64::NAN
        } else {
            run.report.instructions as f64 / turns as f64
        };
        let outcome = format!("{:?}", run.report.outcome);
        let label = if run.report.outcome == Outcome::Halted {
            "Halted".to_owned()
        } else {
            outcome.clone()
        };
        println!(
            "{:>7} {:>5} | {:>7} | {:>5} {:>6} {:>5} {:>5} {:>10} {:>4} | {:?} | {:.3} | {:.1}",
            config.workers,
            config.inner,
            label,
            turns,
            run.parallel_slices,
            run.parallel_waves,
            total,
            run.report.instructions,
            run.report.peak_threads,
            per_thread,
            ratio,
            per_turn,
        );
        if run.report.outcome != Outcome::Halted {
            println!(
                "        note: run did not halt ({}); counters above are partial",
                outcome
            );
        }
        // Each worker's final slice observes the loop exit and returns; the
        // rest of the slices belong to thread entry and the main thread.
        let exit_dispatches = config.workers as u64;
        if total >= loop_dispatches + exit_dispatches {
            let other = total - loop_dispatches - exit_dispatches;
            println!(
                "        accounting: worker loop slices={loop_dispatches} + worker exit slices={exit_dispatches} + main/other={other} = total slices={total} (engines minted={})",
                run.engines_minted
            );
        } else {
            println!(
                "        accounting: total slices={total} < worker loop slices + exits={}; a slice ran more than one iteration",
                loop_dispatches + exit_dispatches
            );
        }
    }
}
