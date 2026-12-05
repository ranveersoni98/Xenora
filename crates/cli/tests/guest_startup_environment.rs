// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const RUNNER: &str = env!("CARGO_BIN_EXE_xenora");
const SESSION: &str = env!("CARGO_BIN_EXE_xenora-pe-session");
const ENVIRONMENT: &[&str] = &[
    "--env",
    "XTRE_UNICODE=earlier=value",
    "--env",
    "XtRe_UnIcOdE=Δ🚀",
    "--env",
    "XTRE_EMPTY=",
    "--env",
    "XENORA_STORAGE_SCOPE=env-scope",
];

fn fixture(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe")
        .join(path)
}

fn ordinary() -> Command {
    let mut command = Command::new(RUNNER);
    command.args(["run", "--experimental", "--startup-report", "--pe"]);
    command.arg(fixture(
        "xtre-startup-environment/xtre-startup-environment.exe",
    ));
    command
}

fn persistent() -> Command {
    let mut command = Command::new(SESSION);
    command.args(["--experimental", "--deterministic-clock", "--pe"]);
    command.arg(fixture(
        "xtre-startup-environment/xtre-startup-environment-persistent.exe",
    ));
    command.stdin(Stdio::null());
    command
}

fn assert_guest_exit(output: Output, status: i32) {
    let diagnostics = String::from_utf8(output.stderr).expect("UTF-8 startup diagnostics");
    assert_eq!(output.status.code(), Some(status), "{diagnostics}");
    assert!(output.stdout.is_empty());
    let report = diagnostics
        .lines()
        .find(|line| line.starts_with("xenora-startup "))
        .expect("startup report from the supervised worker");
    assert!(report.contains(r#""protocol":"complete""#), "{report}");
    assert!(
        report.contains(&format!(r#""kind":"guest_exit","guest_status":{status}"#)),
        "{report}"
    );
}

#[test]
fn ordinary_and_packaged_cli_workers_receive_the_explicit_environment() {
    assert_guest_exit(ordinary().args(ENVIRONMENT).output().unwrap(), 0);
    assert_guest_exit(
        ordinary()
            .args(ENVIRONMENT)
            .arg("--package")
            .arg(fixture("multidll/xenora_math.dll"))
            .output()
            .unwrap(),
        0,
    );
}

#[test]
fn persistent_cli_worker_receives_the_explicit_environment_before_ready() {
    let output = persistent().args(ENVIRONMENT).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"ready\ndone frames=0\n");
    assert!(
        output.stderr.is_empty(),
        "Unexpected worker stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn without_env_the_ordinary_guest_does_not_inherit_the_host_values() {
    let output = ordinary()
        .env("XTRE_UNICODE", "Δ🚀")
        .env("XTRE_EMPTY", "")
        .env("XENORA_STORAGE_SCOPE", "env-scope")
        .output()
        .unwrap();
    // The first CHECK in the original fixture returns its source line when
    // the Unicode variable is absent. Later checks have different statuses.
    assert_guest_exit(output, 48);
}

#[test]
fn both_supervisors_reject_invalid_environment_options_without_disclosing_values() {
    const PRIVATE: &str = "private-value-canary=untouched";
    let invalid = format!("={PRIVATE}");
    for (executable, subcommand) in [(RUNNER, Some("run")), (SESSION, None)] {
        let mut command = Command::new(executable);
        command.args(subcommand);
        let output = command
            .args(["--experimental", "--pe", "missing-guest.exe"])
            .args(["--env", "EARLIER=earlier-value-canary", "--env", &invalid])
            .output()
            .unwrap();
        let diagnostics = String::from_utf8(output.stderr).expect("UTF-8 usage diagnostics");
        assert_eq!(output.status.code(), Some(2), "{diagnostics}");
        assert!(output.stdout.is_empty());
        assert!(diagnostics.contains("--env"), "{diagnostics}");
        assert!(!diagnostics.contains(PRIVATE), "{diagnostics}");
        assert!(
            !diagnostics.contains("earlier-value-canary"),
            "{diagnostics}"
        );
        assert!(!diagnostics.contains("xenora-startup "), "{diagnostics}");
    }
}
