// SPDX-License-Identifier: GPL-3.0-or-later

//! Original guest-driven runtime, D3D12, DXGI and native Metal acceptance.

use std::sync::Arc;

use xenora::hosted_graphics::{install_metal, native_draw_completed, native_frame_presented};
use xenora_loader::graphics::GraphicsBackendId;
use xenora_loader::services::gaming_runtime::register_synthetic_lifecycle;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/phoenix-runtime-d3d12-dxgi-present.exe");

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn authored_runtime_guest_renders_three_native_frames_and_releases_resources() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    // Presented-frame history is opt-in; this test reads it back.
    state
        .graphics
        .lock()
        .unwrap()
        .set_presented_frame_history(true);
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    register_synthetic_lifecycle(&mut registry, Arc::clone(&state));
    install_metal(&state).expect("native Metal backend");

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
    .expect("execute authored runtime-to-Metal PE");

    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    assert_eq!(state.open_handle_count(), 0);
    // PHOENIX_V39_PRODUCTION_DRAW: ensure the public evidence gates agree.
    assert!(native_draw_completed(&state));
    assert!(native_frame_presented(&state));
    let graphics = state.graphics.lock().unwrap();
    let frames = graphics.presented_frames_snapshot();
    assert_eq!(frames.len(), 3);
    assert!(
        frames
            .iter()
            .all(|frame| frame.backend == GraphicsBackendId::MetalNative && frame.draw_count == 1)
    );
    assert_eq!(frames[0].pixels, [240, 20, 40, 255].repeat(16));
    assert_eq!(frames[1].pixels, [20, 230, 60, 255].repeat(16));
    assert_eq!(frames[2].pixels, [64, 128, 255, 255].repeat(64));
    assert_eq!(graphics.total_allocated_resource_bytes(), 0);
}
