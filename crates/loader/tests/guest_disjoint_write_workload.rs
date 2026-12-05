// SPDX-License-Identifier: GPL-3.0-or-later

//! Write-intensive guest workload on disjoint per-worker pages with controlled
//! contention, comparing cooperative and parallel scheduling wall times.
//! Correctness is the exact per-worker and aggregate byte checksums; the
//! numbers are host-timing observations on the stated machine only.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_scheduled, run_synthetic_startup_scheduled_parallel,
};

const BUDGET: usize = 200_000_000;
const QUANTUM: usize = 64;
const ROUNDS: u32 = 24;
const REGION_STRIDE: u32 = 65536;
const WORKER_COUNTS: [u32; 4] = [1, 2, 4, 8];
const GUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MODULE: &str = "xenora_multicore_workload.dll";
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn fixture() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("disjoint-write-workload-{}", std::process::id()));
        std::fs::create_dir_all(&output).expect("create workload output directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/disjoint-write-workload/build.sh");
        let build = Command::new("sh").arg(script).arg(&output).output().unwrap();
        assert!(
            build.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        std::fs::read(output.join("disjoint-write-workload.exe")).expect("read workload guest")
    })
}

/// The byte total each worker must produce, derived from the fixture's own
/// definition: `(round + offset) as u8` for each 64-byte step of each round.
fn expected_worker_sum() -> u64 {
    let mut sum = 0u64;
    for round in 0..ROUNDS {
        let mut offset = 0u32;
        while offset < REGION_STRIDE {
            sum += u64::from((round.wrapping_add(offset)) as u8);
            offset += 64;
        }
    }
    sum
}

fn run(bytes: &[u8], workers: u32, parallel_workers: Option<usize>) -> Duration {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, Arc::clone(&state));
    let config_workers = workers;
    imports.register(MODULE, "XenoraWorkloadWorkers", move |_, _, _| {
        Ok(u64::from(config_workers))
    });
    let worker_reports = Arc::new(Mutex::new(Vec::new()));
    let observations = Arc::clone(&worker_reports);
    imports.register(MODULE, "XenoraWorkloadWorker", move |args, _, _| {
        observations
            .lock()
            .unwrap()
            .push((args.rcx as u32, args.rdx as u32, args.r8));
        Ok(1)
    });
    let totals = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&totals);
    imports.register(MODULE, "XenoraWorkloadTotal", move |args, _, _| {
        *observed.lock().unwrap() = Some((args.rcx as u32, args.rdx));
        Ok(1)
    });

    let start = Instant::now();
    let result = if let Some(parallel) = parallel_workers {
        run_synthetic_startup_scheduled_parallel(
            bytes,
            LAYOUT,
            imports,
            Arc::clone(&state),
            BUDGET,
            QUANTUM,
            parallel,
            |_| {},
        )
    } else {
        run_synthetic_startup_scheduled(
            bytes,
            LAYOUT,
            imports,
            Arc::clone(&state),
            BUDGET,
            QUANTUM,
            |_| {},
        )
    }
    .expect("start disjoint write workload guest");
    let elapsed = start.elapsed();

    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    let expected = expected_worker_sum();
    let reports = worker_reports.lock().unwrap();
    assert_eq!(reports.len(), workers as usize);
    let mut indexes = BTreeSet::new();
    for &(index, rounds, sum) in reports.iter() {
        assert!(indexes.insert(index), "duplicate worker index {index}");
        assert_eq!(rounds, ROUNDS, "worker {index} round count");
        assert_eq!(sum, expected, "worker {index} byte checksum");
    }
    let total = totals.lock().unwrap().expect("aggregate report");
    assert_eq!(total.0, workers);
    assert_eq!(total.1, expected * u64::from(workers));
    elapsed
}

fn measured(workers: u32, parallel_workers: Option<usize>) -> Duration {
    let bytes = fixture();
    thread::scope(|scope| {
        let (finished, waiting) = mpsc::channel::<()>();
        let deadline = Instant::now() + GUEST_TIMEOUT;
        scope.spawn(move || {
            if waiting.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                eprintln!("disjoint workload run exceeded {GUEST_TIMEOUT:?}");
                std::process::abort();
            }
        });
        let elapsed = run(bytes, workers, parallel_workers);
        drop(finished);
        elapsed
    })
}

/// Median-of-five wall times for cooperative and parallel runs. Host timing
/// evidence only: valid on the machine that produced it, never a projection.
#[test]
#[ignore = "host wall-clock measurement; run explicitly on an idle machine"]
fn disjoint_write_wall_clock_distribution() {
    for workers in WORKER_COUNTS {
        let mut cooperative = Vec::new();
        for _ in 0..5 {
            cooperative.push(measured(workers, None));
        }
        cooperative.sort_unstable();
        println!(
            "disjoint cooperative {workers} guest workers: median {:?}, samples {:?}",
            cooperative[2], cooperative
        );
        let mut parallel = Vec::new();
        for _ in 0..5 {
            parallel.push(measured(workers, Some(workers as usize)));
        }
        parallel.sort_unstable();
        println!(
            "disjoint parallel {workers} native workers: median {:?}, samples {:?}",
            parallel[2], parallel
        );
    }
}

#[test]
fn disjoint_write_workload_is_correct_cooperative_and_parallel() {
    for workers in [1, 4] {
        measured(workers, None);
        measured(workers, Some(workers as usize));
    }
}
