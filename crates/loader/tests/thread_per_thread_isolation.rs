// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-guest-thread state isolation under simultaneous host threads.
//!
//! The concurrent executor may run different guest threads on different host
//! threads at the same time, so every piece of state a service keys by the
//! caller's TEB must stay private to that TEB:
//!
//! - the Win32 last error (`SetLastError` / `GetLastError`),
//! - the CRT errno cell (`_set_errno` / `_errno`),
//! - dynamic TLS values (`TlsSetValue` / `TlsGetValue2`),
//! - the TEB CLIENT_ID read by `GetCurrentThreadId`,
//! - and the caller's CPU registers.
//!
//! Every worker runs several rounds. In each round it writes a value derived
//! from its own index and the round, waits on a barrier so every worker has
//! written before any worker reads, then reads each service back and records
//! any disagreement with its own expected value. If two TEBs aliased, at
//! least one worker would read another worker's value after that barrier.
//!
//! Round zero also proves real overlap: each worker enters a guarded region,
//! increments a shared counter, and waits until the counter reaches the full
//! worker count before calling `GetLastError`. The recorded peak must equal
//! the worker count, so the test fails unless all workers were inside the
//! region at the same time.
//!
//! The whole run executes on a helper thread supervised by a wall-clock
//! limit. A stuck run cannot be joined, so on timeout the helper is left
//! detached and the failure reports each worker's round and stage; that is
//! evidence of where it wedged instead of hanging the test binary.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceHandler, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

/// Guest threads that run at the same time.
const THREADS: usize = 8;
/// Write/barrier/read rounds per worker.
const ROUNDS: usize = 32;
/// First per-thread TEB; every worker gets its own page-aligned TEB.
const TEB_BASE: u64 = 0x7ffd_0000;
const TEB_STRIDE: u64 = 0x10000;
/// TEB CLIENT_ID: the thread ID `gs:[0x48]` exposes to the guest.
const TEB_CLIENT_THREAD: u64 = 0x48;
/// Guest scratch the CPU starts on; services that need an out pointer use it.
const SCRATCH: u64 = 0x1000;
/// Wall-clock limit for the whole run.
const LIMIT: Duration = Duration::from_secs(60);

/// The service entry points, resolved once and cloned per worker. Each handler
/// is already shared behind an `Arc`, so all workers call the same closures.
#[derive(Clone)]
struct Calls {
    set_last_error: ServiceHandler,
    get_last_error: ServiceHandler,
    get_current_thread_id: ServiceHandler,
    tls_set_value: ServiceHandler,
    tls_get_value2: ServiceHandler,
    set_errno: ServiceHandler,
    errno_address: ServiceHandler,
}

fn handler(registry: &ImportRegistry, module: &str, symbol: &str) -> ServiceHandler {
    registry
        .resolve(module, &ImportName::Name(symbol.to_owned()))
        .unwrap_or_else(|| panic!("{module}!{symbol} is registered"))
        .handler
        .clone()
}

/// Invoke one Win64 service with up to four integer arguments.
fn call(
    handler: &ServiceHandler,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    args: &[u64],
) -> Result<u64, ExitReason> {
    for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
        .into_iter()
        .zip(args.iter().copied())
    {
        cpu.set(register, value);
    }
    handler(&Win64Args::new(cpu), cpu, memory)
}

struct Shared {
    barrier: Barrier,
    /// Workers currently inside the round-zero service region.
    in_call: AtomicUsize,
    /// Highest value `in_call` reached.
    peak: AtomicUsize,
    /// Highest round any worker started.
    round: AtomicUsize,
    /// Per-worker progress: round * 10 + phase.
    stage: [AtomicUsize; THREADS],
}

impl Shared {
    fn new() -> Self {
        Self {
            barrier: Barrier::new(THREADS),
            in_call: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            round: AtomicUsize::new(0),
            stage: std::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    fn enter(&self, worker: usize, round: usize, phase: usize) {
        self.round.fetch_max(round, Ordering::SeqCst);
        self.stage[worker].store(round * 10 + phase, Ordering::SeqCst);
    }
}

fn check_u32(
    mismatches: &mut Vec<String>,
    worker: usize,
    round: usize,
    field: &str,
    expected: u32,
    actual: Result<u64, ExitReason>,
) {
    match actual {
        Ok(value) if value as u32 == expected => {}
        Ok(value) => mismatches.push(format!(
            "worker {worker} round {round} {field}: expected {expected:#x}, got {:#x}",
            value as u32
        )),
        Err(reason) => mismatches.push(format!(
            "worker {worker} round {round} {field}: expected {expected:#x}, call failed: {reason:?}"
        )),
    }
}

fn check_u64(
    mismatches: &mut Vec<String>,
    worker: usize,
    round: usize,
    field: &str,
    expected: u64,
    actual: Result<u64, ExitReason>,
) {
    match actual {
        Ok(value) if value == expected => {}
        Ok(value) => mismatches.push(format!(
            "worker {worker} round {round} {field}: expected {expected:#x}, got {value:#x}"
        )),
        Err(reason) => mismatches.push(format!(
            "worker {worker} round {round} {field}: expected {expected:#x}, call failed: {reason:?}"
        )),
    }
}

/// Run one worker and return every observed disagreement with its own state.
fn worker(
    worker: usize,
    calls: &Calls,
    shared: &Shared,
    tls_index: u64,
) -> Vec<String> {
    let teb = TEB_BASE + worker as u64 * TEB_STRIDE;
    let thread_id = 0x100 + worker as u32;
    let mut mismatches = Vec::new();

    let mut memory = GuestMemory::new();
    memory
        .map_region(
            TEB_BASE,
            (TEB_STRIDE * THREADS as u64) as usize,
            MemoryPermissions::READ_WRITE,
        )
        .expect("map the shared TEB span");
    memory
        .map_region(SCRATCH, 0x1000, MemoryPermissions::READ_WRITE)
        .expect("map worker scratch");
    memory
        .write_u32(teb + TEB_CLIENT_THREAD, thread_id)
        .expect("publish this thread's TEB CLIENT_ID");

    let mut cpu = CpuState::new(0x1000, 0x2000);
    cpu.gs_base = teb;

    for round in 0..ROUNDS {
        let last_error = 0x1000 + worker as u32 * 0x100 + round as u32;
        let errno = 0x100 + worker as u32 * 0x10 + round as u32;
        let tls_value = 0xa000 + worker as u64 * 0x100 + round as u64;
        let rbx = 0xbb00 + worker as u64 * 0x100 + round as u64;

        shared.enter(worker, round, 1);
        check_u64(
            &mut mismatches,
            worker,
            round,
            "TlsSetValue",
            1,
            call(
                &calls.tls_set_value,
                &mut cpu,
                &mut memory,
                &[tls_index, tls_value],
            ),
        );
        check_u64(
            &mut mismatches,
            worker,
            round,
            "_set_errno",
            0,
            call(&calls.set_errno, &mut cpu, &mut memory, &[errno as u64]),
        );
        check_u64(
            &mut mismatches,
            worker,
            round,
            "SetLastError",
            0,
            call(
                &calls.set_last_error,
                &mut cpu,
                &mut memory,
                &[last_error as u64],
            ),
        );
        cpu.set(Register::Rbx, rbx);

        shared.enter(worker, round, 2);
        shared.barrier.wait();

        shared.enter(worker, round, 3);
        let observed_last_error = if round == 0 {
            // Overlap witness: stay inside until every worker is inside too.
            let inside = shared.in_call.fetch_add(1, Ordering::SeqCst) + 1;
            shared.peak.fetch_max(inside, Ordering::SeqCst);
            while shared.in_call.load(Ordering::SeqCst) < THREADS {
                std::hint::spin_loop();
            }
            let value = call(&calls.get_last_error, &mut cpu, &mut memory, &[]);
            shared.in_call.fetch_sub(1, Ordering::SeqCst);
            value
        } else {
            call(&calls.get_last_error, &mut cpu, &mut memory, &[])
        };
        check_u32(
            &mut mismatches,
            worker,
            round,
            "GetLastError",
            last_error,
            observed_last_error,
        );
        check_u32(
            &mut mismatches,
            worker,
            round,
            "GetCurrentThreadId",
            thread_id,
            call(&calls.get_current_thread_id, &mut cpu, &mut memory, &[]),
        );
        check_u32(
            &mut mismatches,
            worker,
            round,
            "TEB CLIENT_ID",
            thread_id,
            memory
                .read_u32(teb + TEB_CLIENT_THREAD)
                .map(u64::from)
                .map_err(ExitReason::MemoryFault),
        );
        let errno_address = call(&calls.errno_address, &mut cpu, &mut memory, &[]);
        check_u32(
            &mut mismatches,
            worker,
            round,
            "_errno value",
            errno,
            errno_address.and_then(|address| {
                memory.read_u32(address).map(u64::from).map_err(ExitReason::MemoryFault)
            }),
        );
        check_u64(
            &mut mismatches,
            worker,
            round,
            "TlsGetValue2",
            tls_value,
            call(&calls.tls_get_value2, &mut cpu, &mut memory, &[tls_index]),
        );
        if cpu.get(Register::Rbx) != rbx {
            mismatches.push(format!(
                "worker {worker} round {round} RBX: expected {rbx:#x}, got {:#x}",
                cpu.get(Register::Rbx)
            ));
        }

        shared.enter(worker, round, 4);
        shared.barrier.wait();
    }
    mismatches
}

fn run() -> (Vec<Vec<String>>, usize) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let calls = Calls {
        set_last_error: handler(&registry, "kernel32.dll", "SetLastError"),
        get_last_error: handler(&registry, "kernel32.dll", "GetLastError"),
        get_current_thread_id: handler(&registry, "kernel32.dll", "GetCurrentThreadId"),
        tls_set_value: handler(&registry, "kernel32.dll", "TlsSetValue"),
        tls_get_value2: handler(&registry, "kernel32.dll", "TlsGetValue2"),
        set_errno: handler(&registry, "ucrtbase.dll", "_set_errno"),
        errno_address: handler(&registry, "ucrtbase.dll", "_errno"),
    };
    // One dynamic TLS index shared by every worker, so a per-thread alias
    // would be visible as one worker reading another's value.
    let mut scratch_memory = GuestMemory::new();
    scratch_memory
        .map_region(TEB_BASE, 0x1000, MemoryPermissions::READ_WRITE)
        .expect("map TLS allocation TEB");
    let mut scratch_cpu = CpuState::new(0x1000, 0x2000);
    scratch_cpu.gs_base = TEB_BASE;
    let tls_index = call(
        &handler(&registry, "kernel32.dll", "TlsAlloc"),
        &mut scratch_cpu,
        &mut scratch_memory,
        &[],
    )
    .expect("TlsAlloc succeeds");

    let shared = Arc::new(Shared::new());
    let (sender, receiver) = mpsc::channel();
    let helper = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            let handles: Vec<_> = (0..THREADS)
                .map(|worker_index| {
                    let calls = calls.clone();
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || worker(worker_index, &calls, &shared, tls_index))
                })
                .collect();
            let results: Vec<Vec<String>> = handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect();
            let peak = shared.peak.load(Ordering::SeqCst);
            sender.send((results, peak)).expect("supervisor listens");
        })
    };

    match receiver.recv_timeout(LIMIT) {
        Ok(run) => {
            helper.join().expect("the isolation run thread panicked");
            run
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let stages: Vec<usize> = shared
                .stage
                .iter()
                .map(|stage| stage.load(Ordering::SeqCst))
                .collect();
            panic!(
                "per-thread isolation did not finish within {LIMIT:?}: round={} in_call={} \
                 peak={} stages={stages:?} (round*10+phase; the helper thread is detached)",
                shared.round.load(Ordering::SeqCst),
                shared.in_call.load(Ordering::SeqCst),
                shared.peak.load(Ordering::SeqCst),
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => match helper.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("the isolation run ended without a result"),
        },
    }
}

#[test]
fn per_thread_services_never_cross_talk_and_workers_overlap() {
    let (results, peak) = run();
    assert_eq!(
        peak, THREADS,
        "the round-zero overlap witness never saw all workers inside at once"
    );
    for (worker, mismatches) in results.iter().enumerate() {
        assert_eq!(
            mismatches,
            &Vec::<String>::new(),
            "worker {worker} observed another thread's state"
        );
    }
}
