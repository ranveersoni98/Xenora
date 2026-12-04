// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent regression checks for compressor and limiter dynamics.
//!
//! The compressor vector was generated with a separate Python implementation
//! of the public feed-forward peak-detector equations: one-pole coefficient
//! `exp(-1/(tau * sample_rate))`, hard-knee static compression and dB-domain
//! gain application. Parameters: 48 kHz mono, -20 dBFS threshold, 4:1 ratio,
//! 1 ms attack, 50 ms release and a constant -10 dBFS input.

use xenora_audio_dsp::{Compressor, CompressorParameters, DspError, Limiter};

fn compressor() -> Compressor {
    Compressor::new(CompressorParameters {
        sample_rate: 48_000,
        channels: 1,
        threshold_db: -20.0,
        ratio: 4.0,
        attack_seconds: 0.001,
        release_seconds: 0.050,
        knee_db: 0.0,
        makeup_gain_db: 0.0,
    })
    .unwrap()
}

fn assert_close(actual: &[f32], expected: &[f64], tolerance: f64) {
    assert_eq!(actual.len(), expected.len());
    for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        let error = (f64::from(*actual) - expected).abs();
        assert!(
            error <= tolerance,
            "sample {index}: actual {actual}, expected {expected}, error {error}"
        );
    }
}

#[test]
fn compressor_attack_and_gain_match_independent_vector() {
    let amplitude = 0.316_227_76_f32;
    let input = [amplitude; 40];
    let mut output = [0.0f32; 40];
    let mut compressor = compressor();
    compressor.process_interleaved(&input, &mut output).unwrap();
    assert_close(
        &output,
        &[
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.316227766017,
            0.308466222503,
            0.298995151045,
            0.290351662898,
            0.282430929808,
            0.275145369834,
            0.268421208381,
            0.262195835431,
            0.256415751036,
            0.251034951109,
            0.246013646790,
            0.241317239276,
            0.236915492338,
            0.232781859234,
            0.228892931283,
            0.225227983080,
            0.221768595070,
            0.218498338480,
            0.215402510861,
            0.212467912967,
            0.209682659576,
            0.207036018365,
            0.204518272077,
        ],
        3.0e-6,
    );
    assert!((compressor.envelope() - 0.178795745426).abs() < 2.0e-6);
}

#[test]
fn compressor_soft_knee_matches_independent_static_curve() {
    let parameters = CompressorParameters {
        channels: 1,
        threshold_db: -20.0,
        ratio: 4.0,
        knee_db: 12.0,
        ..Default::default()
    };
    let compressor = Compressor::new(parameters).unwrap();
    let expected = [0.03125, 1.125, 3.78125, 7.5];
    for (level, expected) in [-25.0, -20.0, -15.0, -10.0].into_iter().zip(expected) {
        let actual = compressor.gain_reduction_db(level).unwrap();
        assert!(
            (actual - expected).abs() < 1.0e-12,
            "level {level}: actual {actual}, expected {expected}"
        );
    }
}

#[test]
fn compressor_release_and_reset_are_deterministic() {
    let mut compressor = compressor();
    let loud = [0.316_227_76_f32; 40];
    let mut loud_output = [0.0; 40];
    compressor
        .process_interleaved(&loud, &mut loud_output)
        .unwrap();
    let before_release = compressor.envelope();

    let silence = [0.0f32; 48];
    let mut silence_output = [1.0; 48];
    compressor
        .process_interleaved(&silence, &mut silence_output)
        .unwrap();
    assert!(compressor.envelope() < before_release);
    assert!(compressor.envelope() > 0.0);
    assert_eq!(silence_output, [0.0; 48]);

    compressor.reset();
    assert_eq!(compressor.envelope(), 0.0);
}

#[test]
fn limiter_never_exceeds_ceiling_and_links_channels() {
    let mut limiter = Limiter::new(48_000, 2, -6.0, 0.010).unwrap();
    let ceiling = limiter.ceiling();
    let input = [2.0, 0.1, -2.0, -0.1, 0.0, 0.0];
    let mut output = [0.0; 6];
    limiter.process_interleaved(&input, &mut output).unwrap();
    assert!(
        output
            .iter()
            .all(|sample| sample.abs() as f64 <= ceiling + 1.0e-7)
    );
    assert!((f64::from(output[0]) - ceiling).abs() < 1.0e-7);
    assert!(
        output[1] < 0.1,
        "channel-linked gain must attenuate the quiet channel"
    );
    assert!((f64::from(output[2]) + ceiling).abs() < 1.0e-7);
    let reduced_gain = limiter.gain();
    assert!(reduced_gain < 1.0);

    let silence = [0.0f32; 2];
    let mut silence_output = [0.0; 2];
    limiter
        .process_interleaved(&silence, &mut silence_output)
        .unwrap();
    assert!(limiter.gain() > reduced_gain);
}

#[test]
fn dynamics_reject_invalid_parameters_and_input() {
    let invalid = CompressorParameters {
        ratio: 0.5,
        ..Default::default()
    };
    assert_eq!(Compressor::new(invalid).err(), Some(DspError::InvalidRatio));
    let invalid = CompressorParameters {
        attack_seconds: 0.0,
        ..Default::default()
    };
    assert_eq!(Compressor::new(invalid).err(), Some(DspError::InvalidTime));
    assert_eq!(
        Limiter::new(48_000, 1, -61.0, 0.1).err(),
        Some(DspError::InvalidGain)
    );

    let mut limiter = Limiter::new(48_000, 1, -1.0, 0.1).unwrap();
    let input = [f32::INFINITY];
    let mut output = [0.0];
    assert_eq!(
        limiter.process_interleaved(&input, &mut output),
        Err(DspError::NonFiniteInput)
    );
}
