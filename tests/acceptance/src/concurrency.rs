// SPDX-License-Identifier: GPL-3.0-or-later

//! V3: the original concurrent guest in `fixtures/pe/acceptance-concurrency`.
//!
//! Every reported value is fixed by the synchronization contract regardless of
//! interleaving, so the same expectation must hold at every scheduler quantum.
//! The scheduler also promises that one program, quantum and clock interleave
//! the same way, so two runs at one quantum must retire the same number of
//! instructions.

use xenora_xtre::{ApplicationConfig, FailurePhase};

use crate::app::{self, Launch};
use crate::record::{Failure, FailureClass, Record};

pub const GUEST: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-concurrency/concurrent.exe");
const DEADLOCK: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-concurrency/deadlock.exe");
const FIXTURE: &str = "fixtures/pe/acceptance-concurrency";
const REPORT: &str = r"C:\v3.bin";
pub const QUANTA: [usize; 4] = [1, 7, 64, 4096];
const LIMITATIONS: &str = "One host thread and a cooperative scheduler: guest threads never run in \
     parallel, so no memory-ordering behaviour is exercised. No static TLS on worker threads, \
     APCs, alertable waits or XAsync cancellation.";

/// Names and contract values, in the order the guest emits them.
pub fn expected() -> Vec<(&'static str, u64)> {
    let values = (1..=3u64).flat_map(|producer| (0..40u64).map(move |item| producer * 1000 + item));
    let sum = values.clone().sum();
    let mix = values.fold(0u64, |acc, value| {
        acc ^ value.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    });
    vec![
        ("queue items consumed", 3 * 40),
        ("queue value sum", sum),
        ("queue value mix", mix),
        ("locked counter", 4 * 50),
        ("wait on abandoned mutex", 0x80),
        ("semaphore admissions", 6),
        ("most semaphore holders", 2),
        ("woken by manual-reset event", 4),
        ("woken by one auto-reset set", 1),
        ("woken by four auto-reset sets", 4),
        ("FLS callbacks", 4),
        ("FLS value sum", 11 + 12 + 13 + 14),
        ("main thread TLS value", 0x7777),
        ("woken by address", 3),
        ("wait after duplicate closed", 0),
        ("wait on worker event", 0),
        ("wait on closed handle", 0xffff_ffff),
        ("error of that wait", 6),
        ("submit after terminate refused", 1),
        ("dispatched work sum", 1 + 2),
        ("canceled callbacks", 1),
        ("termination callbacks", 1),
        ("thread-pool callbacks", 4),
        ("guest check failures", 0),
    ]
}

fn config(image: &[u8], name: &str, quantum: usize) -> ApplicationConfig {
    let mut config = ApplicationConfig::single(name, image.to_vec(), 0);
    config.gaming_runtime = true;
    config.scheduler_quantum = Some(quantum);
    config.step_budget = 5_000_000;
    config
}

/// The working guest at one quantum.
pub fn application(quantum: usize) -> ApplicationConfig {
    config(GUEST, "concurrent.exe", quantum)
}

pub fn report_words(launch: &Launch) -> Vec<u64> {
    launch
        .state
        .as_ref()
        .and_then(|state| state.file_contents(REPORT))
        .map(|bytes| {
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|&word| u64::from_le_bytes(word))
                .collect()
        })
        .unwrap_or_default()
}

fn record(case: String, quantum: usize, expected: String) -> Record {
    Record {
        milestone: "V3",
        fixture: FIXTURE.into(),
        case,
        engine: "dbt".into(),
        runtime: format!("XTRE, scheduler quantum {quantum}"),
        gpu_backend: "none",
        expected,
        actual: String::new(),
        cleanup: String::new(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

/// Check one finished run against the contract values.
pub fn check_run(quantum: usize, launch: &Launch, expected: &[(&str, u64)]) -> Record {
    let mut record = record(
        format!("scenarios/quantum-{quantum}"),
        quantum,
        format!("exit 0 and {} contract values", expected.len()),
    );
    let words = report_words(launch);
    record.actual = launch.summary();
    record.cleanup = format!("open handles {}", launch.open_handles());
    let differing: Vec<String> = expected
        .iter()
        .enumerate()
        .filter(|&(n, &(_, value))| words.get(n) != Some(&value))
        .map(|(n, &(name, value))| format!("{name}: {:?}, expected {value}", words.get(n)))
        .collect();
    let wrong = |detail: String| Some(Failure::new(FailureClass::WrongResult, detail));
    record.failure = match &launch.result {
        Err(failure) => wrong(format!("run failed: {failure}")),
        Ok(_) if !differing.is_empty() => wrong(differing.join("; ")),
        Ok(_) if words.len() != expected.len() => wrong(format!("{} values", words.len())),
        Ok(report) if report.exit_status != Some(0) => {
            wrong(format!("exit {:?}", report.exit_status))
        }
        Ok(_) => (launch.open_handles() != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

/// Two runs at one quantum must interleave identically.
fn check_replay(quantum: usize, first: &Launch, second: &Launch) -> Record {
    let mut record = record(
        format!("replay/quantum-{quantum}"),
        quantum,
        "identical instruction counts and reports".into(),
    );
    let count = |launch: &Launch| {
        launch
            .result
            .as_ref()
            .ok()
            .map(|report| report.instructions_executed)
    };
    record.actual = format!("{:?} and {:?} instructions", count(first), count(second));
    record.cleanup = "two independent sessions".into();
    record.failure = (count(first).is_none()
        || count(first) != count(second)
        || report_words(first) != report_words(second))
    .then(|| Failure::new(FailureClass::Divergence, record.actual.clone()));
    record
}

/// Crossed lock order must end the run as a deadlock, not spin or succeed.
fn check_deadlock(quantum: usize) -> Record {
    let mut record = record(
        format!("deadlock/quantum-{quantum}"),
        quantum,
        "execution ends as blocked within the instruction budget".into(),
    );
    let launch = app::launch(config(DEADLOCK, "deadlock.exe", quantum), |_| {});
    record.actual = launch.summary();
    record.cleanup = "session discarded; the guest cannot clean up a deadlock".into();
    record.failure = match &launch.result {
        Err(failure)
            if failure.phase == FailurePhase::Execution
                && failure.message.contains("guest thread is waiting") =>
        {
            None
        }
        _ => Some(Failure::new(
            FailureClass::WrongResult,
            record.actual.clone(),
        )),
    };
    record
}

/// The whole V3 suite.
pub fn run_v3() -> Vec<Record> {
    let expected = expected();
    let mut records = Vec::new();
    for quantum in QUANTA {
        let first = app::launch(application(quantum), |_| {});
        let second = app::launch(application(quantum), |_| {});
        records.push(check_run(quantum, &first, &expected));
        records.push(check_replay(quantum, &first, &second));
        records.push(check_deadlock(quantum));
    }
    // A deadlocked session leaves nothing behind for the next one.
    let after = app::launch(application(64), |_| {});
    let mut record = check_run(64, &after, &expected);
    record.case = "scenarios-after-deadlocks".into();
    records.push(record);
    records
}
