// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance coverage for XTRE graphics startup.
//!
//! The package is the existing original `fixtures/pe/package-scene` fixture: an
//! executable plus one provider DLL that draws two frames through the standard
//! graphics services and exports them to `C:\package-frames.bin`. XTRE installs
//! the same native Metal adapter as the hosted CLI; the reference backend runs
//! in the ordinary CPU test suite and the Metal case is gated behind
//! `scripts/test-gpu.sh`.

use xenora_loader::ExitReason;
use xenora_loader::ServicesState;
use xenora_loader::graphics::GraphicsBackendId;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, GraphicsBackend, Milestone, RuntimeSession, run,
};

const SCENE: &[u8] = include_bytes!("../../../fixtures/pe/package-scene/xenora-package-scene.exe");
const PROVIDER: &[u8] = include_bytes!("../../../fixtures/pe/package-scene/xenora_scene.dll");
const REJECTED: &[u8] =
    include_bytes!("../../../fixtures/pe/package-scene/reject/xenora_scene.dll");
const EXPORT: &str = r"C:\package-frames.bin";
const FRAME_BYTES: usize = 96;

fn scene_config(provider: &'static [u8], backend: GraphicsBackend) -> ApplicationConfig {
    ApplicationConfig::single("xenora-package-scene.exe", SCENE.to_vec(), 0)
        .with_module("xenora_scene.dll", provider.to_vec())
        .with_graphics_backend(backend)
}

fn expected_frames() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(FRAME_BYTES);
    bytes.extend([255, 0, 0, 255].repeat(12));
    bytes.extend([10, 20, 30, 255].repeat(12));
    bytes
}

fn second_frame() -> Vec<u8> {
    [10, 20, 30, 255].repeat(12)
}

fn assert_scene_export(state: &ServicesState) {
    let exported = state
        .file_contents(EXPORT)
        .expect("the scene exported its two frames");
    assert_eq!(exported.len(), FRAME_BYTES);
    assert_eq!(exported, expected_frames());
}

fn assert_presentation(state: &ServicesState, expected: GraphicsBackendId) {
    let graphics = state.graphics.lock().expect("graphics context");
    assert_eq!(graphics.current_backend_id(), expected);
    let presentation = graphics.last_presentation.lock().expect("presentation");
    assert_eq!(presentation.backend, Some(expected));
    assert_eq!(presentation.width, 4);
    assert_eq!(presentation.height, 3);
    assert_eq!(presentation.draw_count, 1);
    assert_eq!(presentation.frame_index, 2);
    // The last executed command list produced the second exported frame.
    assert_eq!(presentation.pixels, second_frame());
}

#[test]
fn the_original_package_scene_draws_and_exports_on_the_reference_backend() {
    for attempt in 0..2 {
        let session = RuntimeSession::new(scene_config(PROVIDER, GraphicsBackend::Reference))
            .unwrap_or_else(|failure| panic!("attempt {attempt}: {failure}"));
        let state = session.state();
        let report = session
            .launch()
            .unwrap_or_else(|failure| panic!("attempt {attempt}: {failure}"));

        assert_eq!(report.application, "xenora-package-scene.exe");
        assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(report.exit_status, Some(0));
        assert_eq!(report.graphics_backend, GraphicsBackend::Reference);
        assert_eq!(report.open_handles, 0);
        assert!(report.milestones.iter().any(|milestone| {
            matches!(
                milestone,
                Milestone::GraphicsPrepared { backend } if *backend == "reference"
            )
        }));
        assert!(
            report
                .summary_json()
                .contains("\"graphics_backend\":\"reference\"")
        );
        assert_scene_export(&state);
        assert_presentation(&state, GraphicsBackendId::SoftwareReference);
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_original_package_scene_renders_both_frames_on_native_metal() {
    let session = RuntimeSession::new(scene_config(PROVIDER, GraphicsBackend::Metal))
        .expect("native Metal session");
    let state = session.state();
    let report = session.launch().expect("native Metal launch");

    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(report.exit_status, Some(0));
    assert_eq!(report.graphics_backend, GraphicsBackend::Metal);
    assert_eq!(report.open_handles, 0);
    assert!(report.milestones.iter().any(|milestone| {
        matches!(
            milestone,
            Milestone::GraphicsPrepared { backend } if *backend == "metal"
        )
    }));
    assert!(
        report
            .summary_json()
            .contains("\"graphics_backend\":\"metal\"")
    );
    assert_scene_export(&state);
    assert_presentation(&state, GraphicsBackendId::MetalNative);
}

#[test]
fn a_rejected_provider_stops_before_the_scene_exports_anything() {
    let session = RuntimeSession::new(scene_config(REJECTED, GraphicsBackend::Reference))
        .expect("a structurally valid rejected package");
    let state = session.state();
    let failure = session
        .launch()
        .expect_err("the rejected provider must stop startup");

    assert_eq!(failure.phase, FailurePhase::Initialization);
    assert_eq!(failure.code, "guest-initialization");
    assert!(failure.message.contains("returned FALSE"), "{failure}");
    assert_eq!(state.file_contents(EXPORT), None);
    assert_eq!(state.open_handle_count(), 0);
}

#[test]
fn graphics_backend_names_round_trip_and_reject_unknown_values() {
    for (name, backend) in [
        ("none", GraphicsBackend::None),
        ("reference", GraphicsBackend::Reference),
        ("metal", GraphicsBackend::Metal),
    ] {
        assert_eq!(GraphicsBackend::parse(name), Some(backend));
        assert_eq!(backend.name(), name);
    }
    assert_eq!(GraphicsBackend::parse("vulkan"), None);
    assert_eq!(GraphicsBackend::parse(""), None);
}

#[test]
fn a_graphics_session_can_also_select_isolated_storage() {
    let config = scene_config(PROVIDER, GraphicsBackend::Reference).with_storage_scope("scene");
    let report = run(config).expect("scoped graphics session");

    assert_eq!(report.storage_scope.as_deref(), Some("scene"));
    assert_eq!(report.graphics_backend, GraphicsBackend::Reference);
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
}
