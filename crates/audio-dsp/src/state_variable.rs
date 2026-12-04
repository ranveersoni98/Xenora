// SPDX-License-Identifier: GPL-3.0-or-later

//! Digital state-variable filter recurrence used by XAudio2's public filter
//! contract.

use crate::{
    DspError, MAX_PROCESS_FRAMES, Result, finite_f32, stable_f64, validate_channels, validate_io,
};

/// Output selection of a digital state-variable filter.
///
/// The numeric values match the first four entries of the public
/// `XAUDIO2_FILTER_TYPE` enumeration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateVariableFilterType {
    /// Select the low-pass state.
    LowPass = 0,
    /// Select the band-pass state.
    BandPass = 1,
    /// Select the high-pass state.
    HighPass = 2,
    /// Select the sum of the low-pass and high-pass states.
    Notch = 3,
}

/// A multichannel digital state-variable filter.
///
/// The recurrence is the publicly documented XAudio2 relationship, ordered
/// for direct evaluation as
///
/// ```text
/// low[n]  = low[n-1] + frequency * band[n-1]
/// high[n] = x[n] - low[n] - one_over_q * band[n-1]
/// band[n] = band[n-1] + frequency * high[n]
/// notch[n] = low[n] + high[n]
/// ```
///
/// `frequency` is the already-normalized public filter coefficient
/// `2 * sin(pi * cutoff / sample_rate)`, bounded to `0..=1`; it is not a
/// cutoff in hertz. `one_over_q` is bounded to the public `(0, 1.5]` range.
/// The implementation evaluates in `f64`, keeps independent state per channel
/// and allocates only at construction.
#[derive(Clone)]
pub struct StateVariableFilter {
    filter_type: StateVariableFilterType,
    frequency: f64,
    one_over_q: f64,
    channels: usize,
    states: Vec<State>,
}

#[derive(Clone, Copy, Default)]
struct State {
    low: f64,
    band: f64,
}

impl StateVariableFilter {
    /// Builds a filter with zeroed state.
    pub fn new(
        filter_type: StateVariableFilterType,
        frequency: f64,
        one_over_q: f64,
        channels: usize,
    ) -> Result<Self> {
        validate_channels(channels)?;
        validate_parameters(frequency, one_over_q)?;
        Ok(Self {
            filter_type,
            frequency,
            one_over_q,
            channels,
            states: vec![State::default(); channels],
        })
    }

    /// Returns the selected output type.
    pub fn filter_type(&self) -> StateVariableFilterType {
        self.filter_type
    }

    /// Returns the normalized frequency coefficient.
    pub fn frequency(&self) -> f64 {
        self.frequency
    }

    /// Returns the reciprocal quality factor.
    pub fn one_over_q(&self) -> f64 {
        self.one_over_q
    }

    /// Returns the interleaved channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Changes parameters without clearing the filter state. This mirrors a
    /// live coefficient update: already accumulated low and band state remains
    /// part of the causal output.
    pub fn set_parameters(
        &mut self,
        filter_type: StateVariableFilterType,
        frequency: f64,
        one_over_q: f64,
    ) -> Result<()> {
        validate_parameters(frequency, one_over_q)?;
        self.filter_type = filter_type;
        self.frequency = frequency;
        self.one_over_q = one_over_q;
        Ok(())
    }

    /// Clears every channel's low-pass and band-pass state.
    pub fn reset(&mut self) {
        self.states.fill(State::default());
    }

    /// Processes complete interleaved `f32` frames from `input` into `output`.
    /// No allocation occurs in this method.
    pub fn process_interleaved(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        let frames = validate_io(input, output, self.channels)?;
        for frame in 0..frames {
            for channel in 0..self.channels {
                let index = frame * self.channels + channel;
                output[index] = finite_f32(self.process(channel, f64::from(input[index])));
            }
        }
        Ok(())
    }

    /// Processes complete interleaved `f32` frames in place.
    /// No allocation occurs in this method.
    pub fn process_in_place(&mut self, samples: &mut [f32]) -> Result<()> {
        validate_len(samples.len(), self.channels)?;
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(DspError::NonFiniteInput);
        }
        for frame in 0..samples.len() / self.channels {
            for channel in 0..self.channels {
                let index = frame * self.channels + channel;
                let input = f64::from(samples[index]);
                samples[index] = finite_f32(self.process(channel, input));
            }
        }
        Ok(())
    }

    /// Processes complete interleaved `f64` frames in place. This entry point
    /// serves mixer buses that already accumulate in double precision.
    /// No allocation occurs in this method.
    pub fn process_in_place_f64(&mut self, samples: &mut [f64]) -> Result<()> {
        validate_len(samples.len(), self.channels)?;
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(DspError::NonFiniteInput);
        }
        for frame in 0..samples.len() / self.channels {
            for channel in 0..self.channels {
                let index = frame * self.channels + channel;
                let input = samples[index];
                samples[index] = stable_f64(self.process(channel, input));
            }
        }
        Ok(())
    }

    fn process(&mut self, channel: usize, input: f64) -> f64 {
        let state = &mut self.states[channel];
        let low = state.low + self.frequency * state.band;
        let high = input - low - self.one_over_q * state.band;
        let band = state.band + self.frequency * high;
        state.low = stable_f64(low);
        state.band = stable_f64(band);
        stable_f64(match self.filter_type {
            StateVariableFilterType::LowPass => low,
            StateVariableFilterType::BandPass => band,
            StateVariableFilterType::HighPass => high,
            StateVariableFilterType::Notch => low + high,
        })
    }
}

fn validate_parameters(frequency: f64, one_over_q: f64) -> Result<()> {
    if !frequency.is_finite() || !(0.0..=1.0).contains(&frequency) {
        return Err(DspError::InvalidFrequency);
    }
    if !one_over_q.is_finite() || one_over_q <= 0.0 || one_over_q > 1.5 {
        return Err(DspError::InvalidQuality);
    }
    Ok(())
}

fn validate_len(len: usize, channels: usize) -> Result<()> {
    if !len.is_multiple_of(channels) || len / channels > MAX_PROCESS_FRAMES {
        Err(DspError::InvalidBuffer)
    } else {
        Ok(())
    }
}
