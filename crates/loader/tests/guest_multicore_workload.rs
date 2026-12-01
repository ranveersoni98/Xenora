// SPDX-License-Identifier: GPL-3.0-or-later

//! Fixed-total guest CPU workload and cooperative scheduler timing baseline.
//!
//! Run the checked baseline with `cargo test -p xenora-loader --test
//! guest_multicore_workload -- --nocapture`. For elapsed-time samples use
//! `cargo test --release -p xenora-loader --test guest_multicore_workload --
//! --ignored --nocapture` on an otherwise idle host. Every timed run checks
//! the same outputs as the baseline. These samples include guest startup
//! and teardown, and measure cooperative execution on one host thread. A
//! host watchdog fails the test process if any individually checked guest
//! run exceeds 60 seconds, independently of the guest instruction budget.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};
use xenora_loader::{ExitReason, ImportRegistry};

const WORKER_COUNTS: [u32; 4] = [1, 2, 4, 8];
const ITEMS: u32 = 65_536;
const BUDGET: usize = 5_000_000;
const QUANTUM: usize = 64;
const BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const GUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MODULE: &str = "xenora_multicore_workload.dll";
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

#[derive(Clone, Copy, Debug)]
struct WorkerReport {
    index: u32,
    count: u32,
    sum: u64,
    thread: u32,
    teb: u64,
}

#[derive(Default)]
struct Reports {
    config_reads: usize,
    workers: Vec<WorkerReport>,
    total: Option<(u32, u64, u32, u64)>,
}

struct Sample {
    elapsed: Duration,
    instructions: usize,
}

fn fixture() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("multicore-workload-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/multicore-workload/build.sh");
        std::fs::create_dir_all(&output).expect("create workload output directory");
        let log_path = output.join("build.log");
        let log = File::create(&log_path).expect("create workload build log");
        let mut build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .process_group(0)
            .stdout(log.try_clone().expect("duplicate build log"))
            .stderr(log)
            .spawn()
            .expect("build original multicore workload PE");
        let deadline = Instant::now() + BUILD_TIMEOUT;
        let status = loop {
            if let Some(status) = build.try_wait().expect("poll fixture build") {
                break status;
            }
            if Instant::now() >= deadline {
                let group = i32::try_from(build.id()).expect("native process ID");
                // SAFETY: the shell was started in its own process group. A
                // negative PID kills that group, including the compiler/linker.
                let killed = unsafe { libc::kill(-group, libc::SIGKILL) };
                if killed != 0 {
                    // The process may have exited between polling and signalling.
                    let _ = build.kill();
                }
                let _ = build.wait();
                panic!("fixture build exceeded {BUILD_TIMEOUT:?}; see {log_path:?}");
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            status.success(),
            "fixture build failed: {}",
            std::fs::read_to_string(&log_path).expect("read workload build log")
        );
        std::fs::read(output.join("multicore-workload.exe")).expect("read workload guest")
    })
}

// Closed-form prefix for the sum of squares, independent of the guest's loop.
fn square_prefix(n: u32) -> u64 {
    let n = u64::from(n);
    n * (n + 1) * (2 * n + 1) / 6
}

fn run(workers: u32, quantum: usize) -> Sample {
    let bytes = fixture();
    thread::scope(|scope| {
        let (finished, waiting) = mpsc::channel::<()>();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        scope.spawn(move || {
            if waiting.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                eprintln!(
                    "guest run exceeded {GUEST_TIMEOUT:?}: {workers} workers, quantum {quantum}"
                );
                // A blocked host scheduler cannot be interrupted by the guest
                // instruction budget. Terminate this test executable so Cargo
                // observes a failing process instead of an unbounded test.
                std::process::abort();
            }
        });
        let sample = run_checked(bytes, workers, quantum);
        drop(finished);
        sample
    })
}

fn run_checked(bytes: &[u8], workers: u32, quantum: usize) -> Sample {
    let reports = Arc::new(Mutex::new(Reports::default()));
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));

    let config = Arc::clone(&reports);
    imports.register(MODULE, "XenoraWorkloadWorkers", move |_, _, _| {
        config.lock().unwrap().config_reads += 1;
        Ok(u64::from(workers))
    });
    let observations = Arc::clone(&reports);
    imports.register(MODULE, "XenoraWorkloadWorker", move |args, cpu, _| {
        let mut reports = observations.lock().unwrap();
        if reports.workers.len() >= workers as usize || reports.total.is_some() {
            return Err(ExitReason::ServiceAbiViolation);
        }
        reports.workers.push(WorkerReport {
            index: args.rcx as u32,
            count: args.rdx as u32,
            sum: args.r8,
            thread: args.r9 as u32,
            teb: cpu.gs_base,
        });
        Ok(1)
    });
    let observations = Arc::clone(&reports);
    let live_state = Arc::clone(&state);
    imports.register(MODULE, "XenoraWorkloadTotal", move |args, cpu, _| {
        let mut reports = observations.lock().unwrap();
        if reports.total.is_some() || live_state.open_handle_count() != 0 {
            return Err(ExitReason::ServiceAbiViolation);
        }
        reports.total = Some((args.rcx as u32, args.rdx, args.r8 as u32, cpu.gs_base));
        Ok(1)
    });

    let start = Instant::now();
    let result = run_synthetic_startup_scheduled(
        bytes,
        LAYOUT,
        imports,
        Arc::clone(&state),
        BUDGET,
        quantum,
        |_| {},
    )
    .expect("start workload guest");
    let elapsed = start.elapsed();

    let mut reports = reports.lock().unwrap();
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "{workers} workers, quantum {quantum}: {:?}",
        reports.workers
    );
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
    assert_eq!(reports.config_reads, 1);
    assert_eq!(reports.workers.len(), workers as usize);
    let (count, sum, main_thread, main_teb) = reports.total.expect("joined aggregate report");
    assert_eq!((count, sum), (ITEMS, square_prefix(ITEMS)));
    assert_eq!(main_thread, state.thread_id);
    assert_ne!(main_teb, 0);
    reports.workers.sort_unstable_by_key(|report| report.index);
    let width = ITEMS / workers;
    let mut thread_ids = BTreeSet::from([main_thread]);
    let mut tebs = BTreeSet::from([main_teb]);
    for (index, report) in (0..workers).zip(&reports.workers) {
        assert_eq!(report.index, index);
        assert_eq!(report.count, width);
        assert_eq!(
            report.sum,
            square_prefix((index + 1) * width) - square_prefix(index * width),
            "worker {index}"
        );
        assert_ne!(report.thread, 0);
        assert_ne!(report.teb, 0);
        assert!(
            thread_ids.insert(report.thread),
            "duplicate guest worker ID"
        );
        assert!(tebs.insert(report.teb), "duplicate guest worker TEB");
    }
    let instructions = result.execution.instructions_executed;
    assert!((1..BUDGET).contains(&instructions));
    Sample {
        elapsed,
        instructions,
    }
}

#[test]
fn fixed_total_work_is_correct_for_every_guest_worker_count() {
    for workers in WORKER_COUNTS {
        let sample = run(workers, QUANTUM);
        println!(
            "cooperative baseline: {workers} workers, {ITEMS} items, {} guest instructions, {:?}",
            sample.instructions, sample.elapsed
        );
    }
}

#[test]
#[ignore = "opt-in timing sample; run release on an otherwise idle machine"]
fn cooperative_wall_clock_distribution() {
    const SAMPLES: usize = 5;
    match std::thread::available_parallelism() {
        Ok(capacity) => println!("host available parallelism: {capacity}"),
        Err(error) => println!("host available parallelism could not be detected: {error}"),
    }
    println!("cooperative scheduler only, one guest thread executes at any instant");
    for workers in WORKER_COUNTS {
        let _warmup = run(workers, QUANTUM);
        let mut times = Vec::with_capacity(SAMPLES);
        let mut instructions = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let sample = run(workers, QUANTUM);
            times.push(sample.elapsed);
            instructions.push(sample.instructions);
        }
        times.sort_unstable();
        println!(
            "{workers} workers: {ITEMS} items, {SAMPLES} samples, min {:?}, median {:?}, max {:?}, guest instruction counts {instructions:?}",
            times[0],
            times[SAMPLES / 2],
            times[SAMPLES - 1]
        );
    }
}
