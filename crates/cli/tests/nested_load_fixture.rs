// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for loader reentrancy: a runtime-loaded module whose
//! `DllMain` itself calls `LoadLibrary`. Run `cargo test --locked --target
//! aarch64-apple-darwin -p xenora --test nested_load_fixture` on Apple
//! Silicon.
//!
//! The committed fixture images encode the Windows nested-loader contract:
//! the consumer loads only the outer module, whose process attach loads the
//! inner module and reads its initialization evidence through a cross-module
//! export — so the guest itself proves the inner initialization completed
//! before the outer `DllMain` continued. The exit codes are distinct per
//! outcome — see `fixtures/pe/nestedload/consumer.c`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/nestedload")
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
        .arg(fixtures.join("nestedload-consumer.exe"));
    for (logical, file) in modules {
        command
            .arg("--module")
            .arg(format!("{logical}={}", fixtures.join(file).display()));
    }
    command
        .output()
        .expect("run the nested-load consumer through the Xenora CLI")
}

fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}

#[test]
fn nested_load_completes_before_the_outer_dllmain_resumes() {
    let result = run(&[
        ("xenora_nested_outer.dll", "xenora_nested_outer.dll"),
        ("xenora_nested_inner.dll", "xenora_nested_inner.dll"),
    ]);
    // 66: the nested load returned a valid handle, GetProcAddress resolved
    // the inner evidence export, and the inner initialization had completed
    // — observed by the guest itself — when the outer DllMain continued.
    assert_eq!(result.status.code(), Some(66), "{}", stderr(&result));
}

#[test]
fn unprovisioned_inner_fails_the_nested_load_honestly() {
    let result = run(&[("xenora_nested_outer.dll", "xenora_nested_outer.dll")]);
    // 51: the nested LoadLibrary returned null and the outer DllMain
    // continued with the failure, matching Windows.
    assert_eq!(result.status.code(), Some(51), "{}", stderr(&result));
}

#[test]
fn unprovisioned_outer_fails_at_the_first_load() {
    let result = run(&[]);
    assert_eq!(result.status.code(), Some(50), "{}", stderr(&result));
}
