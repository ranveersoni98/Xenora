// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for circular runtime import graphs. Run `cargo test
//! --locked --target aarch64-apple-darwin -p xenora --test
//! cycle_runtime_fixture` on Apple Silicon.
//!
//! The committed fixture images form a true import cycle: module A imports a
//! function module B exports, and module B imports one of A's, linked through
//! def-generated import libraries. Xenora initializes circular components in
//! deterministic package-index member order, with import binding complete
//! batch-wide before any initializer runs. The consumer proves guest-side
//! that both modules initialize, that cross-cycle IAT calls during `DllMain`
//! bind correct live values in both directions, and that freeing the root
//! cascades through the circular batch — both members fully release. The
//! runtime loading semantics are documented in `docs/interfaces.md`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/cycle")
}

fn run(modules: &[(&str, &str)]) -> Output {
    let fixtures = fixtures();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .arg("run")
        .arg("--experimental")
        .arg("--max-steps")
        .arg("200000")
        .arg("--wall-seconds")
        .arg("10")
        .arg("--pe")
        .arg(fixtures.join("cycle-consumer.exe"));
    for (logical, file) in modules {
        command
            .arg("--module")
            .arg(format!("{logical}={}", fixtures.join(file).display()));
    }
    command
        .output()
        .expect("run the circular-import consumer through the Xenora CLI")
}

fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}

#[test]
fn circular_import_graph_initializes_through_static_package_startup() {
    // The static consumer imports both circular members directly, so the
    // package startup path — not the runtime service — must initialize the
    // strongly connected component before the process entry runs.
    let fixtures = fixtures();
    let result = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .arg("run")
        .arg("--experimental")
        .arg("--max-steps")
        .arg("200000")
        .arg("--wall-seconds")
        .arg("10")
        .arg("--pe")
        .arg(fixtures.join("cycle-static-consumer.exe"))
        .arg("--package")
        .arg(fixtures.join("xenora_cycle_a.dll"))
        .arg("--package")
        .arg(fixtures.join("xenora_cycle_b.dll"))
        .output()
        .expect("run the static circular consumer through the Xenora CLI");
    // 99: both circular members initialized before process entry and their
    // cross-cycle DllMain calls bound correct live values in both
    // directions. Distinct failure codes 50-53 are documented in
    // fixtures/pe/cycle/static_consumer.c.
    assert_eq!(result.status.code(), Some(99), "{}", stderr(&result));
}

#[test]
fn circular_import_graph_loads_initializes_and_unloads() {
    let result = run(&[
        ("xenora_cycle_a.dll", "xenora_cycle_a.dll"),
        ("xenora_cycle_b.dll", "xenora_cycle_b.dll"),
    ]);
    // 99: both modules initialized, cross-cycle IAT calls during DllMain
    // bound correct live values in both directions (A saw 13 from B, B saw
    // 7 from A), and freeing the root cascaded through the circular batch —
    // both members fully released. Independent non-root reference changes
    // are refused; root reacquisition retains the entire batch, and a former
    // member can become the root of a new batch. Distinct failure codes are
    // documented in fixtures/pe/cycle/consumer.c.
    assert_eq!(result.status.code(), Some(99), "{}", stderr(&result));
}
