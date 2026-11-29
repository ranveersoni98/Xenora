// SPDX-License-Identifier: GPL-3.0-or-later

//! V6 persistent interactive acceptance. The reference backend runs
//! everywhere; native Metal is run by `scripts/test-gpu.sh`.

use xenora_acceptance::interactive::{self, Model};
use xenora_acceptance::record::{Status, assert_gate};
use xenora_xtre::GraphicsBackend;

#[test]
fn sessions_follow_their_inputs_on_the_reference_backend() {
    let records = interactive::run_backend(GraphicsBackend::Reference);
    assert_gate(&records);
    assert_eq!(records.len(), 12);
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn sessions_follow_their_inputs_on_native_metal() {
    let records = interactive::run_backend(GraphicsBackend::Metal);
    assert_gate(&records);
    assert_eq!(records.len(), 12);
}

/// A session judged against other inputs must fail, so the model really
/// depends on what was sent.
#[test]
fn frames_for_other_inputs_are_rejected() {
    let sent = interactive::inputs(7, 16);
    let mut claimed = sent.clone();
    claimed[3] ^= 8;
    let session = interactive::session(GraphicsBackend::Reference, interactive::plan(&sent));
    let good = interactive::check_session(GraphicsBackend::Reference, "good", &sent, &session);
    assert_eq!(good.status(), Status::Pass, "{:?}", good.failure);
    let bad = interactive::check_session(GraphicsBackend::Reference, "bad", &claimed, &session);
    assert_eq!(bad.status(), Status::Fail);
}

/// A blank frame and an all-red frame must both contradict the model.
#[test]
fn uniform_frames_are_rejected() {
    let mut model = Model::default();
    model.apply(0);
    for pixel in [[0, 0, 0, 255], [255, 0, 0, 255]] {
        let frame = pixel.repeat(64 * 64);
        assert!(model.check_frame(&frame).0.is_some(), "{pixel:?}");
    }
}
