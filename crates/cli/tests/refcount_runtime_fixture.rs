// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for runtime-module reference counting. Run `cargo
//! test --locked --target aarch64-apple-darwin -p xenora --test
//! refcount_runtime_fixture` on Apple Silicon.
//!
//! The consumer loads the same runtime module twice, drops one reference and
//! proves through pure handle arithmetic that the module stays loaded, then
//! drops the second and proves it fully unloads. The subject is the committed
//! loadlib fixture module — the proof needs no cooperation from it. The
//! counting semantics are documented in `docs/interfaces.md`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe")
}

fn run() -> Output {
    let fixtures = fixtures();
    Command::new(env!("CARGO_BIN_EXE_xenora"))
        .arg("run")
        .arg("--experimental")
        .arg("--max-steps")
        .arg("200000")
        .arg("--wall-seconds")
        .arg("10")
        .arg("--pe")
        .arg(fixtures.join("refcount/refcount-consumer.exe"))
        .arg("--module")
        .arg(format!(
            "xenora_loadlib.dll={}",
            fixtures.join("loadlib/xenora_loadlib.dll").display()
        ))
        .output()
        .expect("run the reference-counting consumer through the Xenora CLI")
}

#[test]
fn repeated_load_counts_exactly_and_zero_unloads() {
    let result = run();
    // 99: both loads returned the same handle, the module survived the first
    // free with one reference remaining, and fully unloaded when the count
    // reached zero — verified by GetModuleHandle in the guest. Distinct
    // failure codes 31-37 are documented in fixtures/pe/refcount/consumer.c.
    assert_eq!(
        result.status.code(),
        Some(99),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
