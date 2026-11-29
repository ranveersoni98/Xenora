// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn one_shot_package_reports_detach_failure_before_publishing_export() {
    let directory =
        std::env::temp_dir().join(format!("package-shutdown-report-{}", std::process::id()));
    fs::create_dir(&directory).expect("create package test directory");
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/package-tls-detach-failure/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&directory)
        .arg("--with-export")
        .output()
        .expect("build the original Win64 package");
    assert!(build.status.success(), "{build:?}");

    for (run, fail) in [false, true, false].into_iter().enumerate() {
        let destination = directory.join(format!("export-{run}.bin"));
        let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
            .args(["run", "--experimental", "--startup-report", "--pe"])
            .arg(directory.join("export.exe"))
            .arg("--package")
            .arg(directory.join(if fail {
                "1/provider.dll"
            } else {
                "0/provider.dll"
            }))
            .args(["--export-guest-file", r"C:\package-shutdown.bin"])
            .arg(&destination)
            .stdin(Stdio::null())
            .output()
            .expect("run the original Win64 package");
        let stderr = std::str::from_utf8(&output.stderr).expect("UTF-8 diagnostics");
        assert!(output.stdout.is_empty(), "{output:?}");
        let mut reports = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("xenora-startup "));
        let report = reports.next().expect("startup report");
        assert!(reports.next().is_none(), "{stderr}");
        assert!(
            report.contains(r#""last_completed_stage":"entry_returned","protocol":"complete""#),
            "{report}"
        );

        if fail {
            assert_eq!(output.status.code(), Some(125), "{stderr}");
            for detail in [
                r#""kind":"known_failure","phase":"execution""#,
                "package shutdown callback failed",
                "provider.dll",
                "TlsDetach { callback_index: 1 }",
                "guest exit status 0",
                r#""worker_code":125"#,
            ] {
                assert!(report.contains(detail), "missing {detail}: {report}");
            }
            let error = fs::metadata(&destination).expect_err("failed cleanup published an export");
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        } else {
            assert_eq!(output.status.code(), Some(0), "{stderr}");
            assert!(
                report.contains(r#""kind":"guest_exit","guest_status":0,"worker_code":0"#),
                "{report}"
            );
            assert_eq!(
                fs::read(&destination).expect("read the completed package export"),
                b"package-ready\n"
            );
        }
    }
    fs::remove_dir_all(&directory).expect("remove package test directory");
}
