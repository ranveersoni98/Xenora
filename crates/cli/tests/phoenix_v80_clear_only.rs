// SPDX-License-Identifier: GPL-3.0-or-later
//! Original D3D12/DXGI guest: an explicit clear must not require a draw.
use std::path::PathBuf;
use std::process::Command;

#[test]
fn clear_only_back_buffer_can_be_presented_without_a_draw() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/phoenix-v80-clear-only.exe");
    let output = Command::new(env!("CARGO_BIN_EXE_xenora"))
        .args(["run", "--experimental", "--pe"])
        .arg(fixture)
        .args([
            "--graphics-backend",
            "reference",
            "--startup-report",
            "--trace",
            "--wall-seconds",
            "30",
        ])
        .env("XENORA_CLXXII_HEAP_HANDLE_ABI", "register")
        .output()
        .expect("run authored clear-only guest");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("trace graphics backend=reference frames=1 last_draws=0 width=4 height=4"),
        "{stderr}"
    );
}
