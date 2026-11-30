// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for runtime loading of a multi-module batch with
//! in-store dependencies. Run `cargo test --locked --target
//! aarch64-apple-darwin -p xenora --test depchain_runtime_fixture` on Apple
//! Silicon.
//!
//! The committed fixture images encode the deep contract: the consumer loads
//! only the dependent module by name, expecting the loader to collect the
//! dependency from the closed-world store. The dependency's TLS callback and
//! `DllMain` must complete before the dependent's own attach — the dependent
//! records the dependency's evidence variable through a cross-module data
//! import during its `DllMain`, so the ordering proof is guest-observed, not
//! host-asserted. The cross-module function import proves the batch's IAT
//! binding is live. The exit codes are distinct per step — see
//! `fixtures/pe/depchain/consumer.c`. The runtime loading semantics are
//! documented in `docs/interfaces.md` for [issue #923].
//!
//! [issue #923]: https://github.com/ranveersoni98/Xenora/issues/923

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/depchain")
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
        .arg(fixtures.join("depchain-consumer.exe"));
    for (logical, file) in modules {
        command
            .arg("--module")
            .arg(format!("{logical}={}", fixtures.join(file).display()));
    }
    command
        .output()
        .expect("run the dependency-chain consumer through the Xenora CLI")
}

fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}

#[test]
fn dependent_module_load_binds_and_initializes_in_dependency_order() {
    let result = run(&[
        ("xenora_root.dll", "xenora_root.dll"),
        ("xenora_dep.dll", "xenora_dep.dll"),
    ]);
    // 125 = 105 + 7 + 13: the cross-module call returned the dependency's
    // live bound value, the dependent's TLS ran before its DllMain, and the
    // dependency's initialization had already completed — observed through
    // the cross-module data import — when the dependent attached.
    assert_eq!(result.status.code(), Some(125), "{}", stderr(&result));
}

#[test]
fn missing_in_store_dependency_fails_the_load() {
    let result = run(&[("xenora_root.dll", "xenora_root.dll")]);
    // 31 is the consumer's distinct step code for LoadLibrary returning null:
    // the dependent's in-store dependency closure cannot be satisfied.
    assert_eq!(result.status.code(), Some(31), "{}", stderr(&result));
}

#[test]
fn unprovisioned_load_fails_at_the_loadlibrary_step() {
    let result = run(&[]);
    assert_eq!(result.status.code(), Some(31), "{}", stderr(&result));
}
