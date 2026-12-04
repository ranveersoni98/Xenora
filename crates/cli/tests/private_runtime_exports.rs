// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end evidence for the measured private `xgameruntime.dll` exports.
//! The guest image is an original fixture built from Xenora's own sources. It
//! discovers the six private names dynamically, initializes, acquires
//! `XThreadingImpl`, drives a task queue through interface slots, checks the
//! refusal paths and unloads through the real CLI.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

const RUNNER: &str = env!("CARGO_BIN_EXE_xenora");

fn fixtures() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("runtime-private-{}", std::process::id()));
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

fn run(extra: &[&str]) -> Output {
    let mut command = Command::new(RUNNER);
    command.env("XENORA_MODULE_TRACE", "1");
    command
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join("authored-runtime-private.exe"))
        .args(["--gdk-runtime", "synthetic"])
        .args(["--max-steps", "200000", "--wall-seconds", "20"])
        .args(extra);
    command.output().unwrap()
}

#[test]
fn private_fixture_initializes_queries_and_dispatches_a_callback() {
    let result = run(&["--private-runtime-exports"]);
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        log.contains(
            "[runtime-private] api=InitializeApiImplEx2 generation=2 gdk=10002 services=7901"
        ),
        "{log}"
    );
    assert!(
        log.contains("api=QueryApiImpl class=XThreadingImpl result=served"),
        "{log}"
    );
    assert!(
        log.lines().any(|line| {
            line.contains("api=QueryApiImpl class=[11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff, 00]")
                && line.contains("result=not-supported")
        }),
        "{log}"
    );
    assert!(
        log.contains("api=QueryApiImpl class=XThreadingImpl result=no-interface"),
        "{log}"
    );
    assert!(
        log.contains("api=UninitializeApiImpl active-objects=0"),
        "{log}"
    );
}

#[test]
fn private_names_are_missing_without_the_flag() {
    let result = run(&[]);
    assert!(!result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("last-error=127"), "{log}");
}

#[test]
fn private_surface_is_exclusive_with_the_refusing_surface() {
    let result = run(&[
        "--private-runtime-exports",
        "--refuse-private-runtime-exports",
    ]);
    assert!(!result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("exclusive"), "{log}");
}

#[test]
fn private_surface_is_exclusive_with_the_authored_fixture() {
    let result = run(&[
        "--private-runtime-exports",
        "--runtime-fixture",
        "diagnostics",
    ]);
    assert!(!result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("exclusive"), "{log}");
}
