// SPDX-License-Identifier: GPL-3.0-or-later

//! The structured `inspect --format compat-json` path is one copyable JSON
//! object, follows the same schema as the FFI and app, and never prints the
//! supplied path.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn compat_inspect(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xenora"))
        .arg("inspect")
        .arg(path)
        .args(["--format", "compat-json"])
        .output()
        .expect("launch Xenora")
}

fn case_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("compat-report-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("create test input directory");
    dir
}

#[test]
fn compat_json_keeps_ordinary_and_delayed_counts_apart() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    let result = compat_inspect(&fixture);
    assert_eq!(result.status.code(), Some(0), "{:?}", result.stderr);
    assert!(result.stderr.is_empty());
    let json = String::from_utf8(result.stdout).expect("UTF-8 report");
    assert!(json.starts_with("{\"schema_version\":1,"), "{json}");
    assert!(json.trim_end().ends_with('}'), "{json}");
    assert_eq!(json.lines().count(), 1, "{json}");
    assert!(json.contains("\"status\":\"accepted\""), "{json}");
    assert!(
        json.contains("\"loader_validation\":\"accepted\""),
        "{json}"
    );
    assert!(
        json.contains("\"ordinary\":{\"total\":2,\"by_name\":1,\"by_ordinal\":1"),
        "{json}"
    );
    assert!(
        json.contains("\"delayed\":{\"total\":3,\"by_name\":2,\"by_ordinal\":1"),
        "{json}"
    );
    assert!(
        json.contains("\"ordinary_table_truncated\":false"),
        "{json}"
    );
    assert!(json.contains("\"delay_table_truncated\":false"), "{json}");
    assert!(json.contains("\"callback_count\":0"), "{json}");
    assert!(!json.contains(fixture.to_str().unwrap()), "{json}");
}

#[test]
fn compat_json_reports_rejection_without_a_path() {
    let dir = case_dir("rejected");
    let bad = dir.join("bad.exe");
    fs::write(&bad, b"not a pe file").expect("write invalid input");
    let result = compat_inspect(&bad);
    fs::remove_dir_all(&dir).expect("remove test input");
    assert_eq!(result.status.code(), Some(0), "{:?}", result.stderr);
    let json = String::from_utf8(result.stdout).expect("UTF-8 report");
    assert!(json.contains("\"status\":\"rejected\""), "{json}");
    assert!(
        json.contains("\"code\":\"static_probe_rejected\""),
        "{json}"
    );
    assert!(!json.contains(bad.to_str().unwrap()), "{json}");
}

#[test]
fn compat_json_rejects_unknown_formats() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/delay-imports.exe");
    let result = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .arg("inspect")
        .arg(&fixture)
        .args(["--format", "yaml"])
        .output()
        .expect("launch Xenora");
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("unknown inspect format: yaml"));
}
