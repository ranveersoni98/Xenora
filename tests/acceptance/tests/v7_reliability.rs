// SPDX-License-Identifier: GPL-3.0-or-later

//! V7 short soak with negative controls for the detectors. Longer soaks run
//! from `xenora-acceptance v7`. This file is its own test binary, so other
//! tests do not disturb the process measurements; its tests take one lock.

use std::sync::Mutex;

use xenora_acceptance::record::{FailureClass, Record, assert_gate};
use xenora_acceptance::reliability::{self, TOTAL_LIMIT, leaking, soak};

static PROCESS: Mutex<()> = Mutex::new(());
const ITERATIONS: usize = 8;

fn measure() -> std::sync::MutexGuard<'static, ()> {
    PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn repeated_workloads_stay_identical_and_bounded() {
    let _guard = measure();
    let records = reliability::run_v7(&reliability::HEADLESS, ITERATIONS);
    assert_gate(&records);
    assert_eq!(records.len(), reliability::HEADLESS.len());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn repeated_metal_workloads_stay_identical_and_bounded() {
    let _guard = measure();
    let records = reliability::run_v7(&reliability::METAL, ITERATIONS);
    assert_gate(&records);
    assert_eq!(records.len(), reliability::METAL.len());
}

fn steady(actual: &str) -> Vec<Record> {
    vec![Record {
        milestone: "V7",
        fixture: "control".into(),
        case: "control".into(),
        engine: "n/a".into(),
        runtime: "control".into(),
        gpu_backend: "none",
        expected: String::new(),
        actual: actual.into(),
        cleanup: String::new(),
        limitations: "",
        failure: None,
        blocker: None,
    }]
}

fn class(record: &Record) -> Option<FailureClass> {
    record.failure.as_ref().map(|f| f.class)
}

#[test]
#[cfg(target_os = "macos")]
fn deliberate_leaks_and_drift_are_detected() {
    let _guard = measure();
    let clean = soak("clean", "none", 12, || steady("same"));
    assert_eq!(class(&clean), None, "{:?}", clean.failure);

    let mut held = Vec::new();
    let memory = soak("memory", "none", 12, || {
        held.push(vec![1u8; 4 << 20]);
        steady("same")
    });
    assert_eq!(
        class(&memory),
        Some(FailureClass::Leak),
        "{}",
        memory.cleanup
    );

    let mut files = Vec::new();
    let descriptors = soak("descriptors", "none", 12, || {
        files.push(std::fs::File::open("/dev/null").expect("open"));
        steady("same")
    });
    assert_eq!(class(&descriptors), Some(FailureClass::Leak));

    let mut parked = Vec::new();
    let threads = soak("threads", "none", 12, || {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        parked.push((release, std::thread::spawn(move || wait.recv())));
        steady("same")
    });
    assert_eq!(class(&threads), Some(FailureClass::Leak));
    for (release, thread) in parked {
        drop(release);
        assert!(thread.join().expect("parked thread").is_err());
    }

    let mut n = 0;
    let drift = soak("drift", "none", 12, || {
        n += 1;
        steady(if n == 7 { "changed" } else { "same" })
    });
    assert_eq!(class(&drift), Some(FailureClass::Divergence));
    std::hint::black_box((held, files));
}

/// Only Metal workloads may gain a thread.
#[test]
fn only_metal_workloads_have_thread_slack() {
    assert_eq!(reliability::thread_slack("none"), 0);
    assert_eq!(reliability::thread_slack("reference"), 0);
    assert_eq!(
        reliability::thread_slack("metal"),
        reliability::METAL_THREAD_SLACK
    );
}

/// A step that then stays level is caching; a climb is a leak.
#[test]
fn a_plateau_passes_and_a_climb_fails() {
    let step = TOTAL_LIMIT * 2;
    let plateau: Vec<u64> = (0..12).map(|n| if n < 3 { 0 } else { step }).collect();
    assert_eq!(leaking(&plateau), None);
    let climb: Vec<u64> = (0..12).map(|n| n * (4 << 20)).collect();
    assert!(leaking(&climb).is_some());
    let small: Vec<u64> = (0..12).map(|n| n * 1024).collect();
    assert_eq!(leaking(&small), None);
}
