// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic replay of a recorded failure report.
//!
//! The first run fails inside [`FailureReport::capture_collect`], which writes
//! the rendered report (seed, configuration, fixture identity, execution
//! metadata, thread state, log tail and rerun command) to an artifact file.
//! The test then reconstructs the same report from the recorded inputs, runs
//! the same deterministic body again and requires a byte-for-byte identical
//! report. A different seed must produce a different report, proving the
//! comparison is not vacuous.

#[path = "support/failure_report.rs"]
mod failure_report;

use std::path::Path;

use failure_report::{FailureReport, FixtureIdentity, ThreadSnapshot};

const PACKAGE: &str = "xenora-loader";
const BINARY: &str = "failure_replay";
const TEST: &str = "a_recorded_failure_replays_byte_for_byte";
const SEED: u64 = 7;
const FIXTURE: &[u8] = b"synthetic semaphore handoff fixture";

fn report(seed: u64, directory: Option<&Path>) -> FailureReport {
    let mut report = FailureReport::new(PACKAGE, BINARY, TEST)
        .seed(seed)
        .config("XENORA_CONCURRENT_PAIR", "1")
        .config("XENORA_CONCURRENT_SLICES", "4")
        .fixture(FixtureIdentity::from_bytes(
            "synthetic-semaphore.pe",
            FIXTURE,
        ))
        .metadata("engine", "dbt")
        .metadata("service", "KERNEL32!ReleaseSemaphore");
    if let Some(directory) = directory {
        report = report.artifact_dir(directory);
    }
    report
}

/// A deterministic failing session: the same seed always produces the same
/// log, thread state and panic message.
fn failing_session(report: &mut FailureReport, seed: u64) {
    report.log(format!("seed {seed}: worker 1 released semaphore 2"));
    report.thread(ThreadSnapshot::new("worker-3", "Blocked").waiting_on("semaphore 2"));
    report.log("worker 3 did not observe the release");
    let observed = seed % 5;
    assert_eq!(
        observed, 4,
        "simulated lost handoff for seed {seed} (observed {observed})"
    );
}

#[test]
fn a_recorded_failure_replays_byte_for_byte() {
    let directory =
        std::env::temp_dir().join(format!("xenora-failure-replay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);

    let recorded = report(SEED, Some(&directory))
        .capture_collect(|report| failing_session(report, SEED))
        .expect_err("the synthetic session must fail");
    let artifact = directory.join(recorded.artifact_name());
    let text = std::fs::read_to_string(&artifact).expect("the failure artifact was written");
    assert_eq!(text, recorded.render(), "artifact differs from the report");

    for needle in [
        "seed: 7",
        "XENORA_CONCURRENT_PAIR=1",
        "name: synthetic-semaphore.pe",
        "digest: fnv1a64:",
        "engine: dbt",
        "worker-3: Blocked (waiting on semaphore 2)",
        "simulated lost handoff for seed 7",
        "cargo test -p xenora-loader --test failure_replay",
    ] {
        assert!(text.contains(needle), "{needle:?} missing from:\n{text}");
    }

    // Re-run the recorded failure from its inputs alone.
    let replayed = report(SEED, None)
        .capture_collect(|report| failing_session(report, SEED))
        .expect_err("the replayed session must fail the same way");
    assert_eq!(replayed.render(), text, "replay diverged from the record");

    // A different seed must not reproduce the same report.
    let other = report(SEED + 1, None)
        .capture_collect(|report| failing_session(report, SEED + 1))
        .expect_err("the other seed also fails");
    assert_ne!(other.render(), text, "the seed is not part of the record");

    std::fs::remove_dir_all(&directory).ok();
}
