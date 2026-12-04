// SPDX-License-Identifier: GPL-3.0-or-later

//! Streaming band-limited sample-rate conversion.
//!
//! The implementation uses a finite Blackman-windowed sinc interpolation
//! kernel. For downsampling, the kernel is dilated by the input/output rate
//! ratio so its passband remains below the destination Nyquist frequency.
//! Output times are represented exactly as a rational number of input frames;
//! no floating-point phase accumulator is advanced once per output frame.
//!
//! This is an original Xenora DSP utility informed by the public windowed-sinc
//! interpolation literature. It is not a copy of an external resampler and is
//! not yet integrated with Xenora's separately owned mixer or XAudio2 runtime.

use std::collections::VecDeque;

use crate::{
    DspError, MAX_CHANNELS, MAX_PROCESS_FRAMES, Result, finite_f32, validate_channels,
    validate_sample_rate,
};

const MIN_RATE_RATIO: f64 = 1.0 / 8.0;
const MAX_RATE_RATIO: f64 = 8.0;
const MAX_CACHED_COEFFICIENTS: usize = 262_144;

/// Selects the width and cost of the band-limited interpolation kernel.
///
/// The values count nominal sinc zero crossings on one side of the kernel at
/// a one-to-one rate ratio. Downsampling dilates the kernel in input frames,
/// preserving the same frequency selectivity at the destination rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResamplerQuality {
    /// Sixteen zero crossings on each side of the kernel.
    Balanced,
    /// Thirty-two zero crossings on each side of the kernel.
    High,
    /// Sixty-four zero crossings on each side of the kernel.
    Studio,
}

impl ResamplerQuality {
    fn zero_crossings(self) -> u32 {
        match self {
            Self::Balanced => 16,
            Self::High => 32,
            Self::Studio => 64,
        }
    }
}

/// Accounting for one streaming conversion call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResamplerProcessOutcome {
    /// Number of input frames copied into the resampler. This may be lower
    /// than the number supplied when `output` does not have remaining frame
    /// capacity; the caller can present the unaccepted input again after
    /// draining output.
    pub input_frames: usize,
    /// Number of interleaved output frames written.
    pub output_frames: usize,
    /// True when the input was marked complete and every final output frame
    /// representable by the conversion contract has been emitted.
    pub stream_complete: bool,
}

#[derive(Clone, Debug)]
struct PhaseCoefficients {
    first_offset: i32,
    coefficients: Vec<f64>,
    norm: f64,
}

#[derive(Clone, Debug)]
enum CoefficientStore {
    Direct,
    Cached(Vec<PhaseCoefficients>),
}

/// A multichannel streaming band-limited resampler.
///
/// Input and output are interleaved `f32` PCM. Input must be finite and is
/// validated before any of it is accepted. A call can consume fewer input
/// frames than supplied when the output slice fills; [`ResamplerProcessOutcome`]
/// reports the exact accounting. Marking input complete flushes the filter
/// tail using zero padding outside the stream. Consequently the first and
/// last kernel-width samples include the expected finite-stream edge
/// transient rather than an invented prehistory or future signal.
///
/// For `N` input frames, final output positions are all non-negative integers
/// `m` for which `m * input_rate / output_rate < N`. The exact final output
/// count is therefore `ceil(N * output_rate / input_rate)` under this crate's
/// explicit streaming contract.
///
/// The supported input/output rate ratio is bounded to `1/8..=8`, covering
/// the common 24, 32, 44.1, 48, 88.2 and 96 kHz conversions. Ratios outside
/// that range are rejected rather than silently degrading into an unbounded
/// filter.
pub struct Resampler {
    input_rate: u32,
    output_rate: u32,
    channels: usize,
    quality: ResamplerQuality,
    step_num: u64,
    step_den: u64,
    position_num: u64,
    scale: f64,
    half_width: f64,
    history: VecDeque<[f64; MAX_CHANNELS]>,
    first_index: u64,
    total_input_frames: u64,
    output_frames_produced: u64,
    input_complete: bool,
    coefficients: CoefficientStore,
    coefficient_scratch: Vec<f64>,
}

impl Resampler {
    /// Constructs a streaming resampler and precomputes bounded coefficient
    /// tables when the rational conversion has a practical number of phases.
    pub fn new(
        input_rate: u32,
        output_rate: u32,
        quality: ResamplerQuality,
        channels: usize,
    ) -> Result<Self> {
        validate_sample_rate(input_rate)?;
        validate_sample_rate(output_rate)?;
        validate_channels(channels)?;
        let ratio = f64::from(input_rate) / f64::from(output_rate);
        if !(MIN_RATE_RATIO..=MAX_RATE_RATIO).contains(&ratio) {
            return Err(DspError::InvalidRatio);
        }

        let divisor = gcd(u64::from(input_rate), u64::from(output_rate));
        let step_num = u64::from(input_rate) / divisor;
        let step_den = u64::from(output_rate) / divisor;
        let scale = (f64::from(output_rate) / f64::from(input_rate)).min(1.0);
        let half_width = f64::from(quality.zero_crossings()) / scale;
        let approximate_coefficients =
            usize::try_from(step_den).ok().map_or(usize::MAX, |phases| {
                phases.saturating_mul((2.0 * half_width).ceil() as usize + 3)
            });
        let coefficients = if approximate_coefficients <= MAX_CACHED_COEFFICIENTS {
            CoefficientStore::Cached(
                (0..step_den)
                    .map(|phase| phase_coefficients(phase, step_den, half_width, scale, quality))
                    .collect(),
            )
        } else {
            CoefficientStore::Direct
        };
        let scratch_capacity = (2.0 * half_width).ceil() as usize + 3;

        Ok(Self {
            input_rate,
            output_rate,
            channels,
            quality,
            step_num,
            step_den,
            position_num: 0,
            scale,
            half_width,
            history: VecDeque::new(),
            first_index: 0,
            total_input_frames: 0,
            output_frames_produced: 0,
            input_complete: false,
            coefficients,
            coefficient_scratch: Vec::with_capacity(scratch_capacity),
        })
    }

    /// Returns the input sample rate in hertz.
    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    /// Returns the output sample rate in hertz.
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Returns the number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Returns the configured kernel quality.
    pub fn quality(&self) -> ResamplerQuality {
        self.quality
    }

    /// Returns the causal filter latency expressed in input frames.
    ///
    /// Conversion to output-frame units depends on the configured rate ratio.
    /// This is algorithmic latency only; it does not include buffering in a
    /// mixer, audio device or operating system.
    pub fn latency_input_frames(&self) -> f64 {
        self.half_width
    }

    /// Returns the total number of input frames accepted since construction
    /// or the last reset.
    pub fn input_frames_received(&self) -> u64 {
        self.total_input_frames
    }

    /// Returns the total number of output frames written since construction
    /// or the last reset.
    pub fn output_frames_produced(&self) -> u64 {
        self.output_frames_produced
    }

    /// Clears input history, exact phase state and stream-completion state.
    pub fn reset(&mut self) {
        self.position_num = 0;
        self.history.clear();
        self.first_index = 0;
        self.total_input_frames = 0;
        self.output_frames_produced = 0;
        self.input_complete = false;
    }

    /// Processes interleaved input into interleaved output.
    ///
    /// `input` and `output` must each contain a whole number of frames and at
    /// most [`MAX_PROCESS_FRAMES`] frames. When `end_of_input` is true, the
    /// input is finalized only after every supplied input frame has been
    /// accepted. If output space runs out first, finalize the stream by
    /// repeating the unaccepted suffix together with `end_of_input` after
    /// draining output. Calling with an empty input and `end_of_input` set is
    /// the normal way to drain the final filter tail.
    ///
    /// No heap allocation occurs in this method after the history and direct
    /// coefficient scratch have reached their steady capacities.
    pub fn process_interleaved(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        end_of_input: bool,
    ) -> Result<ResamplerProcessOutcome> {
        validate_stream_buffers(input, output, self.channels)?;
        if self.input_complete && !input.is_empty() {
            return Err(DspError::InvalidStreamState);
        }

        let input_frame_count = input.len() / self.channels;
        let output_capacity = output.len() / self.channels;
        let mut consumed = 0usize;
        let mut written = 0usize;

        while consumed < input_frame_count && written < output_capacity {
            self.push_input_frame(input, consumed);
            consumed += 1;
            written += self.produce_available(&mut output[written * self.channels..]);
        }

        if consumed == input_frame_count && end_of_input {
            self.input_complete = true;
        }
        if written < output_capacity {
            written += self.produce_available(&mut output[written * self.channels..]);
        }

        Ok(ResamplerProcessOutcome {
            input_frames: consumed,
            output_frames: written,
            stream_complete: self.stream_complete(),
        })
    }

    fn push_input_frame(&mut self, input: &[f32], frame: usize) {
        let mut samples = [0.0; MAX_CHANNELS];
        let start = frame * self.channels;
        for (index, sample) in input[start..start + self.channels].iter().enumerate() {
            samples[index] = f64::from(*sample);
        }
        self.history.push_back(samples);
        self.total_input_frames += 1;
    }

    fn produce_available(&mut self, output: &mut [f32]) -> usize {
        let capacity = output.len() / self.channels;
        let mut written = 0usize;
        while written < capacity && self.can_produce_output() {
            self.compute_output_frame(
                &mut output[written * self.channels..(written + 1) * self.channels],
            );
            self.position_num += self.step_num;
            self.output_frames_produced += 1;
            let center = self.center_position();
            let keep_from = (center - self.half_width).ceil() as i64;
            self.discard_before(keep_from);
            written += 1;
        }
        written
    }

    fn can_produce_output(&self) -> bool {
        if self.input_complete {
            return self.position_num < self.total_input_frames.saturating_mul(self.step_den);
        }
        if self.total_input_frames == 0 {
            return false;
        }
        let right_edge = (self.center_position() + self.half_width).floor();
        right_edge >= 0.0 && right_edge < self.total_input_frames as f64
    }

    fn stream_complete(&self) -> bool {
        self.input_complete
            && self.position_num >= self.total_input_frames.saturating_mul(self.step_den)
    }

    fn center_position(&self) -> f64 {
        self.position_num as f64 / self.step_den as f64
    }

    fn discard_before(&mut self, index: i64) {
        if index <= 0 {
            return;
        }
        let target = (index as u64).min(self.total_input_frames);
        while self.first_index < target && !self.history.is_empty() {
            self.history.pop_front();
            self.first_index += 1;
        }
    }

    fn input_frame(&self, index: i64) -> Option<&[f64; MAX_CHANNELS]> {
        if index < 0 {
            return None;
        }
        let absolute = u64::try_from(index).ok()?;
        if absolute < self.first_index || absolute >= self.total_input_frames {
            return None;
        }
        let offset = usize::try_from(absolute - self.first_index).ok()?;
        self.history.get(offset)
    }

    fn compute_output_frame(&mut self, output: &mut [f32]) {
        let mut sums = [0.0; MAX_CHANNELS];
        let norm = match &self.coefficients {
            CoefficientStore::Cached(phases) => {
                let phase = usize::try_from(self.position_num % self.step_den).unwrap_or(0);
                let phase_coefficients = &phases[phase];
                let center_floor = self.position_num / self.step_den;
                let center_floor = i64::try_from(center_floor).unwrap_or(i64::MAX);
                let first = center_floor.saturating_add(i64::from(phase_coefficients.first_offset));
                for (coefficient_index, coefficient) in
                    phase_coefficients.coefficients.iter().enumerate()
                {
                    let index = first.saturating_add(coefficient_index as i64);
                    if let Some(frame) = self.input_frame(index) {
                        for channel in 0..self.channels {
                            sums[channel] += coefficient * frame[channel];
                        }
                    }
                }
                phase_coefficients.norm
            }
            CoefficientStore::Direct => {
                let center = self.center_position();
                let first = (center - self.half_width).ceil() as i64;
                let last = (center + self.half_width).floor() as i64;
                self.coefficient_scratch.clear();
                for index in first..=last {
                    let coefficient = kernel(
                        index as f64 - center,
                        self.scale,
                        self.quality.zero_crossings(),
                    );
                    self.coefficient_scratch.push(coefficient);
                }
                let norm: f64 = self.coefficient_scratch.iter().sum();
                for (coefficient_index, coefficient) in
                    self.coefficient_scratch.iter().copied().enumerate()
                {
                    let index = first.saturating_add(coefficient_index as i64);
                    if let Some(frame) = self.input_frame(index) {
                        for channel in 0..self.channels {
                            sums[channel] += coefficient * frame[channel];
                        }
                    }
                }
                norm
            }
        };

        for (channel, sample) in output.iter_mut().enumerate().take(self.channels) {
            *sample = finite_f32(sums[channel] / norm);
        }
    }
}

fn validate_stream_buffers(input: &[f32], output: &[f32], channels: usize) -> Result<()> {
    if !input.len().is_multiple_of(channels)
        || !output.len().is_multiple_of(channels)
        || input.len() / channels > MAX_PROCESS_FRAMES
        || output.len() / channels > MAX_PROCESS_FRAMES
    {
        return Err(DspError::InvalidBuffer);
    }
    if input.iter().any(|sample| !sample.is_finite()) {
        return Err(DspError::NonFiniteInput);
    }
    Ok(())
}

fn gcd(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

fn phase_coefficients(
    phase: u64,
    denominator: u64,
    half_width: f64,
    scale: f64,
    quality: ResamplerQuality,
) -> PhaseCoefficients {
    let fraction = phase as f64 / denominator as f64;
    let first_offset = (fraction - half_width).ceil() as i32;
    let last_offset = (fraction + half_width).floor() as i32;
    let coefficients: Vec<f64> = (first_offset..=last_offset)
        .map(|offset| {
            kernel(
                f64::from(offset) - fraction,
                scale,
                quality.zero_crossings(),
            )
        })
        .collect();
    let norm = coefficients.iter().sum();
    PhaseCoefficients {
        first_offset,
        coefficients,
        norm,
    }
}

fn kernel(offset: f64, scale: f64, zero_crossings: u32) -> f64 {
    let scaled = offset * scale;
    let window_position = scaled / f64::from(zero_crossings);
    sinc(scaled) * blackman(window_position)
}

fn sinc(value: f64) -> f64 {
    if value.abs() < 1.0e-12 {
        1.0
    } else {
        let x = std::f64::consts::PI * value;
        x.sin() / x
    }
}

fn blackman(position: f64) -> f64 {
    if !(-1.0..=1.0).contains(&position) {
        return 0.0;
    }
    let x = std::f64::consts::PI * position;
    0.42 + 0.5 * x.cos() + 0.08 * (2.0 * x).cos()
}
