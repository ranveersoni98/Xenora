// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end CLI and native Metal acceptance tests for the independently
//! authored D3D12 + DXGI presentation PE32+ fixture.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;

use xenora::hosted_graphics::{install_metal, native_draw_completed, native_frame_presented};
use xenora_loader::graphics::GraphicsBackendId;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/phoenix-d3d12-dxgi-present.exe");

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/phoenix-d3d12-dxgi-present.exe")
}

fn run_cli(backend: &str, validation: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xenora"));
    cmd.args(["run", "--experimental", "--pe"])
        .arg(fixture_path())
        .args([
            "--graphics-backend",
            backend,
            "--startup-report",
            "--trace",
            "--max-steps",
            "500000",
            "--wall-seconds",
            "15",
        ]);
    if validation {
        cmd.env("MTL_DEBUG_LAYER", "1")
            .env("MTL_SHADER_VALIDATION", "1");
    }
    cmd.output()
        .expect("run phoenix-d3d12-dxgi-present.exe through xenora CLI")
}

#[test]
fn reference_phoenix_d3d12_dxgi_present_executes_three_frames() {
    let output = run_cli("reference", false);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("trace graphics backend=reference frames=3 last_draws=1 width=8 height=8"),
        "{stderr}"
    );
    assert!(stderr.contains(r#""protocol":"complete""#), "{stderr}");
    assert!(stderr.contains(r#""guest_status":0"#), "{stderr}");
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn metal_phoenix_d3d12_dxgi_present_verifies_cli_session_and_validation_layers() {
    let output = run_cli("metal", true);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("trace graphics backend=metal frames=3 last_draws=1 width=8 height=8"),
        "{stderr}"
    );
    assert!(stderr.contains(r#""graphics_backend":"metal""#), "{stderr}");
    assert!(
        stderr.contains(
            r#""category":"graphics_submission","state":"observed_completed","detail":"native_guest_draw_completed""#
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            r#""category":"frame_presentation","state":"observed_completed","detail":"native_guest_frame_presented""#
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(r#""unsupported_capabilities":[]"#),
        "{stderr}"
    );
    assert!(
        stderr.contains(r#""last_completed_stage":"native_guest_frame_presented""#),
        "{stderr}"
    );
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn metal_phoenix_d3d12_dxgi_present_verifies_per_frame_metal_pixels_and_ordering() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    install_metal(&state).expect("install native Metal backend and presenter");
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let outcome = run_synthetic_startup(
        GUEST,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        100_000,
    )
    .expect("execute PE fixture with native Metal");

    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert!(native_draw_completed(&state));
    assert!(native_frame_presented(&state));

    let gfx = state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 3);

    assert_eq!(frames[0].present_sequence, 1);
    assert_eq!(frames[0].buffer_index, 0);
    assert_eq!((frames[0].width, frames[0].height), (4, 4));
    assert_eq!(frames[0].backend, GraphicsBackendId::MetalNative);
    assert_eq!(frames[0].pixels, [240, 20, 40, 255].repeat(16));

    assert_eq!(frames[1].present_sequence, 2);
    assert_eq!(frames[1].buffer_index, 1);
    assert_eq!((frames[1].width, frames[1].height), (4, 4));
    assert_eq!(frames[1].backend, GraphicsBackendId::MetalNative);
    assert_eq!(frames[1].pixels, [20, 230, 60, 255].repeat(16));

    assert_eq!(frames[2].present_sequence, 3);
    assert_eq!(frames[2].buffer_index, 0);
    assert_eq!((frames[2].width, frames[2].height), (8, 8));
    assert_eq!(frames[2].backend, GraphicsBackendId::MetalNative);
    assert_eq!(frames[2].pixels, [64, 128, 255, 255].repeat(64));

    assert_ne!(frames[0].pixel_sha256, frames[1].pixel_sha256);
    assert_ne!(frames[1].pixel_sha256, frames[2].pixel_sha256);
    assert_ne!(frames[0].pixel_sha256, frames[2].pixel_sha256);

    for window in frames.windows(2) {
        assert!(window[0].presented_ns <= window[1].presented_ns);
    }
    for frame in &frames {
        assert!(frame.submitted_ns > 0);
        assert!(frame.submitted_ns <= frame.gpu_completed_ns);
        assert!(frame.gpu_completed_ns <= frame.presented_ns);
    }
    assert_eq!(gfx.total_allocated_resource_bytes(), 0);
}
