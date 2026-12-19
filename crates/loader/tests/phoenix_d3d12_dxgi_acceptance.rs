// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance test executing an independently authored PE32+ D3D12 + DXGI
//! guest through Xenora's loader, DBT, Win64 COM runtime, and graphics backend.

use std::sync::Arc;

use xenora_loader::graphics::GraphicsBackendId;
use xenora_loader::services::gaming_runtime::register_synthetic_lifecycle;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/phoenix-d3d12-dxgi-present.exe");
const RUNTIME_GUEST: &[u8] =
    include_bytes!("../../../fixtures/pe/phoenix-runtime-d3d12-dxgi-present.exe");
const IMAGE_BASE: u64 = 0x1_4000_0000;

#[test]
fn phoenix_d3d12_dxgi_acceptance_presents_three_ordered_frames_and_shuts_down_cleanly() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    // Presented-frame history is opt-in; these acceptance tests read it.
    state
        .graphics
        .lock()
        .unwrap()
        .set_presented_frame_history(true);
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let outcome = run_synthetic_startup(
        GUEST,
        StartupLayout {
            image_base: IMAGE_BASE,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        100_000,
    )
    .expect("execute phoenix D3D12 + DXGI PE fixture");

    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));

    let gfx = state.graphics.lock().unwrap();
    let frames = gfx.presented_frames_snapshot();
    assert_eq!(frames.len(), 3, "expected 3 distinct presented frames");

    assert_eq!(frames[0].present_sequence, 1);
    assert_eq!(frames[0].buffer_index, 0);
    assert_eq!((frames[0].width, frames[0].height), (4, 4));
    assert_eq!(frames[0].draw_count, 1);
    assert_eq!(frames[0].backend, GraphicsBackendId::SoftwareReference);
    assert_eq!(frames[0].pixels, [240, 20, 40, 255].repeat(16));

    assert_eq!(frames[1].present_sequence, 2);
    assert_eq!(frames[1].buffer_index, 1);
    assert_eq!((frames[1].width, frames[1].height), (4, 4));
    assert_eq!(frames[1].draw_count, 1);
    assert_eq!(frames[1].backend, GraphicsBackendId::SoftwareReference);
    assert_eq!(frames[1].pixels, [20, 230, 60, 255].repeat(16));

    assert_eq!(frames[2].present_sequence, 3);
    assert_eq!(frames[2].buffer_index, 0);
    assert_eq!((frames[2].width, frames[2].height), (8, 8));
    assert_eq!(frames[2].draw_count, 1);
    assert_eq!(frames[2].backend, GraphicsBackendId::SoftwareReference);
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

#[test]
fn synthetic_runtime_guest_presents_pixels_and_releases_resources() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    // Presented-frame history is opt-in; these acceptance tests read it.
    state
        .graphics
        .lock()
        .unwrap()
        .set_presented_frame_history(true);
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    register_synthetic_lifecycle(&mut registry, Arc::clone(&state));
    let outcome = run_synthetic_startup(
        RUNTIME_GUEST,
        StartupLayout {
            image_base: IMAGE_BASE,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        100_000,
    )
    .expect("execute synthetic runtime and D3D12 guest");
    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
    let graphics = state.graphics.lock().unwrap();
    let frames = graphics.presented_frames_snapshot();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].pixels, [240, 20, 40, 255].repeat(16));
    assert_eq!(frames[1].pixels, [20, 230, 60, 255].repeat(16));
    assert_eq!(frames[2].pixels, [64, 128, 255, 255].repeat(64));
    assert!(frames.iter().all(|frame| frame.draw_count == 1));
    assert_eq!(graphics.total_allocated_resource_bytes(), 0);
}
