// SPDX-License-Identifier: GPL-3.0-or-later

//! V5 graphics acceptance. The reference configuration runs everywhere; the
//! Metal cases need a native device and are run by `scripts/test-gpu.sh`.

use xenora_acceptance::raster;
use xenora_acceptance::record::{FailureClass, Record, Status, assert_gate};
use xenora_acceptance::scene::{self, Config};

fn blocked(records: &[Record]) -> Vec<&str> {
    records
        .iter()
        .filter(|record| record.status() == Status::Blocked)
        .map(|record| record.case.as_str())
        .collect()
}

#[test]
fn the_scene_matches_the_oracle_on_the_reference_backend() {
    let records = scene::run_config(Config::Reference);
    assert_gate(&records);
    // Six frames, fourteen refused calls, the session and the replay.
    assert_eq!(records.len(), 22);
    assert_eq!(blocked(&records), ["session"]);
}

/// A wrong expected frame must fail the gate, every frame of it.
#[test]
fn a_wrong_expected_frame_is_rejected() {
    let outcome = scene::launch(Config::Reference).expect("reference launch");
    let mut expected = scene::expected_frames();
    for frame in &mut expected {
        frame[0] ^= 0x40;
    }
    let records = scene::check(Config::Reference, &outcome, &expected);
    for record in &records[..6] {
        let failure = record.failure.as_ref().expect("a failure");
        assert_eq!(failure.class, FailureClass::WrongResult, "{}", record.case);
        assert_eq!(record.status(), Status::Fail, "{}", record.case);
    }
}

/// The scene's frames must differ from one another, so a renderer that ignored
/// its inputs could not satisfy them.
#[test]
fn the_expected_frames_are_distinct() {
    let frames = scene::expected_frames();
    for (n, frame) in frames.iter().enumerate().take(5) {
        assert_eq!(frame.len(), raster::FRAME_BYTES);
        for other in &frames[n + 1..5] {
            assert_ne!(frame, other);
        }
    }
    // The last frame deliberately repeats the first.
    assert_eq!(frames[0], frames[5]);
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_scene_matches_the_oracle_on_the_hosted_metal_adapter() {
    let records = scene::run_config(Config::MetalHosted);
    assert_gate(&records);
    assert_eq!(
        blocked(&records),
        ["frame/textured", "frame/textured-indexed32", "session"]
    );
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn translated_sampling_draws_match_the_oracle_on_native_metal() {
    let records = scene::run_config(Config::MetalTextured);
    assert_gate(&records);
    assert_eq!(blocked(&records), ["session"]);
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn depth_blend_and_compute_scenes_match_on_native_metal() {
    let records = xenora_acceptance::backend::run_backend();
    assert_gate(&records);
    assert_eq!(records.len(), 3);
}

#[test]
fn abutting_triangles_cover_their_union_on_the_reference_backend() {
    let records = xenora_acceptance::seam::run(false);
    assert_gate(&records);
    assert_eq!(records.len(), 2);
    assert!(blocked(&records).is_empty());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn abutting_triangles_on_native_metal() {
    let records = xenora_acceptance::seam::run(true);
    assert_gate(&records);
    assert_eq!(blocked(&records), ["shared-edge/lower-then-upper"]);
}
