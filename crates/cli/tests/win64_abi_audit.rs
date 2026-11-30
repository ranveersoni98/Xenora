// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn win64_abi_audit_passes_in_experimental_runner() {
    let directory = std::env::temp_dir().join(format!("win64-abi-audit-{}", std::process::id()));
    fs::create_dir(&directory).expect("create win64 abi audit directory");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/win64-abi-audit/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&directory)
        .output()
        .expect("build win64-abi-audit.exe");
    assert!(build.status.success(), "{build:?}");

    let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--pe"])
        .arg(directory.join("win64-abi-audit.exe"))
        .stdin(Stdio::null())
        .output()
        .expect("run win64-abi-audit.exe");
    fs::remove_dir_all(&directory).expect("remove win64 abi audit directory");

    assert_eq!(
        output.status.code(),
        Some(0),
        "win64-abi-audit failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
