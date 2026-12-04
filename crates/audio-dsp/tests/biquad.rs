// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent golden-vector checks for the Audio EQ Cookbook biquads.
//!
//! The vectors in this file were generated with a small Python implementation
//! written directly from Robert Bristow-Johnson's public Audio EQ Cookbook
//! bilinear-transform formulae, not by executing the Rust implementation.
//! Parameters: 48 kHz sample rate, 1 kHz cutoff/center frequency and
//! `Q = 1/sqrt(2)` for the four non-peaking types; 2 kHz, `Q = 2` and +6 dB
//! for the peaking filter.

use xenora_audio_dsp::{Biquad, DspError};

const Q_BUTTERWORTH: f64 = std::f64::consts::FRAC_1_SQRT_2;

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

fn impulse_response(filter: &mut Biquad) -> [f32; 12] {
    let mut input = [0.0f32; 12];
    input[0] = 1.0;
    let mut output = [0.0f32; 12];
    filter.process_interleaved(&input, &mut output).unwrap();
    output
}

fn assert_coefficients(filter: &Biquad, expected: [f64; 5]) {
    let coefficients = filter.coefficients();
    let actual = [
        coefficients.b0,
        coefficients.b1,
        coefficients.b2,
        coefficients.a1,
        coefficients.a2,
    ];
    for (index, (actual, expected)) in actual.into_iter().zip(expected).enumerate() {
        assert!(
            (actual - expected).abs() <= 2.0e-11,
            "coefficient {index}: actual {actual}, expected {expected}"
        );
    }
}

#[test]
fn low_pass_matches_independent_impulse_response() {
    let mut filter = Biquad::low_pass(48_000, 1_000.0, Q_BUTTERWORTH, 1).unwrap();
    assert_coefficients(
        &filter,
        [
            0.003916126661,
            0.007832253321,
            0.003916126661,
            -1.815341082705,
            0.831005589347,
        ],
    );
    assert_close(
        &impulse_response(&mut filter),
        &[
            0.003916126661,
            0.014941358933,
            0.027785466220,
            0.038023745545,
            0.045936189675,
            0.051791907224,
            0.055846746562,
            0.058341528983,
            0.059500815852,
            0.059532138794,
            0.058625626750,
            0.056953968655,
        ],
        2.0e-6,
    );
}

#[test]
fn high_pass_matches_independent_impulse_response() {
    let mut filter = Biquad::high_pass(48_000, 1_000.0, Q_BUTTERWORTH, 1).unwrap();
    assert_coefficients(
        &filter,
        [
            0.911586668013,
            -1.823173336026,
            0.911586668013,
            -1.815341082705,
            0.831005589347,
        ],
    );
    assert_close(
        &impulse_response(&mut filter),
        &[
            0.911586668013,
            -0.168332607136,
            -0.151528045573,
            -0.135189748911,
            -0.119494852345,
            -0.104580477666,
            -0.090548347359,
            -0.077469173455,
            -0.065386790454,
            -0.054322010835,
            -0.044276189626,
            -0.035234491386,
        ],
        2.0e-6,
    );
}

#[test]
fn band_pass_matches_independent_impulse_response() {
    let mut filter = Biquad::band_pass(48_000, 1_000.0, Q_BUTTERWORTH, 1).unwrap();
    assert_coefficients(
        &filter,
        [
            0.084497205327,
            0.0,
            -0.084497205327,
            -1.815341082705,
            0.831005589347,
        ],
    );
    assert_close(
        &impulse_response(&mut filter),
        &[
            0.084497205327,
            0.153391248203,
            0.123742579353,
            0.097166003366,
            0.073558662670,
            0.052788570442,
            0.034701600797,
            0.019127644471,
            0.005885974603,
            -0.005210127959,
            -0.014349437123,
            -0.021719477269,
        ],
        2.0e-6,
    );
}

#[test]
fn notch_matches_independent_impulse_response() {
    let mut filter = Biquad::notch(48_000, 1_000.0, Q_BUTTERWORTH, 1).unwrap();
    assert_coefficients(
        &filter,
        [
            0.915502794673,
            -1.815341082705,
            0.915502794673,
            -1.815341082705,
            0.831005589347,
        ],
    );
    assert_close(
        &impulse_response(&mut filter),
        &[
            0.915502794673,
            -0.153391248203,
            -0.123742579353,
            -0.097166003366,
            -0.073558662670,
            -0.052788570442,
            -0.034701600797,
            -0.019127644471,
            -0.005885974603,
            0.005210127959,
            0.014349437123,
            0.021719477269,
        ],
        2.0e-6,
    );
}

#[test]
fn peaking_matches_independent_impulse_response() {
    let mut filter = Biquad::peaking(48_000, 2_000.0, 2.0, 6.0, 1).unwrap();
    assert_coefficients(
        &filter,
        [
            1.043593532516,
            -1.847234525448,
            0.868804371311,
            -1.847234525448,
            0.912397903828,
        ],
    );
    assert_close(
        &impulse_response(&mut filter),
        &[
            1.043593532516,
            0.080527478350,
            0.065384958052,
            0.047308249510,
            0.027732333166,
            0.008064175608,
            -0.010406499046,
            -0.026580981248,
            -0.039606438365,
            -0.048909948807,
            -0.054211314731,
            -0.055515677473,
        ],
        2.0e-6,
    );
}

#[test]
fn stereo_state_is_independent_and_reset_is_exact() {
    let mut filter = Biquad::low_pass(48_000, 1_000.0, Q_BUTTERWORTH, 2).unwrap();
    let input = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let mut output = [0.0; 6];
    filter.process_interleaved(&input, &mut output).unwrap();
    assert!(output[0] != 0.0);
    assert_eq!(output[1], 0.0);
    assert_eq!(output[3], 0.0);
    assert_eq!(output[5], 0.0);

    filter.reset();
    let silence = [0.0f32; 6];
    let mut reset_output = [1.0f32; 6];
    filter
        .process_interleaved(&silence, &mut reset_output)
        .unwrap();
    assert_eq!(reset_output, [0.0; 6]);
}

#[test]
fn invalid_parameters_and_buffers_are_rejected() {
    assert_eq!(
        Biquad::low_pass(48_000, 24_000.0, 1.0, 1).err(),
        Some(DspError::InvalidFrequency)
    );
    assert_eq!(
        Biquad::low_pass(48_000, 1_000.0, f64::NAN, 1).err(),
        Some(DspError::InvalidQuality)
    );
    assert_eq!(
        Biquad::low_pass(48_000, 1_000.0, 1.0, 0).err(),
        Some(DspError::InvalidChannelCount)
    );
    assert_eq!(
        Biquad::low_pass(7_999, 1_000.0, 1.0, 1).err(),
        Some(DspError::InvalidSampleRate)
    );

    let mut filter = Biquad::low_pass(48_000, 1_000.0, 1.0, 2).unwrap();
    let input = [0.0f32; 3];
    let mut output = [0.0f32; 3];
    assert_eq!(
        filter.process_interleaved(&input, &mut output),
        Err(DspError::InvalidBuffer)
    );
    let nonfinite = [f32::NAN, 0.0];
    let mut nonfinite_output = [0.0; 2];
    assert_eq!(
        filter.process_interleaved(&nonfinite, &mut nonfinite_output),
        Err(DspError::NonFiniteInput)
    );
}
