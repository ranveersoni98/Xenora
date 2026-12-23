// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded wait witness for a held exclusive window.
//!
//! One guest body enters the `HOLD` host service, which the DBT runs under an
//! exclusive window, and keeps the window while it blocks. A second guest body
//! is created before that and spins on a word `HOLD` publishes, then calls
//! `MARK`. The supervisor below allows a fixed bound for the second body to
//! either make progress (`MARK` ran) or fail (the scheduler run ended). It then
//! releases the window and reports what it observed.
//!
//! A hang is the failure this test exists to catch, so the window owner is
//! always released before the test unwinds: the report names the host thread
//! that held the window, the second guest thread id, and the guest/host state
//! each side was in at the bound, instead of leaving a stuck test process.
//!
//! The guest listing was produced with the repository's
//! `crates/loader/tests/threads/compile.py` from this source (kept here so the
//! fixture is reproducible without another file):
//!
//! ```c
//! typedef unsigned long long u64; typedef unsigned int u32; typedef void *HANDLE;
//! typedef u32 (*START)(void *);
//! #define IMPORT __declspec(dllimport)
//! IMPORT HANDLE CreateThread(void *, u64, START, void *, u32, u32 *);
//! IMPORT void ExitThread(u32);
//! IMPORT u32 WaitForSingleObject(HANDLE, u32);
//! #define INFINITE 0xFFFFFFFFu
//! #define S ((volatile u64 *)0x50000)
//! #define HOLD ((void (*)(void))0x60000)
//! #define MARK ((void (*)(void))0x60040)
//! static u32 second(void *parameter) {
//!     (void)parameter;
//!     while (S[1] == 0) { }
//!     MARK();
//!     ExitThread(0);
//!     return 0;
//! }
//! void main_window_hold(void) {
//!     u32 id = 0;
//!     HANDLE thread = CreateThread(0, 0, second, 0, 0, &id);
//!     S[0] = (u64)id;
//!     HOLD();
//!     if (thread) { WaitForSingleObject(thread, INFINITE); }
//!     S[2] = 1;
//! }
//! ```

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::scheduler::{DEFAULT_QUANTUM, Scheduler};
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
const SERVICE: u64 = 0x6_0000;
const BUDGET: usize = 20_000_000;

/// The bound documented for this witness: how long the second body may take
/// to progress or fail after the window is known to be held. It is deliberately
/// larger than the executor's own 250 ms window timeout so a bounded retry is
/// never mistaken for a hang, and small enough that a stuck run is reported
/// promptly.
const BOUND: Duration = Duration::from_secs(5);
/// Extra bound after releasing the window: enough for the released run to
/// finish, and the point after which the test stops waiting for it.
const RELEASE_BOUND: Duration = Duration::from_secs(10);

/// `S[0]`: second guest thread id, `S[1]`: HOLD's published flag,
/// `S[2]`: main finished.
const S_SECOND_TID: u64 = SHARED;
const S_HOLD_FLAG: u64 = SHARED + 8;

const HOLD: u64 = SERVICE;
const MARK: u64 = SERVICE + 0x40;

/// Guest code for the two bodies (see the module comment for the source).
const LISTING: &str = r#"entry main_window_hold 0
import CreateThread 47
import WaitForSingleObject 88
import ExitThread 152
code 564883ec40c744243c00000000488d44243c4889442428c7442420000000004c
code 8d054a00000031c931d24531c9ff15000000004889c68b44243c488904250000
code 0500b800000600ffd04885f6740e4889f1baffffffffff150000000048c70425
code 10000500010000004883c4405ec366904883ec286666662e0f1f840000000000
code 488b0425080005004885c074f3b840000600ffd031c9ff150000000031c04883
code c428c3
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
    let displacement = program.entries["main_window_hold"] as i32 - (start as i32 + 5);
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

fn return_to_guest(cpu: &mut CpuState, memory: &mut GuestMemory) -> Result<(), ExitReason> {
    let rsp = cpu.get(Register::Rsp);
    cpu.rip = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
    cpu.set(Register::Rsp, rsp + 8);
    Ok(())
}

/// What the supervisor can observe about the two sides.
#[derive(Default)]
struct Witness {
    /// HOLD entered (the exclusive window is held from here until release).
    hold_entered: AtomicBool,
    /// MARK ran on the second body.
    mark_ran: AtomicBool,
    /// Second guest thread id reported by HOLD (read from `S[0]`).
    second_tid: AtomicU64,
    /// Host thread that owns the window, with its name.
    owner: Mutex<String>,
    /// Ordered observations, printed in the report.
    events: Mutex<Vec<String>>,
}

impl Witness {
    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn owner(&self) -> String {
        self.owner.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

fn thread_label() -> String {
    let thread = std::thread::current();
    format!(
        "{:?} ({})",
        thread.id(),
        thread.name().unwrap_or("<unnamed>")
    )
}

#[test]
fn a_second_guest_body_does_not_hang_behind_a_held_exclusive_window() {
    // This binary has one test, so latching the concurrent executor here
    // cannot race another test in the same process. The concurrent executor
    // is what gives a guest body a shared access permit and a service callout
    // an exclusive window; the cooperative path never takes the gate.
    // SAFETY: this integration-test binary contains this one test, so no
    // other test thread reads or writes the environment concurrently.
    unsafe {
        std::env::set_var("XENORA_THREADS", "concurrent");
        std::env::set_var("XENORA_CONCURRENT_PAIR", "1");
    }

    let bytes = image();
    let pe = ParsedPe::parse(&bytes).unwrap();
    let loaded = pe.load_into_memory(&bytes).unwrap();
    let entry_point = loaded.entry_point;
    let mut memory = loaded.memory;
    for (base, len, permissions) in [
        (SHARED, 0x1000, MemoryPermissions::READ_WRITE),
        (STACK, STACK_LEN, MemoryPermissions::READ_WRITE),
        (TEB, 0x2000, MemoryPermissions::READ_WRITE),
        (SERVICE, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE),
    ] {
        memory.map_region(base, len, permissions).unwrap();
    }
    // A `ret` at each service address: the host service intercepts the block
    // entry, but a mis-registered address must not decode garbage.
    memory.write_bytes(HOLD, &[0xC3]).unwrap();
    memory.write_bytes(MARK, &[0xC3]).unwrap();

    let clock = Arc::new(MockClock::new(1_000_000));
    let state = Arc::new(ServicesState::new(clock));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    registry
        .bind_imports(&pe, &bytes, BASE, &mut memory)
        .unwrap();

    let mut cpu = CpuState::new(entry_point, STACK + STACK_LEN as u64 - 0x100);
    cpu.gs_base = TEB;
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    engine.set_import_registry(registry);

    let witness = Arc::new(Witness::default());
    let release = Arc::new((Mutex::new(false), Condvar::new()));

    {
        let witness = Arc::clone(&witness);
        let release = Arc::clone(&release);
        engine.register_service(HOLD, move |cpu, memory| {
            let owner = format!(
                "HOLD host service on {} at guest rip {:#x}",
                thread_label(),
                cpu.rip
            );
            *witness.owner.lock().unwrap() = owner.clone();
            let second = memory.read_u64(S_SECOND_TID).unwrap_or(0);
            witness.second_tid.store(second, Ordering::SeqCst);
            witness.record(format!("{owner}; second guest thread id = {second}"));
            witness.hold_entered.store(true, Ordering::SeqCst);
            // Publish the spin flag while the window is held. The second
            // body can only pass this point by entering translated code,
            // which the gate refuses while the window is held.
            memory
                .write_bytes(S_HOLD_FLAG, &1u64.to_le_bytes())
                .unwrap();
            let (lock, condvar) = &*release;
            let mut released = lock.lock().unwrap();
            while !*released {
                let (next, timeout) = condvar
                    .wait_timeout(released, Duration::from_secs(30))
                    .unwrap();
                released = next;
                if timeout.timed_out() && !*released {
                    witness.record("HOLD released by its own 30 s safety timeout");
                    break;
                }
            }
            drop(released);
            return_to_guest(cpu, memory)
        });
    }
    {
        let witness = Arc::clone(&witness);
        engine.register_service(MARK, move |cpu, memory| {
            witness.record(format!(
                "MARK host service on {} at guest rip {:#x}",
                thread_label(),
                cpu.rip
            ));
            witness.mark_ran.store(true, Ordering::SeqCst);
            return_to_guest(cpu, memory)
        });
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("window-holder-run".into())
        .spawn(move || {
            let scheduler = Scheduler::new(state, DEFAULT_QUANTUM);
            let result = scheduler.run(&mut engine, &mut memory, &cpu, BUDGET);
            let _ = done_tx.send((result, memory));
        })
        .unwrap();

    let hold_deadline = Instant::now() + BOUND;
    while !witness.hold_entered.load(Ordering::SeqCst) {
        if Instant::now() >= hold_deadline {
            release_window(&release);
            panic!(
                "the HOLD service never entered its exclusive window within {BOUND:?}; \
                 observed events: {:?}",
                witness.events()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // From here the window is held: the second body has the documented bound
    // to progress (MARK) or fail (the run ends) before the supervisor calls it
    // a hang.
    let deadline = Instant::now() + BOUND;
    let mut finished = None;
    while !witness.mark_ran.load(Ordering::SeqCst) {
        if let Ok(completion) = done_rx.try_recv() {
            finished = Some(completion);
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let progressed = witness.mark_ran.load(Ordering::SeqCst);
    let ended = finished.is_some();
    if !progressed && !ended {
        let report = format!(
            "HANG: the second guest body neither progressed nor failed within {BOUND:?} \
             while an exclusive window was held.\n\
             window owner: {}\n\
             second body: guest thread id {}, MARK not reached\n\
             main guest thread: blocked inside HOLD, holding the exclusive window\n\
             scheduler run: still executing on host thread \"window-holder-run\"\n\
             observed events: {:?}",
            witness.owner(),
            witness.second_tid.load(Ordering::SeqCst),
            witness.events()
        );
        release_window(&release);
        // Bounded join: after release the run should finish; if it does not,
        // report that too instead of blocking the test forever.
        let _ = done_rx.recv_timeout(RELEASE_BOUND);
        panic!("{report}");
    }

    release_window(&release);
    let (result, _memory) = match finished {
        Some(completion) => completion,
        None => done_rx
            .recv_timeout(RELEASE_BOUND)
            .expect("the released scheduler run did not finish within the release bound"),
    };
    worker.join().unwrap();
    match result {
        Ok(report) => eprintln!(
            "second body {} within {BOUND:?}; run outcome {:?} after {} instructions and {} turns",
            if progressed {
                "made progress"
            } else {
                "failed"
            },
            report.outcome,
            report.instructions,
            report.turns
        ),
        Err(reason) => eprintln!(
            "second body ended the run with {reason:?} within {BOUND:?} (a bounded failure, not a hang)"
        ),
    }
    assert!(
        progressed || ended,
        "the supervisor saw neither progress nor a bounded failure"
    );
}

fn release_window(release: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, condvar) = &**release;
    *lock.lock().unwrap() = true;
    condvar.notify_all();
}
