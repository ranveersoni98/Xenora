// SPDX-License-Identifier: GPL-3.0-or-later

//! Original bounded audio DSP utilities.
//!
//! The crate provides native filter, dynamics, delay, environmental-reverb and
//! band-limited resampling building blocks with validated interleaved PCM.
//! These are Xenora utilities only: they do not implement or claim XAudio2's
//! proprietary effect interfaces, Xbox DSP behavior or commercial-game audio
//! compatibility.
//!
//! Public algorithm references:
//!
//! - Robert Bristow-Johnson, [Audio EQ Cookbook](https://webaudio.github.io/Audio-EQ-Cookbook/audio-eq-cookbook.html)
//!   for the independent biquad utilities.
//! - Microsoft Learn, [`XAUDIO2_FILTER_PARAMETERS`](https://learn.microsoft.com/en-us/windows/win32/api/xaudio2/ns-xaudio2-xaudio2_filter_parameters)
//!   for the public state-variable filter coefficient domain and recurrence.
//! - Giannoulis, Massberg and Reiss, [Digital Dynamic Range Compressor Design](https://joshreiss.github.io/documents/2012/GiannoulisMassbergReiss-dynamicrangecompression-JAES2012.pdf)
//!   for feed-forward detection, attack/release one-pole smoothing and static
//!   compression mathematics.
//! - Julius O. Smith, [Schroeder Reverberators](https://ccrma.stanford.edu/~jos/pasp/Schroeder_Reverberators.html)
//!   for the parallel-comb and series-allpass environmental-reverb structure.
//! - Julius O. Smith, [Windowed Sinc Interpolation](https://ccrma.stanford.edu/~jos/smithbook/Windowed_Sinc_Interpolation.html)
//!   for the public band-limited interpolation theory used by the original
//!   streaming resampler implementation.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod biquad;
mod delay;
mod dynamics;
mod resample;
mod reverb;
mod state_variable;

pub use biquad::{Biquad, BiquadCoefficients};
pub use delay::Delay;
pub use dynamics::{Compressor, CompressorParameters, Limiter};
pub use resample::{Resampler, ResamplerProcessOutcome, ResamplerQuality};
pub use reverb::{Reverb, ReverbParameters};
pub use state_variable::{StateVariableFilter, StateVariableFilterType};

use std::fmt;

/// Minimum sample rate accepted by the DSP utilities.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum sample rate accepted by the DSP utilities.
pub const MAX_SAMPLE_RATE: u32 = 384_000;
/// Maximum interleaved channel count accepted by the DSP utilities.
pub const MAX_CHANNELS: usize = 8;
/// State magnitudes below this threshold are flushed to zero to avoid
/// denormal-heavy feedback tails.
pub const DENORMAL_THRESHOLD: f64 = 1.0e-20;

/// Error reported by DSP configuration or processing validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DspError {
    /// The sample rate is outside the supported bounded range.
    InvalidSampleRate,
    /// The channel count is zero or above the supported bound.
    InvalidChannelCount,
    /// A frequency is not finite, positive and below Nyquist.
    InvalidFrequency,
    /// A quality factor or bandwidth is outside the supported range.
    InvalidQuality,
    /// A gain, level, mix or feedback value is outside the supported range.
    InvalidGain,
    /// A time constant, delay or decay duration is outside the supported range.
    InvalidTime,
    /// A compression or sample-rate-conversion ratio is outside the supported range.
    InvalidRatio,
    /// An input or output slice is not a whole number of interleaved frames,
    /// or the input and output lengths differ.
    InvalidBuffer,
    /// An input sample is NaN or infinite.
    NonFiniteInput,
    /// A streaming operation violates the object state, such as submitting
    /// additional input after the stream was finalized.
    InvalidStreamState,
}

impl fmt::Display for DspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => f.write_str("sample rate is outside the supported range"),
            Self::InvalidChannelCount => {
                f.write_str("channel count is outside the supported range")
            }
            Self::InvalidFrequency => {
                f.write_str("frequency must be finite, positive and below Nyquist")
            }
            Self::InvalidQuality => f.write_str("quality factor is outside the supported range"),
            Self::InvalidGain => f.write_str("gain or feedback is outside the supported range"),
            Self::InvalidTime => f.write_str("time value is outside the supported range"),
            Self::InvalidRatio => {
                f.write_str("compression or conversion ratio is outside the supported range")
            }
            Self::InvalidBuffer => {
                f.write_str("audio buffers must have matching whole interleaved frames")
            }
            Self::NonFiniteInput => f.write_str("audio input samples must be finite"),
            Self::InvalidStreamState => {
                f.write_str("streaming operation violates the object state")
            }
        }
    }
}

impl std::error::Error for DspError {}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, DspError>;

fn validate_sample_rate(sample_rate: u32) -> Result<()> {
    if (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        Ok(())
    } else {
        Err(DspError::InvalidSampleRate)
    }
}

fn validate_channels(channels: usize) -> Result<()> {
    if (1..=MAX_CHANNELS).contains(&channels) {
        Ok(())
    } else {
        Err(DspError::InvalidChannelCount)
    }
}

fn validate_io<'a>(input: &'a [f32], output: &'a [f32], channels: usize) -> Result<usize> {
    if input.len() != output.len()
        || !input.len().is_multiple_of(channels)
        || input.len() / channels > MAX_PROCESS_FRAMES
    {
        return Err(DspError::InvalidBuffer);
    }
    if input.iter().any(|sample| !sample.is_finite()) {
        return Err(DspError::NonFiniteInput);
    }
    Ok(input.len() / channels)
}

/// Maximum frames accepted by one processing call. This keeps validation and
/// worst-case scheduling cost bounded.
pub const MAX_PROCESS_FRAMES: usize = 65_536;

fn flush_small(value: f64) -> f64 {
    if value.abs() < DENORMAL_THRESHOLD {
        0.0
    } else {
        value
    }
}

fn stable_f64(value: f64) -> f64 {
    if value.is_finite() {
        flush_small(value)
    } else {
        0.0
    }
}

fn finite_f32(value: f64) -> f32 {
    if value.is_nan() {
        return 0.0;
    }
    flush_small(value).clamp(f64::from(-f32::MAX), f64::from(f32::MAX)) as f32
}
