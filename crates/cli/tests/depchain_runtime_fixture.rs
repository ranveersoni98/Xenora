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
//! binding is live. The unload side is guest-proven the same way: the root
//! unload cascades through the batch in reverse initialization order, and a
//! dependency the guest separately counted survives the cascade. The exit
//! codes are distinct per step — see
//! `fixtures/pe/depchain/consumer.c`. The runtime loading semantics are
//! documented in `docs/interfaces.md` for [issue #923].
//!
//! [issue #923]: https://github.com/ranveersoni98/Xenora/issues/923

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/depchain")
}

fn run(consumer: &str, modules: &[(&str, &str)]) -> Output {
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
        .arg(fixtures.join(consumer));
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
fn dependent_module_load_binds_initializes_and_cascades_in_order() {
    let result = run(
        "depchain-consumer.exe",
        &[
            ("xenora_root.dll", "xenora_root.dll"),
            ("xenora_dep.dll", "xenora_dep.dll"),
        ],
    );
    // 99: the 125 = 105 + 7 + 13 checksum matched (cross-module call live,
    // TLS before DllMain, dependency-first initialization — a mismatch exits
    // 35 instead), then the consumer armed both modules' detach probes
    // against one shared counter in its own memory and freed the root: the
    // root's detach completed before the dependency's — reverse
    // initialization order, each exactly once — while the cascade dropped
    // the dependency's batch reference. Arming went through
    // GetModuleHandle, which counts no reference.
    assert_eq!(result.status.code(), Some(99), "{}", stderr(&result));
}

#[test]
fn separately_counted_dependency_survives_the_cascade() {
    let result = run(
        "depchain-survive.exe",
        &[
            ("xenora_root.dll", "xenora_root.dll"),
            ("xenora_dep.dll", "xenora_dep.dll"),
        ],
    );
    // 98: the consumer counted the dependency itself above the batch
    // reference, so freeing the root cascaded only the batch reference — the
    // dependency stayed resident with its exports callable, then fully
    // released when the consumer's own count reached zero.
    assert_eq!(result.status.code(), Some(98), "{}", stderr(&result));
}

#[test]
fn missing_in_store_dependency_fails_the_load() {
    let result = run(
        "depchain-consumer.exe",
        &[("xenora_root.dll", "xenora_root.dll")],
    );
    // 31 is the consumer's distinct step code for LoadLibrary returning null:
    // the dependent's in-store dependency closure cannot be satisfied.
    assert_eq!(result.status.code(), Some(31), "{}", stderr(&result));
}

#[test]
fn unprovisioned_load_fails_at_the_loadlibrary_step() {
    let result = run("depchain-consumer.exe", &[]);
    assert_eq!(result.status.code(), Some(31), "{}", stderr(&result));
}
