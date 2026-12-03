// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE images exercise the image backend without a proprietary DLL.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

const RUNNER: &str = env!("CARGO_BIN_EXE_xenora");

fn fixtures() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("gdk-runtime-images-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat_fixtures/gdk_runtime_image/build.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&output)
            .output()
            .unwrap();
        assert!(build.status.success(), "{build:?}");
        output
    })
}

fn run(executable: &str, module_flag: &str, dll: &str) -> Output {
    let root = fixtures();
    let mut command = Command::new(RUNNER);
    command.env("XENORA_MODULE_TRACE", "1");
    command
        .args(["run", "--experimental", "--pe"])
        .arg(root.join(executable))
        .args(["--gdk-runtime", "image", "--max-steps", "100000"])
        .arg(module_flag);
    if module_flag == "--runtime-image" {
        command.arg(format!("xgameruntime.dll={}", root.join(dll).display()));
    } else {
        command.arg(root.join(dll));
    }
    command.output().unwrap()
}

#[test]
fn synthetic_runtime_reports_private_provider_boundary() {
    let result = Command::new(RUNNER)
        .env("XENORA_MODULE_TRACE", "1")
        .args(["run", "--experimental", "--pe"])
        .arg(fixtures().join("gdk-synthetic.exe"))
        .args(["--gdk-runtime", "synthetic", "--max-steps", "100000"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(
        log.contains("provider=synthetic result=private-abi-unavailable"),
        "{log}"
    );
}

#[test]
fn provisioned_runtime_image_resolves_public_dynamic_exports() {
    let result = run("gdk-dynamic.exe", "--runtime-image", "xgameruntime.dll");
    assert!(result.status.success(), "{result:?}");
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("[module-load] requested=\"xgameruntime.dll\""));
    assert!(log.contains("[proc-lookup] result=resolved"));
    for name in [
        "QueryApiImpl",
        "InitializeApiImpl",
        "InitializeApiImplEx",
        "InitializeApiImplEx2",
        "XErrorReport",
        "UninitializeApiImpl",
    ] {
        assert!(
            log.contains(&format!("export=Name(\"{name}\") last-error=127")),
            "missing diagnosis for {name}: {log}"
        );
    }
    assert!(log.contains("provider=provisioned-image result=image-export-absent"));
}

#[test]
fn packaged_runtime_image_binds_public_static_imports() {
    let result = run("gdk-static.exe", "--package", "xgameruntime.dll");
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn runtime_image_identity_and_missing_export_are_explicit_failures() {
    let wrong = run("gdk-dynamic.exe", "--runtime-image", "wrong.dll");
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("identity mismatch"));

    let missing = run(
        "gdk-dynamic.exe",
        "--runtime-image",
        "missing/xgameruntime.dll",
    );
    assert_eq!(missing.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("[proc-lookup] result=missing-export")
    );
}
