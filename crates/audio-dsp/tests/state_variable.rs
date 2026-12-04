// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent golden-vector checks for the state-variable filter.
//!
//! The vectors were generated with a separate Python implementation of the
//! publicly documented XAudio2 state-variable recurrence:
//! `low += F * band`, `high = x - low - OneOverQ * band`,
//! `band += F * high`, `notch = low + high`. Parameters: `F = 0.5`,
//! `OneOverQ = 0.75`, mono impulse input.

use xenora_audio_dsp::{DspError, StateVariableFilter, StateVariableFilterType};

fn impulse(filter_type: StateVariableFilterType) -> [f32; 12] {
    let mut filter = StateVariableFilter::new(filter_type, 0.5, 0.75, 1).unwrap();
    let mut input = [0.0f32; 12];
    input[0] = 1.0;
    let mut output = [0.0f32; 12];
    filter.process_interleaved(&input, &mut output).unwrap();
    output
}

fn assert_close(actual: &[f32], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len());
    for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        let error = (f64::from(*actual) - expected).abs();
        assert!(
            error <= 2.0e-7,
            "sample {index}: actual {actual}, expected {expected}, error {error}"
        );
    }
}

#[test]
fn low_pass_matches_independent_recurrence_vector() {
    assert_close(
        &impulse(StateVariableFilterType::LowPass),
        &[
            0.0,
            0.25,
            0.34375,
            0.31640625,
            0.22021484375,
            0.105041503906,
            0.006797790527,
            -0.056303977966,
            -0.081666588783,
            -0.077101573348,
            -0.054973045364,
            -0.027399454033,
        ],
    );
}

#[test]
fn band_pass_matches_independent_recurrence_vector() {
    assert_close(
        &impulse(StateVariableFilterType::BandPass),
        &[
            0.5,
            0.1875,
            -0.0546875,
            -0.1923828125,
            -0.230346679688,
            -0.196487426758,
            -0.126203536987,
            -0.050725221634,
            0.009130030870,
            0.044257055968,
            0.055147182662,
            0.048166716180,
        ],
    );
}

#[test]
fn high_pass_matches_independent_recurrence_vector() {
    assert_close(
        &impulse(StateVariableFilterType::HighPass),
        &[
            1.0,
            -0.625,
            -0.484375,
            -0.275390625,
            -0.075927734375,
            0.067718505859,
            0.140567779541,
            0.150956630707,
            0.119710505009,
            0.070254050195,
            0.021780253388,
            -0.013960932964,
        ],
    );
}

#[test]
fn notch_matches_independent_recurrence_vector() {
    assert_close(
        &impulse(StateVariableFilterType::Notch),
        &[
            1.0,
            -0.375,
            -0.140625,
            0.041015625,
            0.144287109375,
            0.172760009766,
            0.147365570068,
            0.094652652740,
            0.038043916225,
            -0.006847523153,
            -0.033192791976,
            -0.041360386997,
        ],
    );
}

#[test]
fn parameter_updates_preserve_state_and_reset_clears_it() {
    let mut filter =
        StateVariableFilter::new(StateVariableFilterType::LowPass, 0.5, 0.75, 1).unwrap();
    let impulse = [1.0f32, 0.0, 0.0, 0.0];
    let mut first = [0.0f32; 4];
    filter.process_interleaved(&impulse, &mut first).unwrap();
    assert!(first[1] != 0.0);

    filter
        .set_parameters(StateVariableFilterType::HighPass, 0.25, 1.0)
        .unwrap();
    assert_eq!(filter.filter_type(), StateVariableFilterType::HighPass);
    assert_eq!(filter.frequency(), 0.25);
    let silence = [0.0f32; 2];
    let mut continued = [0.0f32; 2];
    filter
        .process_interleaved(&silence, &mut continued)
        .unwrap();
    assert!(
        continued.iter().any(|sample| *sample != 0.0),
        "the existing state-variable memory must continue after a coefficient update"
    );

    filter.reset();
    let mut reset = [1.0f32; 2];
    filter.process_interleaved(&silence, &mut reset).unwrap();
    assert_eq!(reset, [0.0; 2]);
}

#[test]
fn stereo_state_is_independent_and_f64_processing_matches() {
    let mut filter =
        StateVariableFilter::new(StateVariableFilterType::BandPass, 0.5, 0.75, 2).unwrap();
    let input = [1.0, 0.0, 0.0, 0.0];
    let mut output = [0.0f32; 4];
    filter.process_interleaved(&input, &mut output).unwrap();
    assert_eq!(output, [0.5, 0.0, 0.1875, 0.0]);

    let mut f64_filter =
        StateVariableFilter::new(StateVariableFilterType::BandPass, 0.5, 0.75, 1).unwrap();
    let mut samples = [1.0f64, 0.0];
    f64_filter.process_in_place_f64(&mut samples).unwrap();
    assert_eq!(samples, [0.5, 0.1875]);
}

#[test]
fn invalid_state_variable_parameters_and_input_are_rejected() {
    assert_eq!(
        StateVariableFilter::new(StateVariableFilterType::LowPass, 1.5, 1.0, 1).err(),
        Some(DspError::InvalidFrequency)
    );
    assert_eq!(
        StateVariableFilter::new(StateVariableFilterType::LowPass, 0.5, 0.0, 1).err(),
        Some(DspError::InvalidQuality)
    );
    let mut filter =
        StateVariableFilter::new(StateVariableFilterType::LowPass, 0.5, 0.75, 1).unwrap();
    let mut samples = [f32::NAN];
    assert_eq!(
        filter.process_in_place(&mut samples),
        Err(DspError::NonFiniteInput)
    );
}

#[test]
fn extreme_finite_input_does_not_propagate_non_finite_output() {
    let mut filter =
        StateVariableFilter::new(StateVariableFilterType::LowPass, 1.0, 1.0e-6, 1).unwrap();
    let input = [f32::MAX; 128];
    let mut output = [0.0f32; 128];
    filter.process_interleaved(&input, &mut output).unwrap();
    assert!(output.iter().all(|sample| sample.is_finite()));

    let mut wide = [f64::MAX; 128];
    for _ in 0..4 {
        filter.process_in_place_f64(&mut wide).unwrap();
    }
    assert!(wide.iter().all(|sample| sample.is_finite()));
}
