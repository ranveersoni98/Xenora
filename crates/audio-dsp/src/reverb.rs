// SPDX-License-Identifier: GPL-3.0-or-later

//! Original Schroeder-style environmental reverberation.

use crate::{
    DspError, Result, finite_f32, flush_small, validate_channels, validate_io, validate_sample_rate,
};

const MIN_DECAY_SECONDS: f64 = 0.05;
const MAX_DECAY_SECONDS: f64 = 20.0;
const ALLPASS_GAIN: f64 = 0.5;
const COMB_BASE_48K: [usize; 4] = [1_559, 1_787, 1_997, 2_141];
const ALLPASS_BASE_48K: [usize; 2] = [347, 521];

/// Configuration of the environmental reverb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReverbParameters {
    /// Processing sample rate in hertz.
    pub sample_rate: u32,
    /// Number of interleaved channels. Each channel has independent delays.
    pub channels: usize,
    /// Approximate 60 dB feedback-comb decay time in seconds.
    pub decay_seconds: f64,
    /// Wet/dry crossfade in `0..=1`.
    pub wet: f64,
}

impl Default for ReverbParameters {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            decay_seconds: 1.2,
            wet: 0.25,
        }
    }
}

/// A bounded Schroeder-style reverb.
///
/// Four normalized feedback comb filters run in parallel per channel and two
/// Schroeder allpass diffusers run in series after their sum. Delay lengths
/// scale with sample rate and receive a small channel-dependent offset for
/// stereo decorrelation. This is an original environmental-effect utility,
/// not a model of a proprietary XAudio2 or Xbox reverb.
pub struct Reverb {
    parameters: ReverbParameters,
    combs: Vec<Vec<FeedbackComb>>,
    allpasses: Vec<Vec<Allpass>>,
}

impl Reverb {
    /// Builds a reverb and preallocates all delay storage.
    pub fn new(parameters: ReverbParameters) -> Result<Self> {
        validate_sample_rate(parameters.sample_rate)?;
        validate_channels(parameters.channels)?;
        if !parameters.decay_seconds.is_finite()
            || !(MIN_DECAY_SECONDS..=MAX_DECAY_SECONDS).contains(&parameters.decay_seconds)
        {
            return Err(DspError::InvalidTime);
        }
        if !parameters.wet.is_finite() || !(0.0..=1.0).contains(&parameters.wet) {
            return Err(DspError::InvalidGain);
        }
        let scale = f64::from(parameters.sample_rate) / 48_000.0;
        let mut combs = Vec::with_capacity(parameters.channels);
        let mut allpasses = Vec::with_capacity(parameters.channels);
        for channel in 0..parameters.channels {
            let offset = 13 * channel;
            combs.push(
                COMB_BASE_48K
                    .into_iter()
                    .map(|base| {
                        let delay = scaled_delay(base, scale) + offset;
                        FeedbackComb::new(delay, parameters.decay_seconds, parameters.sample_rate)
                    })
                    .collect(),
            );
            allpasses.push(
                ALLPASS_BASE_48K
                    .into_iter()
                    .map(|base| Allpass::new(scaled_delay(base, scale) + offset, ALLPASS_GAIN))
                    .collect(),
            );
        }
        Ok(Self {
            parameters,
            combs,
            allpasses,
        })
    }

    /// Returns the parameters in use.
    pub fn parameters(&self) -> ReverbParameters {
        self.parameters
    }

    /// Clears every feedback and diffusion delay line.
    pub fn reset(&mut self) {
        for channel in &mut self.combs {
            for comb in channel {
                comb.reset();
            }
        }
        for channel in &mut self.allpasses {
            for allpass in channel {
                allpass.reset();
            }
        }
    }

    /// Processes complete interleaved frames from `input` into `output`.
    /// No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.parameters.channels)?;
        for frame in 0..frames {
            for channel in 0..self.parameters.channels {
                let index = frame * self.parameters.channels + channel;
                let dry = f64::from(input[index]);
                let mut wet = 0.0;
                for comb in &mut self.combs[channel] {
                    wet += comb.process(dry);
                }
                for allpass in &mut self.allpasses[channel] {
                    wet = allpass.process(wet);
                }
                let mix = (1.0 - self.parameters.wet) * dry + self.parameters.wet * wet;
                output[index] = finite_f32(mix);
            }
        }
        Ok(())
    }
}

fn scaled_delay(base: usize, scale: f64) -> usize {
    ((base as f64) * scale).round().max(8.0) as usize
}

struct FeedbackComb {
    buffer: Vec<f64>,
    write: usize,
    feedback: f64,
    normalization: f64,
}

impl FeedbackComb {
    fn new(delay: usize, decay_seconds: f64, sample_rate: u32) -> Self {
        let delay_seconds = delay as f64 / f64::from(sample_rate);
        let feedback = 10.0f64.powf(-3.0 * delay_seconds / decay_seconds);
        Self {
            buffer: vec![0.0; delay],
            write: 0,
            feedback,
            normalization: 1.0 - feedback,
        }
    }

    fn process(&mut self, input: f64) -> f64 {
        let delayed = self.buffer[self.write];
        self.buffer[self.write] = flush_small(input + self.feedback * delayed);
        self.write = (self.write + 1) % self.buffer.len();
        flush_small(self.normalization * delayed / COMB_BASE_48K.len() as f64)
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write = 0;
    }
}

struct Allpass {
    buffer: Vec<f64>,
    write: usize,
    gain: f64,
}

impl Allpass {
    fn new(delay: usize, gain: f64) -> Self {
        Self {
            buffer: vec![0.0; delay],
            write: 0,
            gain,
        }
    }

    fn process(&mut self, input: f64) -> f64 {
        let delayed = self.buffer[self.write];
        let output = flush_small(delayed - self.gain * input);
        self.buffer[self.write] = flush_small(input + self.gain * delayed);
        self.write = (self.write + 1) % self.buffer.len();
        output
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write = 0;
    }
}
