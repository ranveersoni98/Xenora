// SPDX-License-Identifier: GPL-3.0-or-later

//! Demonstrates the deterministic failure-report harness
//! (`support/failure_report.rs`) on a real Xenora subsystem: the guest
//! scheduler running KERNEL32 semaphore services through the DBT engine.
//!
//! The first test wires the harness around a scheduled semaphore handoff.
//! The second deliberately fails inside the harness so the exact failure
//! report is visible in the test output (`--nocapture`) while the test itself
//! still passes under `#[should_panic]`.

mod support;

use support::Guest;
use xenora_loader::scheduler::Outcome;

#[path = "support/failure_report.rs"]
mod failure_report;

use failure_report::{FailureReport, ThreadSnapshot};

const PACKAGE: &str = "xenora-loader";
const BINARY: &str = "failure_report_demo";

const IMPORTS: &[(&str, &str)] = &[
    ("KERNEL32.dll", "CreateSemaphoreA"),
    ("KERNEL32.dll", "ReleaseSemaphore"),
    ("KERNEL32.dll", "WaitForSingleObject"),
    ("KERNEL32.dll", "CloseHandle"),
];

/// `WAIT_TIMEOUT`, returned when a zero-timeout wait finds no token.
const WAIT_TIMEOUT: u64 = 258;

/// Exercise the scheduler and the standard semaphore services under the
/// harness. A lost handoff fails with the seed, environment, thread state,
/// log tail and rerun command attached.
#[test]
fn scheduled_semaphore_handoff_is_reported() {
    FailureReport::new(PACKAGE, BINARY, "scheduled_semaphore_handoff_is_reported").capture(
        |report| {
            let mut guest = Guest::new(IMPORTS, &[]);
            report.log("loaded guest image and bound KERNEL32 semaphore services");

            // CreateSemaphoreA(attributes, initial_count, maximum, name):
            // start at zero so the single release below is the only token.
            // An initial count of 1 would leave a second token that the
            // zero-timeout wait after the scheduled one legitimately takes.
            let semaphore = guest.call("CreateSemaphoreA", &[0, 0, 4, 0]);
            assert_ne!(semaphore, 0, "CreateSemaphoreA returned no handle");
            report.log(format!("created semaphore handle {semaphore:#x}"));
            report.thread(ThreadSnapshot::new("main", "Running"));

            let released = guest.scheduled("ReleaseSemaphore", &[semaphore, 1, 0], 64, 10_000);
            report.log(format!(
                "release: outcome={:?} turns={} instructions={} peak_threads={}",
                released.outcome, released.turns, released.instructions, released.peak_threads
            ));
            report.thread(ThreadSnapshot::new(
                "main",
                format!("{:?}", released.outcome),
            ));
            assert_eq!(
                released.outcome,
                Outcome::Halted,
                "release did not return to the scheduler cleanly"
            );

            let waited = guest.scheduled("WaitForSingleObject", &[semaphore, 0], 64, 10_000);
            report.log(format!(
                "wait: outcome={:?} turns={} instructions={} peak_threads={}",
                waited.outcome, waited.turns, waited.instructions, waited.peak_threads
            ));
            report.thread(
                ThreadSnapshot::new("main", format!("{:?}", waited.outcome))
                    .waiting_on(format!("semaphore {semaphore:#x}")),
            );
            assert_eq!(
                waited.outcome,
                Outcome::Halted,
                "wait did not return to the scheduler cleanly"
            );

            // The scheduled wait consumed the only token, so a zero-timeout
            // wait now times out instead of being handed the same token twice.
            let after = guest.call("WaitForSingleObject", &[semaphore, 0]);
            report.log(format!("second wait: {after}"));
            assert_eq!(
                after, WAIT_TIMEOUT,
                "the scheduled wait did not consume the released token"
            );

            guest.call("CloseHandle", &[semaphore]);
            report.log("closed semaphore handle");
        },
    );
}

/// Proves the rendered failure report contains every documented section.
#[test]
fn report_renders_every_section() {
    let mut report = FailureReport::new(PACKAGE, BINARY, "report_renders_every_section")
        .seed(7)
        .config("XENORA_CONCURRENT_PAIR", "1");
    report.log("worker 3 parked on semaphore 2");
    report.thread(ThreadSnapshot::new("worker-3", "Blocked").waiting_on("semaphore 2"));
    let rendered = report.render();
    for needle in [
        "test: failure_report_demo::report_renders_every_section",
        "seed: 7",
        "XENORA_CONCURRENT_PAIR=1",
        "worker-3: Blocked (waiting on semaphore 2)",
        "1 | worker 3 parked on semaphore 2",
        "panic: none",
        "rerun:",
        "cargo test -p xenora-loader --test failure_report_demo",
    ] {
        assert!(
            rendered.contains(needle),
            "{needle:?} missing from:\n{rendered}"
        );
    }
}

/// Demonstrates the report itself. The harness catches the panic, prints the
/// report and resumes the panic, which `#[should_panic]` accepts.
#[test]
#[should_panic(expected = "simulated lost handoff")]
fn a_failure_prints_a_deterministic_report() {
    FailureReport::new(PACKAGE, BINARY, "a_failure_prints_a_deterministic_report")
        .config("XENORA_CONCURRENT_PAIR", "1")
        .config("XENORA_CONCURRENT_SLICES", "4")
        .capture(|report| {
            report.log("wave 2: worker 1 released semaphore 2");
            report.log("wave 2: worker 3 still blocked after the release");
            report.thread(ThreadSnapshot::new("worker-3", "Blocked").waiting_on("semaphore 2"));
            report.thread(ThreadSnapshot::new("worker-1", "Finished"));
            panic!("simulated lost handoff");
        });
}
