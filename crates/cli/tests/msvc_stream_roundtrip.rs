// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn msvc_stream_roundtrip_ucrt_exports_pass() {
    let directory =
        std::env::temp_dir().join(format!("msvc-stream-roundtrip-{}", std::process::id()));
    fs::create_dir(&directory).expect("create msvc stream roundtrip directory");
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-stream-roundtrip/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&directory)
        .output()
        .expect("build msvc-stream-roundtrip.exe");
    assert!(build.status.success(), "{build:?}");

    let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--pe"])
        .arg(directory.join("msvc-stream-roundtrip.exe"))
        .stdin(Stdio::null())
        .output()
        .expect("run msvc-stream-roundtrip.exe");
    fs::remove_dir_all(&directory).expect("remove msvc stream roundtrip directory");

    assert_eq!(
        output.status.code(),
        Some(0),
        "msvc-stream-roundtrip failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
