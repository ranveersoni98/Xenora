// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for the session-local synthetic runtime provider.
//! The guest images are original fixtures built from Xenora's own sources.
//! They exercise static and dynamic runtime discovery, interface acquisition,
//! reference counting, module identity and teardown through the real CLI.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

const RUNNER: &str = env!("CARGO_BIN_EXE_xenora");

fn fixtures() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("runtime-diagnostics-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/build-xbox-launch.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .output()
            .unwrap();
        assert!(build.status.success(), "{build:?}");
        output
    })
}

fn run(executable: &str, extra: &[&str]) -> Output {
    let mut command = Command::new(RUNNER);
    command.env("XENORA_MODULE_TRACE", "1");
    command
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join(executable))
        .args([
            "--gdk-runtime",
            "synthetic",
            "--runtime-fixture",
            "diagnostics",
        ])
        .args(["--max-steps", "200000", "--wall-seconds", "20"])
        .args(extra);
    command.output().unwrap()
}

#[test]
fn static_fixture_initializes_acquires_and_unloads() {
    let result = run("authored-runtime-diagnostics.exe", &[]);
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        log.contains("[runtime-contract] api=InitializeApiImplEx2 generation=2 result=initialized"),
        "{log}"
    );
    assert!(
        log.contains("[runtime-contract] api=UninitializeApiImpl active-objects=0 result=0x0"),
        "{log}"
    );
}

#[test]
fn dynamic_fixture_resolves_named_and_ordinal_exports() {
    let result = run("authored-runtime-dynamic.exe", &[]);
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        log.contains("[module-load] result=resident handle="),
        "{log}"
    );
    assert!(
        log.contains("export=Name(\"InitializeApiImplEx2\")"),
        "{log}"
    );
    assert!(log.contains("export=Ordinal(4)"), "{log}");
    assert!(log.contains("export=Name(\"NotARuntimeExport\")"), "{log}");
    assert!(
        log.contains("result=missing-export last-error=127"),
        "{log}"
    );
}

#[test]
fn public_lifecycle_fixture_loads_and_queries_runtime_info() {
    let result = Command::new(RUNNER)
        .env("XENORA_MODULE_TRACE", "1")
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join("authored-runtime-public.exe"))
        .args([
            "--gdk-runtime",
            "synthetic",
            "--max-steps",
            "200000",
            "--wall-seconds",
            "20",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        log.contains("export=Name(\"XGameRuntimeInitialize\")"),
        "{log}"
    );
    assert!(
        log.contains("export=Name(\"XGameRuntimeUninitialize\")"),
        "{log}"
    );
    assert!(
        log.contains("export=Name(\"XSystemGetRuntimeInfo\")"),
        "{log}"
    );
}

#[test]
fn fixture_is_required_for_interface_success() {
    let result = Command::new(RUNNER)
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join("authored-runtime-diagnostics.exe"))
        .args(["--gdk-runtime", "synthetic", "--max-steps", "200000"])
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
}

#[test]
fn refusing_surface_and_provider_are_exclusive() {
    let result = Command::new(RUNNER)
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join("authored-runtime-diagnostics.exe"))
        .args([
            "--gdk-runtime",
            "synthetic",
            "--runtime-fixture",
            "diagnostics",
            "--refuse-private-runtime-exports",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("exclusive"), "{log}");
}
