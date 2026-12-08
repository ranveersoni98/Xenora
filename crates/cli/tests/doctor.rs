// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn doctor() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
    command.arg("doctor");
    command
}

fn report(output: Output, expected_code: i32) -> String {
    assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).expect("UTF-8 diagnostics")
}

#[test]
fn doctor_skips_unconfigured_inputs() {
    let summary = report(doctor().output().expect("launch Xenora"), 0);
    assert!(summary.contains(&format!("Build architecture: {}", std::env::consts::ARCH)));
    assert!(summary.contains("macOS release:"));
    assert!(summary.contains("Native Metal backend:"));
    for label in ["PE headers", "Content directory", "Save directory"] {
        assert!(summary.contains(&format!("{label}: skipped (unconfigured)")));
    }
}

#[test]
fn doctor_checks_inputs_without_disclosing_paths_or_creating_files() {
    let authored =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    let temp =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("doctor-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let fixture = temp.join("private-fixture.exe");
    fs::copy(authored, &fixture).unwrap();
    let directory = temp.join("private-location");
    fs::create_dir(&directory).unwrap();

    let summary = report(
        doctor()
            .arg("--pe")
            .arg(&fixture)
            .arg("--content")
            .arg(&directory)
            .arg("--save-dir")
            .arg(&directory)
            .output()
            .expect("launch Xenora"),
        0,
    );
    assert!(summary.contains("PE headers: valid AMD64 PE32+"));
    assert!(summary.contains("Content directory: readable"));
    assert!(summary.contains("Save directory: readable (write access unchecked)"));
    assert!(!summary.contains("private-"));
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);

    let invalid = temp.join("private-bad.exe");
    fs::write(&invalid, b"private-binary-content").unwrap();
    let missing = temp.join("private-missing");
    let summary = report(
        doctor()
            .arg("--pe")
            .arg(&invalid)
            .arg("--content")
            .arg(&fixture)
            .arg("--save-dir")
            .arg(&missing)
            .output()
            .expect("launch Xenora"),
        1,
    );
    assert!(summary.contains("PE headers: expected a readable AMD64 PE32+ file"));
    assert!(summary.contains("Content directory: expected a readable directory"));
    assert!(summary.contains("Save directory: expected a readable directory"));
    assert!(!summary.contains("private-"));
    assert!(!missing.exists());
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn doctor_rejects_bad_syntax_without_echoing_arguments() {
    for args in [
        &["--private-argument"][..],
        &["--save-dir"],
        &["--pe", "--content", "private-value"],
        &["--pe", "private-first", "--pe", "private-second"],
    ] {
        let output = doctor().args(args).output().expect("launch Xenora");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).expect("UTF-8 diagnostics");
        assert!(stderr.starts_with("usage: xenora doctor"));
        assert!(!stderr.contains("private-"));
    }
}
