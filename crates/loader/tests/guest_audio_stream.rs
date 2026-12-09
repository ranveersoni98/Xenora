// SPDX-License-Identifier: GPL-3.0-or-later

//! Sustained original Win64 C++ audio streams sharing the 48 kHz render clock.

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{
    Clock, MockClock, ServicesState, SystemClock, register_standard_services,
};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

fn run_stream(clock: Arc<dyn Clock>, exact: bool) -> Arc<ServicesState> {
    let state = Arc::new(ServicesState::new(clock));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup_scheduled(
        include_bytes!("../../../fixtures/pe/audio-stream/audio-stream.exe"),
        StartupLayout {
            image_base: 0x1_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        Arc::clone(&state),
        2_000_000,
        64,
        |_| {},
    )
    .expect("start the authored streaming fixture");
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "guest exit code identifies the failed check line in entry.cpp"
    );

    // XAudio2 alternates (+0.25,-0.125) and (-0.5,+0.25), while WASAPI
    // contributes (+0.125,+0.0625) independently on each 480-frame quantum.
    let samples = state.take_guest_audio_samples();
    const FRAMES_PER_QUANTUM: usize = 480;
    const QUANTA: usize = 24;
    let expected_frames = QUANTA * FRAMES_PER_QUANTUM;
    let diagnostics = state.guest_audio_diagnostics();
    if exact {
        assert_eq!(samples.len(), expected_frames * 2);
        for (quantum, pcm) in samples
            .as_chunks::<{ FRAMES_PER_QUANTUM * 2 }>()
            .0
            .iter()
            .enumerate()
        {
            let expected = if quantum % 2 == 0 {
                [0.375, -0.0625]
            } else {
                [-0.375, 0.3125]
            };
            for (frame, sample) in pcm.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(*sample, expected, "quantum {quantum}, frame {frame}");
            }
        }
        assert_eq!(diagnostics.mixed_frames, expected_frames as u64);
        assert_eq!(diagnostics.missed_quanta, 0);
    } else {
        // SystemClock may dispatch a device interval between the two API
        // starts, or render trailing silence before the observer stops the
        // device. Require every source frame, exact allowed sample pairs,
        // and actual overlap without requiring an artificial shared start.
        let (mut xaudio_frames, mut wasapi_frames, mut combined_frames) = (0, 0, 0);
        for &sample in samples.as_chunks::<2>().0 {
            match sample {
                [0.375, -0.0625] | [-0.375, 0.3125] => {
                    xaudio_frames += 1;
                    wasapi_frames += 1;
                    combined_frames += 1;
                }
                [0.25, -0.125] | [-0.5, 0.25] => xaudio_frames += 1,
                [0.125, 0.0625] => wasapi_frames += 1,
                [0.0, 0.0] => {}
                _ => panic!("unexpected mixed sample pair {sample:?}"),
            }
        }
        assert_eq!(xaudio_frames, expected_frames);
        assert_eq!(wasapi_frames, expected_frames);
        assert!(
            combined_frames > 0,
            "the two APIs must share rendered frames"
        );
        assert!(diagnostics.mixed_frames >= expected_frames as u64);
    }
    assert_eq!(diagnostics.capture_dropped_frames, 0);
    assert_eq!(diagnostics.failures, 0);
    assert_eq!(state.xaudio2_diagnostics().engines, 0);
    assert!(!state.has_started_wasapi());
    state
}

#[test]
fn guest_sustains_xaudio2_and_wasapi_for_twenty_four_quanta() {
    run_stream(Arc::new(MockClock::new(0)), true);
}

#[test]
#[ignore = "requires an available CoreAudio output device and XENORA_AUDIO_OUTPUT=coreaudio"]
fn guest_sustains_both_audio_apis_on_native_output() {
    // Core Audio is the automatic default; an explicit offline override
    // would make this native-output assertion meaningless.
    assert_ne!(
        std::env::var("XENORA_AUDIO_OUTPUT").as_deref(),
        Ok("offline")
    );
    let state = run_stream(Arc::new(SystemClock), false);
    let native = state
        .guest_audio_diagnostics()
        .native
        .expect("native CoreAudio output counters");
    assert!(native.rendered_frames > 0);
}
