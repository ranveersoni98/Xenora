// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for the designed refusal of circular runtime import
//! graphs. Run `cargo test --locked --target aarch64-apple-darwin -p xenora
//! --test cycle_runtime_fixture` on Apple Silicon.
//!
//! The committed fixture images form a true import cycle: module A imports a
//! function module B exports, and module B imports one of A's, linked through
//! def-generated import libraries. Windows loads such graphs (initialization
//! order inside the cycle is first-encountered and not contractual); Xenora
//! refuses them by explicit design today — `RuntimeLoadError::
//! CircularDependency` — rather than inventing an order. This test locks the
//! honesty of the refusal: the consumer's `LoadLibrary` must return null
//! (its distinct exit 31), never a corrupted or half-initialized module.
//! Supporting cycles is tracked as a feature question; this fixture is its
//! acceptance baseline. The runtime loading semantics are documented in
//! `docs/interfaces.md`.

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
fn circular_import_graph_is_refused_honestly() {
    let result = run(&[
        ("xenora_cycle_a.dll", "xenora_cycle_a.dll"),
        ("xenora_cycle_b.dll", "xenora_cycle_b.dll"),
    ]);
    // 31 is the consumer's distinct step code for LoadLibrary returning
    // null: the circular batch is refused by design, honestly — no partial
    // registration, no corrupted module, no hang.
    assert_eq!(result.status.code(), Some(31), "{}", stderr(&result));
}
