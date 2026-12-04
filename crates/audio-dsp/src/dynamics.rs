// SPDX-License-Identifier: GPL-3.0-or-later

//! Feed-forward dynamics processing with channel-linked gain.

use crate::{
    DspError, Result, finite_f32, flush_small, validate_channels, validate_io, validate_sample_rate,
};

const MIN_TIME_SECONDS: f64 = 1.0e-5;
const MAX_TIME_SECONDS: f64 = 10.0;
const MIN_LEVEL_DB: f64 = -120.0;
const MAX_RATIO: f64 = 100.0;
const MAX_KNEE_DB: f64 = 24.0;
const MAX_MAKEUP_DB: f64 = 60.0;
const MINIMUM_ENVELOPE: f64 = 1.0e-12;

/// Configuration of a feed-forward compressor.
///
/// Times use the one-pole time-constant convention
/// `coefficient = exp(-1 / (seconds * sample_rate))`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompressorParameters {
    /// Processing sample rate in hertz.
    pub sample_rate: u32,
    /// Number of interleaved channels. Gain is linked across every channel.
    pub channels: usize,
    /// Compression threshold in decibels relative to full scale.
    pub threshold_db: f64,
    /// Input/output ratio above the threshold. One disables compression.
    pub ratio: f64,
    /// Attack time constant in seconds.
    pub attack_seconds: f64,
    /// Release time constant in seconds.
    pub release_seconds: f64,
    /// Soft-knee width in decibels. Zero selects a hard knee.
    pub knee_db: f64,
    /// Constant makeup gain in decibels.
    pub makeup_gain_db: f64,
}

impl Default for CompressorParameters {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            threshold_db: -20.0,
            ratio: 4.0,
            attack_seconds: 0.005,
            release_seconds: 0.050,
            knee_db: 0.0,
            makeup_gain_db: 0.0,
        }
    }
}

/// A channel-linked feed-forward compressor with a peak detector.
///
/// This is an original utility implementation of publicly documented dynamic
/// range compression mathematics. It does not model a specific hardware or
/// proprietary software compressor.
pub struct Compressor {
    parameters: CompressorParameters,
    attack_coefficient: f64,
    release_coefficient: f64,
    envelope: f64,
}

impl Compressor {
    /// Builds a compressor after validating all parameters.
    pub fn new(parameters: CompressorParameters) -> Result<Self> {
        validate_sample_rate(parameters.sample_rate)?;
        validate_channels(parameters.channels)?;
        if !parameters.threshold_db.is_finite()
            || !(MIN_LEVEL_DB..=0.0).contains(&parameters.threshold_db)
        {
            return Err(DspError::InvalidGain);
        }
        if !parameters.ratio.is_finite() || !(1.0..=MAX_RATIO).contains(&parameters.ratio) {
            return Err(DspError::InvalidRatio);
        }
        if !valid_time(parameters.attack_seconds) || !valid_time(parameters.release_seconds) {
            return Err(DspError::InvalidTime);
        }
        if !parameters.knee_db.is_finite() || !(0.0..=MAX_KNEE_DB).contains(&parameters.knee_db) {
            return Err(DspError::InvalidGain);
        }
        if !parameters.makeup_gain_db.is_finite() || parameters.makeup_gain_db.abs() > MAX_MAKEUP_DB
        {
            return Err(DspError::InvalidGain);
        }
        let rate = f64::from(parameters.sample_rate);
        Ok(Self {
            parameters,
            attack_coefficient: (-1.0 / (parameters.attack_seconds * rate)).exp(),
            release_coefficient: (-1.0 / (parameters.release_seconds * rate)).exp(),
            envelope: 0.0,
        })
    }

    /// Returns the compressor parameters.
    pub fn parameters(&self) -> CompressorParameters {
        self.parameters
    }

    /// Returns the current channel-linked detector envelope as a linear peak.
    pub fn envelope(&self) -> f64 {
        self.envelope
    }

    /// Clears the detector envelope.
    pub fn reset(&mut self) {
        self.envelope = 0.0;
    }

    /// Computes the static gain reduction in decibels for a finite input
    /// level in decibels relative to full scale.
    pub fn gain_reduction_db(&self, level_db: f64) -> Result<f64> {
        if !level_db.is_finite() {
            return Err(DspError::InvalidGain);
        }
        let threshold = self.parameters.threshold_db;
        let ratio = self.parameters.ratio;
        let slope = 1.0 - 1.0 / ratio;
        let knee = self.parameters.knee_db;
        let reduction = if knee == 0.0 {
            if level_db > threshold {
                slope * (level_db - threshold)
            } else {
                0.0
            }
        } else if (level_db - threshold).abs() <= knee / 2.0 {
            let above_lower_edge = level_db - threshold + knee / 2.0;
            slope * above_lower_edge * above_lower_edge / (2.0 * knee)
        } else if level_db > threshold {
            slope * (level_db - threshold)
        } else {
            0.0
        };
        Ok(reduction)
    }

    /// Processes complete interleaved frames from `input` into `output`.
    /// No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.parameters.channels)?;
        for frame in 0..frames {
            let start = frame * self.parameters.channels;
            let end = start + self.parameters.channels;
            let peak = input[start..end]
                .iter()
                .fold(0.0f64, |peak, sample| peak.max(f64::from(sample.abs())));
            let coefficient = if peak > self.envelope {
                self.attack_coefficient
            } else {
                self.release_coefficient
            };
            self.envelope = flush_small(coefficient * self.envelope + (1.0 - coefficient) * peak);
            let level_db = 20.0 * self.envelope.max(MINIMUM_ENVELOPE).log10();
            let reduction = self
                .gain_reduction_db(level_db)
                .expect("a finite envelope produces a finite level");
            let gain = 10.0f64.powf((self.parameters.makeup_gain_db - reduction) / 20.0);
            for channel in 0..self.parameters.channels {
                let index = start + channel;
                output[index] = finite_f32(f64::from(input[index]) * gain);
            }
        }
        Ok(())
    }
}

/// A zero-lookahead channel-linked safety limiter.
///
/// Gain reduction is instantaneous when a frame would exceed the ceiling and
/// returns toward unity with the configured release constant. The output is
/// also hard-saturated at the ceiling so a finite input never produces an
/// output magnitude above it. Because there is no lookahead, transients are
/// attenuated at the frame on which they arrive rather than anticipated.
pub struct Limiter {
    channels: usize,
    ceiling: f64,
    release_coefficient: f64,
    gain: f64,
}

impl Limiter {
    /// Builds a limiter. `ceiling_db` is relative to full scale and must be
    /// in `-60..=0`; `release_seconds` uses the same time-constant convention
    /// as the compressor.
    pub fn new(
        sample_rate: u32,
        channels: usize,
        ceiling_db: f64,
        release_seconds: f64,
    ) -> Result<Self> {
        validate_sample_rate(sample_rate)?;
        validate_channels(channels)?;
        if !ceiling_db.is_finite() || !(-60.0..=0.0).contains(&ceiling_db) {
            return Err(DspError::InvalidGain);
        }
        if !valid_time(release_seconds) {
            return Err(DspError::InvalidTime);
        }
        Ok(Self {
            channels,
            ceiling: 10.0f64.powf(ceiling_db / 20.0),
            release_coefficient: (-1.0 / (release_seconds * f64::from(sample_rate))).exp(),
            gain: 1.0,
        })
    }

    /// Returns the linear ceiling.
    pub fn ceiling(&self) -> f64 {
        self.ceiling
    }

    /// Returns the current channel-linked linear gain.
    pub fn gain(&self) -> f64 {
        self.gain
    }

    /// Restores unity gain. Existing audio history is not stored by this
    /// zero-lookahead limiter.
    pub fn reset(&mut self) {
        self.gain = 1.0;
    }

    /// Processes complete interleaved frames from `input` into `output`.
    /// No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.channels)?;
        for frame in 0..frames {
            let start = frame * self.channels;
            let end = start + self.channels;
            let peak = input[start..end]
                .iter()
                .fold(0.0f64, |peak, sample| peak.max(f64::from(sample.abs())));
            let required = if peak > self.ceiling && peak > 0.0 {
                self.ceiling / peak
            } else {
                1.0
            };
            if required < self.gain {
                self.gain = required;
            } else {
                self.gain = self.release_coefficient * self.gain
                    + (1.0 - self.release_coefficient) * required;
            }
            for channel in 0..self.channels {
                let index = start + channel;
                let scaled = f64::from(input[index]) * self.gain;
                output[index] = finite_f32(scaled.clamp(-self.ceiling, self.ceiling));
            }
        }
        Ok(())
    }
}

fn valid_time(seconds: f64) -> bool {
    seconds.is_finite() && (MIN_TIME_SECONDS..=MAX_TIME_SECONDS).contains(&seconds)
}
