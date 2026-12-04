// SPDX-License-Identifier: GPL-3.0-or-later
//! Behavioral regression checks for delay and Schroeder-style reverb.
//!
//! Delay expectations are derived by hand from the indexed ring recurrence.
//! Reverb checks establish exact first-reflection timing, finite bounded
//! output and reset behavior without claiming compatibility with proprietary
//! environmental-audio effects.

use xenora_audio_dsp::{Delay, DspError, Reverb, ReverbParameters};

#[test]
fn integer_delay_matches_indexed_ring_recurrence() {
    // Four frames at 48 kHz is 1/12000 second.
    let mut delay = Delay::new(48_000, 1, 4.0 / 48_000.0, 0.001, 0.0, 1.0).unwrap();
    let mut input = [0.0f32; 10];
    input[0] = 1.0;
    let mut output = [0.0f32; 10];
    delay.process_interleaved(&input, &mut output).unwrap();
    assert_eq!(output[0..4], [0.0; 4]);
    assert_eq!(output[4], 1.0);
    assert_eq!(output[5..], [0.0; 5]);
}

#[test]
fn fractional_delay_interpolates_neighboring_frames() {
    let mut delay = Delay::new(48_000, 1, 4.5 / 48_000.0, 0.001, 0.0, 1.0).unwrap();
    let mut input = [0.0f32; 8];
    input[0] = 1.0;
    let mut output = [0.0f32; 8];
    delay.process_interleaved(&input, &mut output).unwrap();
    assert_eq!(output[0..4], [0.0; 4]);
    assert!((output[4] - 0.5).abs() < 1.0e-7);
    assert!((output[5] - 0.5).abs() < 1.0e-7);
    assert_eq!(output[6..], [0.0; 2]);
}

#[test]
fn feedback_echoes_decay_geometrically_and_reset_clears_state() {
    let mut delay = Delay::new(48_000, 1, 4.0 / 48_000.0, 0.001, 0.5, 1.0).unwrap();
    let mut input = [0.0f32; 13];
    input[0] = 1.0;
    let mut output = [0.0f32; 13];
    delay.process_interleaved(&input, &mut output).unwrap();
    assert!((output[4] - 1.0).abs() < 1.0e-7);
    assert!((output[8] - 0.5).abs() < 1.0e-7);
    assert!((output[12] - 0.25).abs() < 1.0e-7);

    delay.reset();
    let silence = [0.0f32; 13];
    let mut reset_output = [1.0f32; 13];
    delay
        .process_interleaved(&silence, &mut reset_output)
        .unwrap();
    assert_eq!(reset_output, [0.0; 13]);
}

#[test]
fn delay_rejects_unstable_or_misaligned_configuration() {
    assert_eq!(
        Delay::new(48_000, 1, 0.002, 0.001, 0.0, 1.0).err(),
        Some(DspError::InvalidTime)
    );
    assert_eq!(
        Delay::new(48_000, 1, 0.001, 0.001, 1.0, 1.0).err(),
        Some(DspError::InvalidGain)
    );
    assert_eq!(
        Delay::new(48_000, 1, 0.001, 0.001, 0.0, 1.5).err(),
        Some(DspError::InvalidGain)
    );

    let mut delay = Delay::new(48_000, 2, 0.001, 0.001, 0.0, 1.0).unwrap();
    let input = [0.0f32; 3];
    let mut output = [0.0f32; 3];
    assert_eq!(
        delay.process_interleaved(&input, &mut output),
        Err(DspError::InvalidBuffer)
    );
}

#[test]
fn reverb_first_reflection_timing_is_exact_and_initial_tail_is_bounded() {
    let mut reverb = Reverb::new(ReverbParameters {
        sample_rate: 48_000,
        channels: 1,
        decay_seconds: 1.0,
        wet: 1.0,
    })
    .unwrap();
    let mut input = [0.0f32; 3_000];
    input[0] = 1.0;
    let mut output = [0.0f32; 3_000];
    reverb.process_interleaved(&input, &mut output).unwrap();

    assert!(
        output[..1_559].iter().all(|sample| *sample == 0.0),
        "no reflection may appear before the first comb delay"
    );
    assert_ne!(output[1_559], 0.0);
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(
        output.iter().all(|sample| sample.abs() <= 2.0),
        "normalized passive reverb must remain bounded for a unit impulse"
    );
    assert!(
        output[1_560..].iter().any(|sample| sample.abs() > 1.0e-6),
        "later comb and diffuser reflections must form a tail"
    );
}

#[test]
fn reverb_long_run_is_finite_and_reset_is_exact() {
    let mut reverb = Reverb::new(ReverbParameters {
        sample_rate: 48_000,
        channels: 1,
        decay_seconds: 0.5,
        wet: 0.5,
    })
    .unwrap();
    let mut input = [0.0f32; 48_000];
    input[0] = 0.75;
    let mut output = [0.0f32; 48_000];
    reverb.process_interleaved(&input, &mut output).unwrap();
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(output.iter().all(|sample| sample.abs() <= 2.0));

    reverb.reset();
    let silence = [0.0f32; 128];
    let mut reset_output = [1.0f32; 128];
    reverb
        .process_interleaved(&silence, &mut reset_output)
        .unwrap();
    assert_eq!(reset_output, [0.0; 128]);
}

#[test]
fn stereo_reverb_channels_have_independent_decorrelated_state() {
    let mut reverb = Reverb::new(ReverbParameters {
        sample_rate: 48_000,
        channels: 2,
        decay_seconds: 1.0,
        wet: 1.0,
    })
    .unwrap();
    let mut input = [0.0f32; 4_000];
    input[0] = 1.0;
    let mut output = [0.0f32; 4_000];
    reverb.process_interleaved(&input, &mut output).unwrap();

    // The impulse is only in the left channel. The right channel receives
    // silence and must remain silent because this utility intentionally does
    // not implement cross-channel mixing.
    assert!(
        output
            .iter()
            .skip(1)
            .step_by(2)
            .all(|sample| *sample == 0.0)
    );
    assert!(output.iter().step_by(2).any(|sample| *sample != 0.0));
}

#[test]
fn reverb_rejects_invalid_parameters() {
    let parameters = ReverbParameters {
        decay_seconds: 0.0,
        ..Default::default()
    };
    assert_eq!(Reverb::new(parameters).err(), Some(DspError::InvalidTime));
    let parameters = ReverbParameters {
        wet: 1.5,
        ..Default::default()
    };
    assert_eq!(Reverb::new(parameters).err(), Some(DspError::InvalidGain));
}
