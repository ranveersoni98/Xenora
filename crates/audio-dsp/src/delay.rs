// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded fractional delay with feedback and wet/dry mixing.

use crate::{
    DspError, Result, finite_f32, flush_small, validate_channels, validate_io, validate_sample_rate,
};

const MAX_DELAY_SECONDS: f64 = 5.0;
const MAX_FEEDBACK: f64 = 0.999_999;

/// A multichannel fractional delay line.
///
/// The delay uses linear interpolation between adjacent stored frames. Each
/// channel has independent state, feedback is bounded inside the stability
/// region, and all storage is allocated at construction.
pub struct Delay {
    channels: usize,
    capacity_frames: usize,
    delay_frames: f64,
    feedback: f64,
    wet: f64,
    buffer: Vec<f64>,
    write_frame: usize,
}

impl Delay {
    /// Builds a delay. `delay_seconds` and `max_delay_seconds` must be
    /// positive and at most five seconds, and the delay may not exceed the
    /// allocated maximum. `wet` selects the wet/dry crossfade in `0..=1`.
    pub fn new(
        sample_rate: u32,
        channels: usize,
        delay_seconds: f64,
        max_delay_seconds: f64,
        feedback: f64,
        wet: f64,
    ) -> Result<Self> {
        validate_sample_rate(sample_rate)?;
        validate_channels(channels)?;
        if !delay_seconds.is_finite()
            || !max_delay_seconds.is_finite()
            || delay_seconds <= 0.0
            || max_delay_seconds < delay_seconds
            || max_delay_seconds > MAX_DELAY_SECONDS
        {
            return Err(DspError::InvalidTime);
        }
        if !feedback.is_finite() || feedback.abs() > MAX_FEEDBACK {
            return Err(DspError::InvalidGain);
        }
        if !wet.is_finite() || !(0.0..=1.0).contains(&wet) {
            return Err(DspError::InvalidGain);
        }
        let delay_frames = delay_seconds * f64::from(sample_rate);
        if delay_frames < 1.0 {
            return Err(DspError::InvalidTime);
        }
        let capacity_frames = (max_delay_seconds * f64::from(sample_rate)).ceil() as usize + 2;
        Ok(Self {
            channels,
            capacity_frames,
            delay_frames,
            feedback,
            wet,
            buffer: vec![0.0; capacity_frames * channels],
            write_frame: 0,
        })
    }

    /// Returns the configured delay in frames.
    pub fn delay_frames(&self) -> f64 {
        self.delay_frames
    }

    /// Clears the delay line and feedback history.
    pub fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_frame = 0;
    }

    /// Processes complete interleaved frames from `input` into `output`.
    /// No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.channels)?;
        let whole = self.delay_frames.floor() as usize;
        let fraction = self.delay_frames - whole as f64;
        for frame in 0..frames {
            for channel in 0..self.channels {
                let input_index = frame * self.channels + channel;
                let near = self.read(whole, channel);
                let far = self.read(whole + 1, channel);
                let delayed = flush_small((1.0 - fraction) * near + fraction * far);
                let dry = f64::from(input[input_index]);
                let written = flush_small(dry + self.feedback * delayed);
                let write_index = self.write_frame * self.channels + channel;
                self.buffer[write_index] = written;
                output[input_index] = finite_f32((1.0 - self.wet) * dry + self.wet * delayed);
            }
            self.write_frame = (self.write_frame + 1) % self.capacity_frames;
        }
        Ok(())
    }

    fn read(&self, age_frames: usize, channel: usize) -> f64 {
        let index = (self.write_frame + self.capacity_frames - (age_frames % self.capacity_frames))
            % self.capacity_frames;
        self.buffer[index * self.channels + channel]
    }
}
