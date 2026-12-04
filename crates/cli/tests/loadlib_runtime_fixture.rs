// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for runtime module loading with the original loadlib
//! fixtures. Run `cargo test --locked --target aarch64-apple-darwin -p xenora
//! --test loadlib_runtime_fixture` on Apple Silicon.
//!
//! The committed fixture images already encode the deep contract: the provider
//! verifies that its TLS callback ran before `DllMain`, the consumer resolves
//! exports through `GetProcAddress`, calls the indirect export, checks the
//! initialization and TLS evidence markers, and exits with an exact checksum.
//! The exit codes are distinct per step — see `fixtures/pe/loadlib/consumer.c`.
//! The Windows contracts describe [LoadLibraryA], [GetProcAddress] and
//! [DllMain]; the runtime loading semantics are documented in
//! `docs/interfaces.md` for [issue #923].
//!
//! [issue #923]: https://github.com/ranveersoni98/Xenora/issues/923
//! [LoadLibraryA]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibrarya
//! [GetProcAddress]: https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-getprocaddress
//! [DllMain]: https://learn.microsoft.com/en-us/windows/win32/dlls/dllmain

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/loadlib")
}

fn run(modules: &[(&str, &str)]) -> Output {
    let fixtures = fixtures();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command
        .arg("run")
        .arg("--experimental")
        .arg("--trace")
        .arg("--max-steps")
        .arg("200000")
        .arg("--wall-seconds")
        .arg("10")
        .arg("--pe")
        .arg(fixtures.join("loadlib-consumer.exe"));
    for (logical, file) in modules {
        command
            .arg("--module")
            .arg(format!("{logical}={}", fixtures.join(file).display()));
    }
    command
        .output()
        .expect("run the original loadlib consumer through the Xenora CLI")
}

fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}

#[test]
fn provisioned_provider_loads_initializes_and_answers_its_exports() {
    let result = run(&[("xenora_loadlib.dll", "xenora_loadlib.dll")]);
    // 70 is the consumer's checksum: every observed value matched, meaning
    // the runtime load succeeded, the provider's TLS callback ran before its
    // DllMain process attach, GetProcAddress resolved every export, the
    // indirect export call tripled its argument, and the evidence markers
    // were exact.
    assert_eq!(result.status.code(), Some(70), "{}", stderr(&result));
    let trace = stderr(&result);
    assert!(
        trace.contains("trace session-config supervisor modules=1 packages=0"),
        "{trace}"
    );
    assert!(
        trace.contains("trace session-config worker modules=1 packages=0 admitted=1"),
        "{trace}"
    );
}

#[test]
fn unprovisioned_load_fails_at_the_loadlibrary_step() {
    let result = run(&[]);
    // 21 is the consumer's distinct step code for LoadLibrary returning null.
    assert_eq!(result.status.code(), Some(21), "{}", stderr(&result));
    let trace = stderr(&result);
    assert!(
        trace.contains("trace session-config supervisor modules=0 packages=0"),
        "{trace}"
    );
    assert!(
        trace.contains("trace session-config worker modules=0 packages=0 admitted=0"),
        "{trace}"
    );
}

#[test]
fn missing_export_fails_at_the_getprocaddress_step() {
    let result = run(&[("xenora_loadlib.dll", "xenora_loadlib_missing.dll")]);
    // 22 is the consumer's distinct step code for a null XenoraTriple export.
    assert_eq!(result.status.code(), Some(22), "{}", stderr(&result));
}

#[test]
fn refused_attach_fails_the_load() {
    let result = run(&[("xenora_loadlib.dll", "xenora_loadlib_fail.dll")]);
    // The provider's DllMain answers FALSE to process attach; the load fails
    // and the consumer observes null at the LoadLibrary step.
    assert_eq!(result.status.code(), Some(21), "{}", stderr(&result));
}
