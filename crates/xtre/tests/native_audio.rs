// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use xenora_loader::ExitReason;
use xenora_xtre::{ApplicationConfig, RuntimeSession};

#[test]
#[ignore = "requires an available CoreAudio output device and XENORA_AUDIO_OUTPUT=coreaudio"]
fn realtime_xtre_plays_the_authored_xaudio2_and_wasapi_stream() {
    // Core Audio is the automatic default; an explicit offline override
    // would make this native-output assertion meaningless.
    assert_ne!(
        std::env::var("XENORA_AUDIO_OUTPUT").as_deref(),
        Ok("offline")
    );
    let image = include_bytes!("../../../fixtures/pe/audio-stream/audio-stream.exe");
    let config = ApplicationConfig::single("audio-stream.exe", image.to_vec(), 0);
    let session =
        RuntimeSession::new_with_system_clock(config).expect("prepare a real-time session");
    let state = session.state();
    let report = session.launch().expect("run the original mixed audio PE");
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(report.open_handles, 0);
    assert_eq!(state.open_handle_count(), 0);
    assert_eq!(state.xaudio2_diagnostics().engines, 0);
    assert!(!state.has_started_wasapi());

    let diagnostics = state.guest_audio_diagnostics();
    let native = diagnostics.native.expect("real CoreAudio ring diagnostics");
    assert!(native.rendered_frames > 0);
    assert_eq!(native.rejected_frames, 0);
    assert_eq!(diagnostics.failures, 0);
    assert_eq!(diagnostics.capture_dropped_frames, 0);

    // The guest supplies 24 quanta of 480 frames per API. XAudio2 alternates
    // (+0.25, -0.125) and (-0.5, +0.25), and WASAPI adds (+0.125, +0.0625).
    // Live start may put one stream ahead of the other, so count each source
    // in the actual mixed pairs without fixing when the overlap must begin.
    const SOURCE_FRAMES: usize = 24 * 480;
    let samples = state.take_guest_audio_samples();
    let (stereo, remainder) = samples.as_chunks::<2>();
    assert!(remainder.is_empty());
    let (mut xaudio, mut wasapi, mut overlap) = (0, 0, 0);
    for &pair in stereo {
        match pair {
            [0.375, -0.0625] | [-0.375, 0.3125] => {
                xaudio += 1;
                wasapi += 1;
                overlap += 1;
            }
            [0.25, -0.125] | [-0.5, 0.25] => xaudio += 1,
            [0.125, 0.0625] => wasapi += 1,
            [0.0, 0.0] => {}
            _ => panic!("unexpected mixed sample pair {pair:?}"),
        }
    }
    assert_eq!(xaudio, SOURCE_FRAMES);
    assert_eq!(wasapi, SOURCE_FRAMES);
    assert!(
        overlap > 0,
        "both guest APIs must contribute to a mixed frame"
    );
}
