// SPDX-License-Identifier: GPL-3.0-or-later

use std::process::Command;

#[test]
fn safe_preview_and_launch_agree_before_run_argument_validation() {
    let command = |action: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xenora"));
        cmd.args([
            "profiles",
            action,
            "--safe",
            "--set",
            "XENORA_LIBRARY_CACHE=1",
        ]);
        cmd
    };
    let preview = command("resolve").output().unwrap();
    assert!(preview.status.success());
    let text = String::from_utf8(preview.stdout).unwrap();
    assert!(text.contains("XENORA_LIBRARY_CACHE=0"));
    let summary = text
        .lines()
        .next()
        .unwrap()
        .strip_prefix("preview ")
        .unwrap();
    let launched = command("launch")
        .args(["--", "--resolution", "invalid"])
        .output()
        .unwrap();
    let errors = String::from_utf8(launched.stderr).unwrap();
    assert!(!launched.status.success());
    assert!(errors.contains(&format!("launching {summary}")), "{errors}");
    assert!(errors.contains("--resolution needs"), "{errors}");
}

#[test]
fn preview_manifest_matches_report_and_refuses_overwrite() {
    let path = std::env::temp_dir().join(format!("xenora-profile-{}.toml", std::process::id()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xenora"));
    cmd.args(["profiles", "resolve", "--safe", "--manifest"])
        .arg(&path);
    let first = cmd.output().unwrap();
    assert!(first.status.success(), "{:?}", first.stderr);
    let report = String::from_utf8(first.stdout).unwrap();
    let manifest = std::fs::read_to_string(&path).unwrap();
    for name in ["intent", "effective"] {
        let hash = report
            .split_once(&format!("{name}="))
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        assert!(manifest.contains(&format!("{name}_hash = \"{hash}\"")));
    }
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), manifest);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn missing_run_arguments_never_launch() {
    let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["profiles", "launch", "--"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("launch requires --"));
}
