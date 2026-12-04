// SPDX-License-Identifier: GPL-3.0-or-later

//! Biquad filters using the public Audio EQ Cookbook bilinear-transform
//! coefficient formulae.

use crate::{
    DspError, Result, finite_f32, stable_f64, validate_channels, validate_io, validate_sample_rate,
};

const MIN_Q: f64 = 0.001;
const MAX_Q: f64 = 1_000.0;
const MAX_PEAK_GAIN_DB: f64 = 60.0;

/// Normalized coefficients of a Direct Form I biquad.
///
/// The transfer function is
/// `(b0 + b1 z^-1 + b2 z^-2) / (1 + a1 z^-1 + a2 z^-2)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadCoefficients {
    /// Feed-forward coefficient of the current input sample.
    pub b0: f64,
    /// Feed-forward coefficient of the previous input sample.
    pub b1: f64,
    /// Feed-forward coefficient of the input sample two steps back.
    pub b2: f64,
    /// Feedback coefficient of the previous output sample.
    pub a1: f64,
    /// Feedback coefficient of the output sample two steps back.
    pub a2: f64,
}

#[derive(Clone, Copy, Default)]
struct State {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

/// A multichannel biquad filter with independent state per channel.
///
/// The implementation evaluates the normalized Direct Form I difference
/// equation in `f64` and emits finite `f32` samples. Parameter validation is
/// deliberately bounded; these utilities are not a claim of compatibility
/// with a proprietary effect parameter range.
pub struct Biquad {
    coefficients: BiquadCoefficients,
    states: Vec<State>,
    channels: usize,
}

impl Biquad {
    /// Builds a low-pass filter.
    pub fn low_pass(
        sample_rate: u32,
        frequency: f64,
        quality: f64,
        channels: usize,
    ) -> Result<Self> {
        Self::new(
            sample_rate,
            frequency,
            quality,
            0.0,
            channels,
            Kind::LowPass,
        )
    }

    /// Builds a high-pass filter.
    pub fn high_pass(
        sample_rate: u32,
        frequency: f64,
        quality: f64,
        channels: usize,
    ) -> Result<Self> {
        Self::new(
            sample_rate,
            frequency,
            quality,
            0.0,
            channels,
            Kind::HighPass,
        )
    }

    /// Builds a constant-0 dB-peak band-pass filter.
    pub fn band_pass(
        sample_rate: u32,
        frequency: f64,
        quality: f64,
        channels: usize,
    ) -> Result<Self> {
        Self::new(
            sample_rate,
            frequency,
            quality,
            0.0,
            channels,
            Kind::BandPass,
        )
    }

    /// Builds a notch filter.
    pub fn notch(sample_rate: u32, frequency: f64, quality: f64, channels: usize) -> Result<Self> {
        Self::new(sample_rate, frequency, quality, 0.0, channels, Kind::Notch)
    }

    /// Builds a parametric peaking filter with gain in decibels.
    pub fn peaking(
        sample_rate: u32,
        frequency: f64,
        quality: f64,
        gain_db: f64,
        channels: usize,
    ) -> Result<Self> {
        if !gain_db.is_finite() || gain_db.abs() > MAX_PEAK_GAIN_DB {
            return Err(DspError::InvalidGain);
        }
        Self::new(
            sample_rate,
            frequency,
            quality,
            gain_db,
            channels,
            Kind::Peaking,
        )
    }

    fn new(
        sample_rate: u32,
        frequency: f64,
        quality: f64,
        gain_db: f64,
        channels: usize,
        kind: Kind,
    ) -> Result<Self> {
        validate_sample_rate(sample_rate)?;
        validate_channels(channels)?;
        if !frequency.is_finite() || frequency <= 0.0 || frequency >= f64::from(sample_rate) / 2.0 {
            return Err(DspError::InvalidFrequency);
        }
        if !quality.is_finite() || !(MIN_Q..=MAX_Q).contains(&quality) {
            return Err(DspError::InvalidQuality);
        }
        let coefficients = coefficients(sample_rate, frequency, quality, gain_db, kind);
        Ok(Self {
            coefficients,
            states: vec![State::default(); channels],
            channels,
        })
    }

    /// Returns the normalized coefficients in use.
    pub fn coefficients(&self) -> BiquadCoefficients {
        self.coefficients
    }

    /// Returns the number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Clears every channel's input and output history.
    pub fn reset(&mut self) {
        self.states.fill(State::default());
    }

    /// Processes complete interleaved frames from `input` into `output`.
    ///
    /// Either buffer may be empty. No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.channels)?;
        for frame in 0..frames {
            for channel in 0..self.channels {
                let index = frame * self.channels + channel;
                output[index] = self.process_sample(channel, input[index]);
            }
        }
        Ok(())
    }

    /// Processes complete interleaved frames in place.
    ///
    /// No allocation occurs in this method.
    pub fn process_in_place(&mut self, samples: &mut [f32]) -> Result<()> {
        if !samples.len().is_multiple_of(self.channels)
            || samples.len() / self.channels > crate::MAX_PROCESS_FRAMES
        {
            return Err(DspError::InvalidBuffer);
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(DspError::NonFiniteInput);
        }
        for frame in 0..samples.len() / self.channels {
            for channel in 0..self.channels {
                let index = frame * self.channels + channel;
                let sample = samples[index];
                samples[index] = self.process_sample(channel, sample);
            }
        }
        Ok(())
    }

    fn process_sample(&mut self, channel: usize, input: f32) -> f32 {
        let state = &mut self.states[channel];
        let x = f64::from(input);
        let y = self.coefficients.b0 * x
            + self.coefficients.b1 * state.x1
            + self.coefficients.b2 * state.x2
            - self.coefficients.a1 * state.y1
            - self.coefficients.a2 * state.y2;
        state.x2 = stable_f64(state.x1);
        state.x1 = stable_f64(x);
        state.y2 = stable_f64(state.y1);
        state.y1 = stable_f64(y);
        finite_f32(y)
    }
}

#[derive(Clone, Copy)]
enum Kind {
    LowPass,
    HighPass,
    BandPass,
    Notch,
    Peaking,
}

fn coefficients(
    sample_rate: u32,
    frequency: f64,
    quality: f64,
    gain_db: f64,
    kind: Kind,
) -> BiquadCoefficients {
    let omega = 2.0 * std::f64::consts::PI * frequency / f64::from(sample_rate);
    let (sin, cos) = omega.sin_cos();
    let alpha = sin / (2.0 * quality);
    let (b0, b1, b2, a0, a2) = match kind {
        Kind::LowPass => (
            (1.0 - cos) / 2.0,
            1.0 - cos,
            (1.0 - cos) / 2.0,
            1.0 + alpha,
            1.0 - alpha,
        ),
        Kind::HighPass => (
            (1.0 + cos) / 2.0,
            -(1.0 + cos),
            (1.0 + cos) / 2.0,
            1.0 + alpha,
            1.0 - alpha,
        ),
        Kind::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, 1.0 - alpha),
        Kind::Notch => (1.0, -2.0 * cos, 1.0, 1.0 + alpha, 1.0 - alpha),
        Kind::Peaking => {
            let amplitude = 10.0f64.powf(gain_db / 40.0);
            (
                1.0 + alpha * amplitude,
                -2.0 * cos,
                1.0 - alpha * amplitude,
                1.0 + alpha / amplitude,
                1.0 - alpha / amplitude,
            )
        }
    };
    BiquadCoefficients {
        b0: b0 / a0,
        b1: b1 / a0,
        b2: b2 / a0,
        a1: -2.0 * cos / a0,
        a2: a2 / a0,
    }
}
