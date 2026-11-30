// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for loader reentrancy — nested `LoadLibrary` and
//! `FreeLibrary` from inside `DllMain`. Run `cargo test --locked --target
//! aarch64-apple-darwin -p xenora --test nested_reentrancy_fixture` on Apple
//! Silicon.
//!
//! Windows runs `DllMain` under the loader lock, so modules may legally load
//! and unload other modules from inside attach/detach callbacks, with
//! well-defined nested ordering. Two fixture families lock the behavior
//! guest-side:
//!
//! - `nestedunload`: the outer module's attach loads the inner module; its
//!   detach frees it. Both detach paths record positions in a shared armed
//!   counter in consumer memory — the inner detach must complete nested
//!   inside the outer detach frame before the outer resumes (exit 99).
//! - `failattach`: the outer module's attach loads a module whose `DllMain`
//!   refuses; the load must return null honestly and the refusing module
//!   must never become registered (exit 99).
//!
//! The reentrancy investigation is documented on
//! <https://github.com/ranveersoni98/Xenora/issues/2014>; the runtime loading
//! semantics are documented in `docs/interfaces.md`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe")
}

fn run(family: &str, consumer: &str, modules: &[(&str, &str)]) -> Output {
    let fixtures = fixtures().join(family);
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
        .expect("run the nested-reentrancy consumer through the Xenora CLI")
}

fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}

#[test]
fn nested_free_library_inside_detach_completes_in_order() {
    let result = run(
        "nestedunload",
        "nestedunload-consumer.exe",
        &[
            ("xenora_nested_outer.dll", "xenora_nested_outer.dll"),
            ("xenora_nested_inner.dll", "xenora_nested_inner.dll"),
        ],
    );
    // 99: the inner detach completed nested inside the outer detach frame —
    // inner position 1, outer position 2 in the shared armed counter.
    // Failure codes: 40 a detach never ran, 41 inverted order.
    assert_eq!(result.status.code(), Some(99), "{}", stderr(&result));
}

#[test]
fn nested_attach_refusal_is_honest_and_unregistered() {
    let result = run(
        "failattach",
        "failattach-consumer.exe",
        &[
            ("xenora_nested_outer.dll", "xenora_nested_outer.dll"),
            ("xenora_nested_fail.dll", "xenora_nested_fail.dll"),
        ],
    );
    // 99: the nested load returned null and GetModuleHandle proved the
    // refusing module was never registered. Failure codes: 41 the load
    // unexpectedly succeeded, 42 the module stayed registered.
    assert_eq!(result.status.code(), Some(99), "{}", stderr(&result));
}
