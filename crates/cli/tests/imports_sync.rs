// SPDX-License-Identifier: GPL-3.0-or-later

//! `xenora imports sync` over a probe report that lists delay-loaded imports.

use std::process::Command;

#[test]
fn backlog_leaves_out_delay_loaded_imports() {
    // `fixtures/pe/delay-imports.py` writes two ordinary imports from
    // `fixture-ordinary.dll` and three delay-loaded ones from two other DLLs.
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/pe/delay-imports.exe"
    );
    let report = std::env::temp_dir().join(format!("xenora-sync-delayed-{}", std::process::id()));
    let xenora = |arguments: &[&str]| {
        let status = Command::new(env!("CARGO_BIN_EXE_xenora"))
            .args(arguments)
            .arg("--report")
            .arg(&report)
            .status()
            .unwrap();
        assert!(status.success(), "{arguments:?}");
    };
    xenora(&["probe", "--pe", fixture]);
    xenora(&["imports", "sync"]);
    let listed = std::fs::read_to_string(report.join("imports.csv")).unwrap();
    let backlog = std::fs::read_to_string(report.join("import_backlog.md")).unwrap();
    std::fs::remove_dir_all(report).unwrap();

    assert_eq!(listed.matches(",delayed,").count(), 3);
    assert!(backlog.contains("| **Total** | 2 |"), "{backlog}");
    assert!(backlog.contains("fixture-ordinary.dll"), "{backlog}");
    assert!(!backlog.contains("fixture-delay"), "{backlog}");
}

#[test]
fn generate_check_mode_detects_stale_outputs_without_writing() {
    // IRONHEART V1: `imports generate --check` (CSV inputs) regenerates in
    // memory, exits non-zero while outputs are missing/stale, and never
    // modifies the output directory.
    let dir = std::env::temp_dir().join(format!("xenora-imports-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let csv = dir.join("imports.csv");
    std::fs::write(
        &csv,
        "module,symbol_or_ordinal,iat_rva\n\"api-ms-win-crt-string-l1-1-0.dll\",\"tolower\",0x1000\n",
    )
    .unwrap();
    let out = dir.join("out");
    let run = |extra: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xenora"));
        command.args([
            "imports",
            "generate",
            "--csv",
            csv.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]);
        command.args(extra).output().unwrap()
    };

    let missing = run(&["--check"]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    assert!(!out.exists(), "check mode must not create outputs");

    let generated = run(&[]);
    assert_eq!(generated.status.code(), Some(0), "{generated:?}");
    let fresh = run(&["--check"]);
    assert_eq!(fresh.status.code(), Some(0), "{fresh:?}");

    std::fs::write(out.join("generated_manifest.csv"), "stale\n").unwrap();
    let stale = run(&["--check"]);
    assert_eq!(stale.status.code(), Some(1), "{stale:?}");
    assert_eq!(
        std::fs::read_to_string(out.join("generated_manifest.csv")).unwrap(),
        "stale\n",
        "check mode must not overwrite outputs"
    );

    // --pe inputs have no CSV baseline; check mode rejects them as usage.
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/pe/delay-imports.exe"
    );
    let pe_check = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["imports", "generate", "--pe", fixture, "--check"])
        .output()
        .unwrap();
    assert_eq!(pe_check.status.code(), Some(2), "{pe_check:?}");

    std::fs::remove_dir_all(dir).unwrap();
}
