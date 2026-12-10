// SPDX-License-Identifier: GPL-3.0-or-later

//! Original guest-controlled intro/menu/scene transition fixture. The test
//! checks pixels and draw records, not just a present counter. This is a
//! bounded synthetic session, not a real-time or commercial-game gate.

use xenora_loader::graphics::GraphicsBackendId;
use xenora_xtre::{ApplicationConfig, GraphicsBackend, PersistentInputs, PersistentSession};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/p0-intro-menu/intro-menu.exe");
const INPUTS: [u32; 9] = [0, 0, 0, 0, 0, 1, 16, 8, 4];

fn pixel(frame: &[u8], x: usize, y: usize) -> [u8; 4] {
    frame[(y * 64 + x) * 4..][..4].try_into().unwrap()
}

fn run(backend: GraphicsBackend, expected_backend: GraphicsBackendId) {
    let mut config = ApplicationConfig::single("intro-menu.exe", GUEST.to_vec(), 0)
        .with_graphics_backend(backend);
    config.step_budget = 10_000_000;
    let inputs = PersistentInputs::new().inputs(INPUTS).stop();
    let session = PersistentSession::new_with_replay_clock(config, inputs)
        .expect("create original intro/menu session");
    let state = session.state();
    let report = session
        .launch()
        .expect("guest completes intro/menu session");
    assert_eq!(report.frames.len(), 9);
    assert_eq!(state.open_handle_count(), 0);

    for (index, frame) in report.frames.iter().enumerate() {
        assert_eq!(frame.sequence, (index + 1) as u64);
        assert_eq!((frame.width, frame.height), (64, 64));
        assert_eq!(frame.backend, Some(expected_backend));
        assert_eq!(frame.draw_count, 1);
        assert_eq!(frame.rgba.len(), 64 * 64 * 4);
        // A triangle cannot cover the corner; this checks the guest's scene
        // transition through the rendered clear colour independently of the
        // session report's stage label.
        let background = match index {
            0..=3 => [8, 8, 16, 255],
            4..=6 => [16, 32, 64, 255],
            _ => [32, 64, 16, 255],
        };
        assert_eq!(pixel(&frame.rgba, 0, 0), background, "frame {index}");
    }

    // The moving intro triangle is drawn from guest-updated vertices.
    for (index, x) in [16, 21, 26, 31].into_iter().enumerate() {
        assert_eq!(pixel(&report.frames[index].rgba, x, 32), [255, 0, 0, 255]);
    }
    // Menu input 1 changes selection from the upper to the lower item.
    assert_eq!(pixel(&report.frames[4].rgba, 16, 22), [255, 0, 0, 255]);
    assert_eq!(pixel(&report.frames[5].rgba, 16, 42), [255, 0, 0, 255]);
    assert_eq!(pixel(&report.frames[5].rgba, 16, 22), [16, 32, 64, 255]);
    // Selection enters the scene; input 8 moves its triangle left, then input
    // 4 returns it to the centre. These probes are away from triangle edges.
    assert_eq!(pixel(&report.frames[7].rgba, 30, 32), [255, 0, 0, 255]);
    assert_eq!(pixel(&report.frames[8].rgba, 32, 32), [255, 0, 0, 255]);
}

#[test]
fn reference_guest_intro_menu_and_scene_pixels() {
    run(
        GraphicsBackend::Reference,
        GraphicsBackendId::SoftwareReference,
    );
}

#[test]
#[ignore = "requires native Metal on Apple Silicon"]
fn metal_guest_intro_menu_and_scene_pixels() {
    run(GraphicsBackend::Metal, GraphicsBackendId::MetalNative);
}
