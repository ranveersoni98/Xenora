// SPDX-License-Identifier: GPL-3.0-or-later

//! Offline renderer for the source, submix and mastering graph.

use crate::buffer::Event;
use crate::clock::ProcessingEvent;
use crate::consts::{XAUDIO2_END_OF_STREAM, XAUDIO2_LOOP_INFINITE, XAUDIO2_MAX_AUDIO_CHANNELS};
use crate::hresult::Error;
use crate::runtime::Runtime;
use crate::voice::{
    MAX_PLAYBACK_EVENTS, QueuedBuffer, SourceState, Voice, VoiceId, VoiceKind, advance_bounded,
    advance_bounded_into,
};
use crate::{EngineId, WaveFormat};

/// Fixed output sample rate of the native audio path.
pub const OUTPUT_RATE: u32 = 48_000;
const RATIO_SCALE: u64 = 1 << 33;
const MAX_RENDER_FRAMES: usize = 4096;
const PCM_CACHE_FRAMES: u32 = 256;
/// Largest channel count a voice may carry: the documented maximum.
/// The interpolation scratch and the bus history are sized to it so a
/// voice in any accepted layout renders without leaving the arrays.
const MAX_CHANNELS: usize = XAUDIO2_MAX_AUDIO_CHANNELS as usize;

/// Interpolation used when a source frame position is fractional.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Interpolation {
    /// Two-point linear interpolation.
    #[default]
    Linear,
    /// Four-point Catmull–Rom interpolation constrained to the interval's
    /// sample range. At unavailable edges, repeat the nearest known sample.
    Cubic,
}

/// Interleaved stereo samples and the playback notifications for a render span.
pub type RenderedAudio<T> = (Vec<T>, Vec<(VoiceId, ProcessingEvent)>);

/// Renderer failure, optionally attributed to the source buffer that could
/// not be read or decoded. Graph and resource failures have no source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderFailure {
    /// The bounded runtime error.
    pub error: Error,
    /// Source whose current audio failed, if known.
    pub voice: Option<VoiceId>,
    /// Its submitted buffer context (zero for graph-level failures).
    pub context: u64,
}

impl From<Error> for RenderFailure {
    fn from(error: Error) -> Self {
        Self {
            error,
            voice: None,
            context: 0,
        }
    }
}

impl RenderFailure {
    fn source(error: Error, voice: VoiceId, context: u64) -> Self {
        Self {
            error,
            voice: Some(voice),
            context,
        }
    }
}

/// A decoded input span: up to [`PCM_CACHE_FRAMES`] linear frames (or one
/// compressed block) of one queued buffer. Its decoded samples live in the
/// matching slot of [`SourceScratch::span_samples`], so decoding the next span
/// reuses the allocation.
struct DecodedSpan {
    buffer_address: u64,
    buffer_bytes: u32,
    start: u32,
    count: u32,
}

impl DecodedSpan {
    fn contains(&self, buffer: &QueuedBuffer, cursor: u32) -> bool {
        self.buffer_address == buffer.desc.audio_data
            && self.buffer_bytes == buffer.desc.audio_bytes
            && cursor >= self.start
            && cursor - self.start < self.count
    }
}

struct Reader<'a, F> {
    read: &'a mut F,
    format: WaveFormat,
    /// Encoded bytes of the span being decoded, reused across decodes.
    bytes: &'a mut Vec<u8>,
    spans: [Option<DecodedSpan>; 2],
    /// Decoded samples of each span, reused across decodes.
    samples: &'a mut [Vec<f32>; 2],
    replace: usize,
}

impl<F> Reader<'_, F>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
{
    fn frame(
        &mut self,
        buffer: &QueuedBuffer,
        cursor: u32,
        output: &mut [f32],
    ) -> Result<(), Error> {
        // An empty play region (a zero-byte submission, or a play
        // region that begins at the buffer end) has no frame to read:
        // it renders as silence at this cursor and completes through
        // the ordinary boundary advance, which pops it and reports
        // its end (and the stream end when flagged).
        if cursor >= buffer.play_end {
            output.fill(0.0);
            return Ok(());
        }
        let slot = if let Some(slot) = self.spans.iter().position(|entry| {
            entry
                .as_ref()
                .is_some_and(|entry| entry.contains(buffer, cursor))
        }) {
            slot
        } else {
            let block_frames = self.format.frames_per_block();
            let alignment = u32::from(self.format.block_align);
            let block = cursor / block_frames;
            let blocks = buffer.desc.audio_bytes.div_ceil(alignment);
            if block >= blocks {
                return Err(Error::InvalidArg("audio cursor leaves submitted data"));
            }
            let (first_block, block_count) = if block_frames == 1 {
                let first = block / PCM_CACHE_FRAMES * PCM_CACHE_FRAMES;
                (first, (blocks - first).min(PCM_CACHE_FRAMES))
            } else {
                (block, 1)
            };
            let byte_offset = u64::from(first_block) * u64::from(alignment);
            let address = buffer
                .desc
                .audio_data
                .checked_add(byte_offset)
                .ok_or(Error::Pointer("audio address overflows"))?;
            let remaining = u64::from(buffer.desc.audio_bytes) - byte_offset;
            let byte_count = u64::from(block_count * alignment).min(remaining);
            self.bytes.clear();
            self.bytes.resize(byte_count as usize, 0);
            (self.read)(address, self.bytes)?;
            let slot = self.replace;
            if block_frames == 1 {
                self.format
                    .decode_linear_into(self.bytes, &mut self.samples[slot])?;
            } else {
                self.samples[slot] = self.format.decode_block(self.bytes)?;
            }
            self.spans[slot] = Some(DecodedSpan {
                buffer_address: buffer.desc.audio_data,
                buffer_bytes: buffer.desc.audio_bytes,
                start: first_block * block_frames,
                count: block_count * block_frames,
            });
            self.replace = (self.replace + 1) % self.spans.len();
            slot
        };
        let span = self.spans[slot].as_ref().expect("decoded span");
        let start = (cursor - span.start) as usize * output.len();
        let samples = &self.samples[slot][start..start + output.len()];
        // Mono and stereo are the common layouts: copy them without the
        // runtime-length memmove call. The values are identical.
        match samples {
            [mono] => output[0] = *mono,
            [left, right] => {
                output[0] = *left;
                output[1] = *right;
            }
            _ => output.copy_from_slice(samples),
        }
        Ok(())
    }
}

/// Walk a small number of logical playback samples ahead without moving
/// the queue. Callbacks own the next buffer's lifetime, so never look past a
/// callback-visible buffer boundary.
fn following_sample(source: &SourceState, steps: u32) -> Option<(&QueuedBuffer, u32)> {
    let mut index = 0;
    let mut buffer = source.queue.front()?;
    let mut cursor = buffer.cursor;
    let mut loops_done = buffer.loops_done;
    for _ in 0..steps {
        let next = cursor + 1;
        let loops_remaining = buffer.loop_end.is_some()
            && !buffer.exit_loop
            && (buffer.desc.loop_count == XAUDIO2_LOOP_INFINITE
                || loops_done < buffer.desc.loop_count);
        if loops_remaining && buffer.loop_end == Some(next) {
            cursor = buffer.loop_begin;
            loops_done = loops_done.saturating_add(1);
        } else if next < buffer.play_end {
            cursor = next;
        } else {
            if source.callbacks_enabled || buffer.desc.flags & XAUDIO2_END_OF_STREAM != 0 {
                return None;
            }
            index += 1;
            buffer = source.queue.get(index)?;
            cursor = buffer.cursor;
            loops_done = buffer.loops_done;
        }
    }
    Some((buffer, cursor))
}

fn previous_sample(source: &SourceState) -> Option<(&QueuedBuffer, u32)> {
    let buffer = source.queue.front()?;
    if buffer.loops_done != 0 && buffer.cursor == buffer.loop_begin {
        return buffer.loop_end.map(|end| (buffer, end - 1));
    }
    if buffer.cursor > buffer.desc.play_begin
        || (buffer.loops_done != 0 && buffer.cursor > buffer.loop_begin)
    {
        return Some((buffer, buffer.cursor - 1));
    }
    None
}

fn interpolate_cubic(p0: f32, p1: f32, p2: f32, p3: f32, t: f64) -> f32 {
    let (p0, p1, p2, p3) = (f64::from(p0), f64::from(p1), f64::from(p2), f64::from(p3));
    let a = (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * 0.5;
    let b = (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * 0.5;
    let c = (p2 - p0) * 0.5;
    (((a * t + b) * t + c) * t + p1).clamp(p1.min(p2), p1.max(p2)) as f32
}

fn phase_at_rate(source: &SourceState, rate: u32) -> u64 {
    // Preserve fractional source-frame position when routing changes rate.
    // The only rounding is downward at the destination fixed-point resolution.
    (u128::from(source.mix_phase) * u128::from(rate) / u128::from(source.mix_rate)) as u64
}

fn source_step(source: &SourceState) -> u64 {
    let ratio = (f64::from(source.frequency_ratio) * RATIO_SCALE as f64) as u64;
    u64::from(source.format.sample_rate) * ratio
}

// One source render needs the voice, its staged state, the span, the event
// budget, the interpolation mode, the guest reader and the reused buffers.
#[allow(clippy::too_many_arguments)]
fn render_source<F>(
    voice: VoiceId,
    source: &mut SourceState,
    frames: usize,
    output_rate: u32,
    budget: usize,
    interpolation: Interpolation,
    read: &mut F,
    scratch: &mut SourceScratch,
) -> Result<(), RenderFailure>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
{
    let SourceScratch {
        pcm,
        events,
        read_bytes,
        span_samples,
    } = scratch;
    let channels = source.format.channels as usize;
    pcm.clear();
    pcm.resize(frames * channels, 0.0);
    events.clear();
    if !source.started {
        return Ok(());
    }
    if source.callbacks_enabled && source.pending_advance != 0 {
        return Err(Error::InvalidCall("prepare callback boundaries before rendering").into());
    }
    source.mix_phase = phase_at_rate(source, output_rate);
    source.mix_rate = output_rate;
    let scale = u64::from(output_rate) * RATIO_SCALE;
    let step = source_step(source);
    // `mix_phase` stays below `scale`, so splitting the step into whole
    // turns and a remainder reproduces `progress / scale` and
    // `progress % scale` exactly with a compare instead of a division.
    let step_whole = step / scale;
    let step_remainder = step % scale;
    let mut reader = Reader {
        read,
        format: source.format,
        bytes: read_bytes,
        spans: [None, None],
        samples: span_samples,
        replace: 0,
    };
    let mut current = [0.0; MAX_CHANNELS];
    let mut next = [0.0; MAX_CHANNELS];
    let mut previous = [0.0; MAX_CHANNELS];
    let mut following = [0.0; MAX_CHANNELS];
    for (index, frame) in pcm.chunks_exact_mut(channels).enumerate() {
        let Some(buffer) = source.queue.front_mut() else {
            source.mix_phase = 0;
            source.previous_frame = None;
            break;
        };
        if !buffer.notified_start {
            if source.callbacks_enabled {
                return Err(Error::InvalidCall("dispatch buffer start before rendering").into());
            }
            if events.len() == budget {
                return Err(Error::OutOfMemory("the playback event budget is exhausted").into());
            }
            buffer.notified_start = true;
            events.push(Event::BufferStart {
                context: buffer.desc.context,
            });
        }
        reader
            .frame(buffer, buffer.cursor, &mut current[..channels])
            .map_err(|error| RenderFailure::source(error, voice, buffer.desc.context))?;
        if source.mix_phase == 0 {
            frame.copy_from_slice(&current[..channels]);
        } else {
            if let Some((buffer, cursor)) = following_sample(source, 1) {
                reader
                    .frame(buffer, cursor, &mut next[..channels])
                    .map_err(|error| RenderFailure::source(error, voice, buffer.desc.context))?;
            } else {
                next[..channels].copy_from_slice(&current[..channels]);
            }
            let t = source.mix_phase as f64 / scale as f64;
            match interpolation {
                Interpolation::Linear => {
                    for index in 0..channels {
                        frame[index] = (f64::from(current[index]) * (1.0 - t)
                            + f64::from(next[index]) * t)
                            as f32;
                    }
                }
                Interpolation::Cubic => {
                    if let Some((buffer, cursor)) = previous_sample(source) {
                        reader
                            .frame(buffer, cursor, &mut previous[..channels])
                            .map_err(|error| {
                                RenderFailure::source(error, voice, buffer.desc.context)
                            })?;
                    } else if let Some(history) = source.previous_frame {
                        previous = history;
                    } else {
                        previous[..channels].copy_from_slice(&current[..channels]);
                    }
                    if let Some((buffer, cursor)) = following_sample(source, 2) {
                        reader
                            .frame(buffer, cursor, &mut following[..channels])
                            .map_err(|error| {
                                RenderFailure::source(error, voice, buffer.desc.context)
                            })?;
                    } else {
                        following[..channels].copy_from_slice(&next[..channels]);
                    }
                    for index in 0..channels {
                        frame[index] = interpolate_cubic(
                            previous[index],
                            current[index],
                            next[index],
                            following[index],
                            t,
                        );
                    }
                }
            }
        }
        let progress = source.mix_phase + step_remainder;
        let consumed = (step_whole + u64::from(progress >= scale)) as u32;
        source.mix_phase = if progress >= scale {
            progress - scale
        } else {
            progress
        };
        if consumed != 0 {
            let step = if source.callbacks_enabled {
                consumed.min(
                    source
                        .queue
                        .front()
                        .expect("live buffer")
                        .frames_to_boundary(),
                )
            } else {
                consumed
            };
            let mut predecessor = None;
            if interpolation == Interpolation::Cubic {
                let front = source.queue.front().expect("live buffer");
                let until_boundary = front.frames_to_boundary();
                if step >= until_boundary {
                    // Capture the predecessor at an exact, continuous buffer
                    // boundary before that guest buffer can be released.
                    // When skipping multiple buffers the unavailable edge
                    // is intentionally held rather than reading freed memory.
                    let reaches_buffer_end = (!front.loops_remaining()
                        || front.loop_end.is_none_or(|end| end <= front.cursor))
                        && front.cursor.checked_add(step) == Some(front.play_end);
                    if reaches_buffer_end && front.desc.flags & XAUDIO2_END_OF_STREAM == 0 {
                        let cursor = front.play_end - 1;
                        let mut history = [0.0; MAX_CHANNELS];
                        reader
                            .frame(front, cursor, &mut history[..channels])
                            .map_err(|error| {
                                RenderFailure::source(error, voice, front.desc.context)
                            })?;
                        predecessor = Some(history);
                    } else {
                        source.previous_frame = None;
                    }
                }
            } else {
                source.previous_frame = None;
            }
            let event_base = events.len();
            advance_bounded_into(source, step, budget - events.len(), events)?;
            if predecessor.is_some() && !source.queue.is_empty() {
                source.previous_frame = predecessor;
            }
            if source.callbacks_enabled && events.len() != event_base && index + 1 != frames {
                return Err(
                    Error::InvalidCall("the render segment crosses a callback boundary").into(),
                );
            }
            if source.callbacks_enabled {
                source.pending_advance = consumed - step;
            }
        }
        if source.queue.is_empty() {
            source.previous_frame = None;
            if source.pending_advance == 0 {
                source.mix_phase = 0;
            }
        }
    }
    Ok(())
}

/// Absolute sample indices corresponding to a device-time interval.
/// Taking ceilings counts the samples whose start time is inside the interval.
#[derive(Clone, Copy, Default)]
struct FrameSpan {
    start: u128,
    count: usize,
}

impl FrameSpan {
    fn at_rate(start: u64, end: u64, rate: u32) -> Self {
        let index =
            |frame| (u128::from(frame) * u128::from(rate)).div_ceil(u128::from(OUTPUT_RATE));
        let first = index(start);
        Self {
            start: first,
            count: (index(end) - first) as usize,
        }
    }
}

/// Last two bus sample frames, retained between render intervals for causal SRC.
#[derive(Clone)]
pub(crate) struct MixHistory {
    start: u128,
    count: usize,
    frames: [[f64; MAX_CHANNELS]; 2],
}

// Written by hand because arrays past 32 elements do not implement
// Default, and MAX_CHANNELS is the documented 64-channel maximum.
impl Default for MixHistory {
    fn default() -> Self {
        MixHistory {
            start: 0,
            count: 0,
            frames: [[0.0; MAX_CHANNELS]; 2],
        }
    }
}

impl MixHistory {
    fn sample(&self, index: u128, channel: usize) -> f64 {
        if index >= self.start && index - self.start < self.count as u128 {
            self.frames[(index - self.start) as usize][channel]
        } else {
            0.0
        }
    }

    fn record(&mut self, span: FrameSpan, samples: &[f64], channels: usize) {
        if span.count == 0 {
            return;
        }
        if self.start + self.count as u128 != span.start {
            self.count = 0;
        }
        let start = span.count.saturating_sub(2);
        for offset in start..span.count {
            let index = span.start + offset as u128;
            if self.count == 0 || self.start + self.count as u128 != index {
                self.start = index;
                self.count = 0;
            }
            if self.count == 2 {
                self.frames[0] = self.frames[1];
                self.start += 1;
                self.count = 1;
            }
            let frame = &samples[offset * channels..(offset + 1) * channels];
            self.frames[self.count][..channels].copy_from_slice(frame);
            self.count += 1;
        }
    }
}

/// Largest per-bus buffer kept between blocks. A larger bus still renders;
/// its allocation is released afterwards so a pathological graph cannot pin
/// hundreds of megabytes per engine.
const BUS_RETENTION_BYTES: usize = 1 << 20;

/// One mixing bus of the current block. Its `pcm` allocation is retained in
/// the engine scratch between blocks.
#[derive(Default)]
struct BusBuffer {
    rate: u32,
    channels: usize,
    span: FrameSpan,
    pcm: Vec<f64>,
}

impl BusBuffer {
    fn reset(&mut self, start: u64, end: u64, channels: u32, rate: u32) {
        self.rate = rate;
        self.channels = channels as usize;
        self.span = FrameSpan::at_rate(start, end, rate);
        self.pcm.clear();
        self.pcm.resize(self.span.count * self.channels, 0.0);
    }

    fn sample(&self, index: u128, channel: usize, history: &MixHistory) -> f64 {
        if index >= self.span.start && index - self.span.start < self.span.count as u128 {
            self.pcm[(index - self.span.start) as usize * self.channels + channel]
        } else {
            history.sample(index, channel)
        }
    }

    /// Release an allocation larger than the retention bound.
    fn trim(&mut self) {
        if self.pcm.capacity() * std::mem::size_of::<f64>() > BUS_RETENTION_BYTES {
            self.pcm = Vec::new();
        }
    }

    fn apply_volume(&mut self, gain: f32) -> Result<(), Error> {
        xenora_dsp::scale(&mut self.pcm, f64::from(gain));
        for sample in &self.pcm {
            if !sample.is_finite() {
                return Err(Error::InvalidArg(
                    "the audio mix exceeds finite accumulation",
                ));
            }
        }
        Ok(())
    }

    // A causal linear converter needs only two preceding input frames. Using
    // a fixed one-input-frame delay on unequal rates avoids reading a future
    // frame that would be available only for some render chunk lengths.
    // Writing into a caller-owned buffer keeps the resampled output reusable;
    // the equal-rate copy has the exact values the old borrow exposed.
    fn resample_into(
        &self,
        output_rate: u32,
        span: FrameSpan,
        history: &MixHistory,
        output: &mut Vec<f64>,
    ) {
        output.clear();
        if self.rate == output_rate {
            output.extend_from_slice(&self.pcm);
            return;
        }
        output.resize(span.count * self.channels, 0.0);
        // The source position advances by exactly `rate` per output frame.
        // Carrying the quotient and remainder forward yields the same index
        // and fraction the per-frame 128-bit division produced, without the
        // division in the loop.
        let denominator = u128::from(output_rate);
        let step = u128::from(self.rate);
        let step_whole = step / denominator;
        let step_remainder = step % denominator;
        let first = span.start * step;
        let mut index = first / denominator;
        let mut remainder = first % denominator;
        for frame in output.chunks_exact_mut(self.channels) {
            let t = remainder as f64 / f64::from(output_rate);
            for (channel, sample) in frame.iter_mut().enumerate() {
                let recent = self.sample(index, channel, history);
                let older = self.sample(index.saturating_sub(1), channel, history);
                *sample = older * (1.0 - t) + recent * t;
            }
            remainder += step_remainder;
            index += step_whole;
            if remainder >= denominator {
                remainder -= denominator;
                index += 1;
            }
        }
    }
}

trait MixSample: Copy + Into<f64> {
    /// Route through an identity matrix. Returns `false` when this sample
    /// type cannot reproduce the general path's rounding for `gain`, in
    /// which case the caller runs the general loop.
    fn identity(input: &[Self], gain: f32, output: &mut [f64]) -> bool;
}

impl MixSample for f32 {
    fn identity(input: &[Self], gain: f32, output: &mut [f64]) -> bool {
        // Widen exactly, then one rounded multiply and one rounded add per
        // sample -- the same operations the general loop performs when every
        // channel and the selected matrix weight are exactly 1.0.
        xenora_dsp::accumulate(output, input, f64::from(gain));
        true
    }
}

impl MixSample for f64 {
    fn identity(input: &[Self], gain: f32, output: &mut [f64]) -> bool {
        // Submix volume was applied before resampling; only the exact
        // unit-gain add matches the general loop's `sum * gain` rounding.
        if gain != 1.0 {
            return false;
        }
        xenora_dsp::add(output, input);
        true
    }
}

fn route<T: MixSample>(
    pcm: &[T],
    gain: f32,
    channels: &[f32],
    matrix: &[f32],
    output: &mut [f64],
) -> Result<(), Error> {
    let source_count = channels.len();
    let destination_count = matrix.len() / source_count;
    // Identity routing is the common source-to-submix shape. Keep the exact
    // general-path arithmetic -- including its NaN and overflow behaviour --
    // by requiring finite inputs and falling back whenever the specialized
    // helper cannot reproduce that arithmetic's rounding.
    if pcm.len() >= 64
        && pcm.len() == output.len()
        && source_count == destination_count
        && channels.iter().all(|&c| c == 1.0)
        && matrix.iter().enumerate().all(|(i, &weight)| {
            weight
                == if i / source_count == i % source_count {
                    1.0
                } else {
                    0.0
                }
        })
        && pcm.iter().all(|sample| {
            let sample: f64 = (*sample).into();
            sample.is_finite()
        })
        && T::identity(pcm, gain, output)
    {
        if output.iter().any(|v| !v.is_finite()) {
            return Err(Error::InvalidArg(
                "the audio mix exceeds finite accumulation",
            ));
        }
        return Ok(());
    }
    for (input, output) in pcm
        .chunks_exact(source_count)
        .zip(output.chunks_exact_mut(destination_count))
    {
        for (out, weights) in output.iter_mut().zip(matrix.chunks_exact(source_count)) {
            let sum: f64 = input
                .iter()
                .zip(channels)
                .zip(weights)
                .map(|((sample, channel), weight)| {
                    (*sample).into() * f64::from(*channel) * f64::from(*weight)
                })
                .sum();
            *out += sum * f64::from(gain);
            if !out.is_finite() {
                return Err(Error::InvalidArg(
                    "the audio mix exceeds finite accumulation",
                ));
            }
        }
    }
    Ok(())
}

/// Buffers of one source render, reused by the next source and block.
#[derive(Default)]
struct SourceScratch {
    /// Interleaved source-rate output of the current source.
    pcm: Vec<f32>,
    /// Playback events of the current source.
    events: Vec<Event>,
    /// Encoded bytes of the span being decoded.
    read_bytes: Vec<u8>,
    /// Decoded samples of each cached span.
    span_samples: [Vec<f32>; 2],
}

/// Reusable storage for one render interval, owned by the engine.
///
/// The mixer takes this out of the engine while it renders (so voices can be
/// borrowed simultaneously) and puts it back afterwards, including on
/// failure. Every buffer keeps its capacity between blocks, so a steady graph
/// stops allocating in the mixer after its first block. A bus larger than the
/// current graph ever needs keeps its allocation until the engine is released;
/// the sizes are bounded by the render quantum and the documented channel and
/// voice limits.
#[derive(Default)]
pub(crate) struct RenderScratch {
    /// Engine source handles, in creation order.
    sources: Vec<VoiceId>,
    /// Engine submix handles, sorted by processing stage.
    submixes: Vec<VoiceId>,
    /// One mixing bus per submix and one for the mastering voice.
    buses: Vec<BusBuffer>,
    /// Bus order sorted by handle for direct destination lookup.
    bus_order: Vec<(VoiceId, usize)>,
    /// Staged source state per position in `sources`, committed only when
    /// the whole block renders.
    staged: Vec<Option<SourceState>>,
    /// Positions in `sources` that rendered and must commit.
    staged_indices: Vec<usize>,
    source: SourceScratch,
    /// Resampled bus output used as a routing or mastering input.
    mix: Vec<f64>,
    /// Playback events of this block, handed to the caller.
    events: Vec<(VoiceId, ProcessingEvent)>,
    /// High-water mark of `events`, so the next block reserves once instead
    /// of regrowing from empty after the buffer is handed to the caller.
    event_capacity: usize,
}

impl RenderScratch {
    /// Start a block's event list, reserving the known high-water capacity
    /// in one allocation.
    fn begin_events(&mut self) {
        self.events.clear();
        self.events.reserve(self.event_capacity);
    }

    /// Keep the high-water mark before the event buffer is handed out.
    fn end_events(&mut self) -> Vec<(VoiceId, ProcessingEvent)> {
        self.event_capacity = self.event_capacity.max(self.events.len());
        std::mem::take(&mut self.events)
    }
}

/// Copy a source's state into reused staging storage. The queue keeps the
/// staged deque's allocation instead of replacing it with the clone's.
fn stage_source(staged: &mut SourceState, source: &SourceState) {
    let SourceState {
        format,
        max_frequency_ratio,
        frequency_ratio,
        requested_frequency_ratio,
        creation_flags,
        started,
        samples_played,
        frame_remainder,
        mix_phase,
        mix_rate,
        callbacks_enabled,
        pending_advance,
        previous_frame,
        // Copied below into the existing deque.
        queue: _,
    } = source;
    staged.format = *format;
    staged.max_frequency_ratio = *max_frequency_ratio;
    staged.frequency_ratio = *frequency_ratio;
    staged.requested_frequency_ratio = *requested_frequency_ratio;
    staged.creation_flags = *creation_flags;
    staged.started = *started;
    staged.samples_played = *samples_played;
    staged.frame_remainder = *frame_remainder;
    staged.mix_phase = *mix_phase;
    staged.mix_rate = *mix_rate;
    staged.callbacks_enabled = *callbacks_enabled;
    staged.pending_advance = *pending_advance;
    staged.previous_frame = *previous_frame;
    staged.queue.clear();
    staged.queue.extend(source.queue.iter().cloned());
}

/// Two distinct buses: the routing source shared, the destination unique.
fn buses_pair(
    buses: &mut [BusBuffer],
    source: usize,
    destination: usize,
) -> (&BusBuffer, &mut BusBuffer) {
    debug_assert_ne!(source, destination, "a voice cannot send to itself");
    if source < destination {
        let (head, tail) = buses.split_at_mut(destination);
        (&head[source], &mut tail[0])
    } else {
        let (head, tail) = buses.split_at_mut(source);
        (&tail[0], &mut head[destination])
    }
}

/// Fold one mastering-rate bus into interleaved stereo at the device rate.
/// Every layout the runtime admits produces output; the bounded fold is the
/// same one the device stage has always applied.
fn fold_device(pcm: &[f64], channels: usize, device: &mut Vec<f64>) -> Result<(), Error> {
    // Leave headroom for every engine and the shared WASAPI bus.
    let limit = f64::MAX / (2.0 * crate::MAX_ENGINES as f64);
    for frame in pcm.chunks_exact(channels) {
        let (left, right) = match frame {
            [mono] => (*mono, *mono),
            [left, right] => (*left, *right),
            [left, right, center, _, surround_left, surround_right] => {
                let weight = core::f64::consts::FRAC_1_SQRT_2;
                (
                    left + weight * (center + surround_left),
                    right + weight * (center + surround_right),
                )
            }
            // Any other accepted mastering layout folds to stereo
            // by alternating channels into the left and right sums,
            // so an admitted voice renders instead of failing the
            // whole segment at the output stage.
            _ => (
                frame.iter().step_by(2).sum(),
                frame.iter().skip(1).step_by(2).sum(),
            ),
        };
        if !left.is_finite() || !right.is_finite() || left.abs() > limit || right.abs() > limit {
            return Err(Error::InvalidArg(
                "the audio mix exceeds finite accumulation",
            ));
        }
        device.extend([left, right]);
    }
    Ok(())
}

/// Index of a validated send destination among the block's buses.
fn bus_index(order: &[(VoiceId, usize)], voice: VoiceId) -> usize {
    let position = order
        .binary_search_by_key(&(voice.slot(), voice.generation()), |&(candidate, _)| {
            (candidate.slot(), candidate.generation())
        })
        .expect("validated route");
    order[position].1
}

impl Runtime {
    /// Choose the source interpolation method for subsequent render intervals.
    pub fn set_interpolation(&mut self, interpolation: Interpolation) {
        self.interpolation = interpolation;
    }

    /// Selected source interpolation method.
    pub fn interpolation(&self) -> Interpolation {
        self.interpolation
    }

    /// Returns all live engines in stable slot order.
    pub fn engine_ids(&self) -> Vec<EngineId> {
        self.engines
            .handles()
            .map(|(slot, generation)| EngineId::new(slot, generation))
            .collect()
    }

    /// Whether there is a running engine with at least one started source.
    pub fn has_started_voices(&self) -> bool {
        self.engines
            .values()
            .any(|engine| engine.clock_running && !engine.next_pass.is_empty())
            || self.voices.values().any(|voice| {
                matches!(&voice.kind, VoiceKind::Source(source)
                if source.started && (!source.queue.is_empty() || source.callbacks_enabled))
                    && self.engine_clock_running(voice.engine).unwrap_or(false)
            })
    }

    fn output_rate(&self, state: &Voice) -> Result<u32, Error> {
        state.sends.first().map_or(Ok(OUTPUT_RATE), |send| {
            self.voice_format(send.destination).map(|(_, rate)| rate)
        })
    }

    /// Count source frames required by the next device-rate render span,
    /// including fractional interpolation lookahead where needed.
    pub(crate) fn render_input_requirement(
        &self,
        voice: VoiceId,
        device_frames: usize,
    ) -> Result<u32, Error> {
        if device_frames > MAX_RENDER_FRAMES {
            return Err(Error::InvalidArg("render span exceeds the bounded quantum"));
        }
        let state = self.voice(voice)?;
        let VoiceKind::Source(source) = &state.kind else {
            return Err(Error::InvalidCall("not a source voice"));
        };
        let engine = self
            .engines
            .get(state.engine.slot(), state.engine.generation())
            .expect("live engine");
        let start = engine.rendered_frames;
        let end = start
            .checked_add(device_frames as u64)
            .ok_or(Error::InvalidCall("the audio timeline overflows"))?;
        let rate = self.output_rate(state)?;
        let frames = FrameSpan::at_rate(start, end, rate).count;
        if frames == 0 {
            return Ok(source.pending_advance);
        }
        let scale = u128::from(rate) * u128::from(RATIO_SCALE);
        let phase = u128::from(phase_at_rate(source, rate));
        let step = u128::from(source_step(source));
        let last = phase + (frames - 1) as u128 * step;
        let read_at = |position: u128| {
            let whole = position / scale + 1;
            if position.is_multiple_of(scale) {
                whole
            } else {
                whole
                    + match self.interpolation {
                        Interpolation::Linear => 1,
                        Interpolation::Cubic => 2,
                    }
            }
        };
        let mut read = read_at(last);
        if frames > 1 {
            read = read.max(read_at(last - step));
        }
        let consumed = (phase + frames as u128 * step) / scale;
        u32::try_from(read.max(consumed) + u128::from(source.pending_advance))
            .map_err(|_| Error::InvalidArg("the source frame count overflows"))
    }

    /// Marks a source as having guest callbacks. The segmented renderer
    /// dispatches its boundaries before reading the next submitted buffer.
    pub fn set_source_callbacks(&mut self, voice: VoiceId, enabled: bool) -> Result<(), Error> {
        let state = self.voice(voice)?;
        if !matches!(state.kind, VoiceKind::Source(_)) {
            return Err(Error::InvalidCall("not a source voice"));
        }
        if enabled && self.output_rate(state)? > OUTPUT_RATE {
            return Err(Error::NotImplemented(
                "callback source output rates above 48 kHz are not modelled",
            ));
        }
        let VoiceKind::Source(source) = &mut self.voice_mut(voice)?.kind else {
            unreachable!("validated source")
        };
        source.callbacks_enabled = enabled;
        Ok(())
    }

    /// Prepare at most one callback boundary per source, including the start
    /// of its current buffer before any read or residual input advance.
    /// Dispatch these events and call again until no boundaries remain.
    pub fn prepare_render_events(
        &mut self,
        engine: EngineId,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        self.prepare_boundaries(engine, true)
    }

    /// Settle residual source progress at the end of the device interval,
    /// dispatching boundary events without starting the next unread buffer.
    /// Invoke repeatedly until empty before delivering processing-pass end.
    pub fn finish_render_events(
        &mut self,
        engine: EngineId,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        self.prepare_boundaries(engine, false)
    }

    fn prepare_boundaries(
        &mut self,
        engine: EngineId,
        may_read: bool,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        if !self.engine_clock_running(engine)? {
            return Ok(Vec::new());
        }
        // Same scratch handover as a render interval: the voice table stays
        // borrowable while the staging buffers are held locally.
        let mut scratch = std::mem::take(
            &mut self
                .engines
                .get_mut(engine.slot(), engine.generation())
                .expect("running engine")
                .scratch,
        );
        let result = self.prepare_boundaries_scratch(engine, may_read, &mut scratch);
        self.engines
            .get_mut(engine.slot(), engine.generation())
            .expect("running engine")
            .scratch = scratch;
        result
    }

    fn prepare_boundaries_scratch(
        &mut self,
        engine: EngineId,
        may_read: bool,
        scratch: &mut RenderScratch,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        scratch.sources.clear();
        scratch.sources.extend_from_slice(
            &self
                .engines
                .get(engine.slot(), engine.generation())
                .expect("live engine")
                .sources,
        );
        scratch.begin_events();
        scratch.staged_indices.clear();
        if scratch.staged.len() < scratch.sources.len() {
            scratch.staged.resize_with(scratch.sources.len(), || None);
        }
        for index in 0..scratch.sources.len() {
            let voice = scratch.sources[index];
            let VoiceKind::Source(source) = &self.voice(voice)?.kind else {
                return Err(Error::InvalidCall("not a source voice"));
            };
            if !source.started || !source.callbacks_enabled {
                continue;
            }
            if source.pending_advance == 0 {
                let unchanged = if let Some(buffer) = source.queue.front() {
                    buffer.notified_start || !may_read
                } else {
                    source.mix_phase == 0 && source.previous_frame.is_none()
                };
                if unchanged {
                    continue;
                }
            }
            let staged = scratch.staged[index].get_or_insert_with(|| source.clone());
            stage_source(staged, source);
            let source = staged;
            if let Some(buffer) = source.queue.front_mut() {
                if !buffer.notified_start && (may_read || source.pending_advance != 0) {
                    buffer.notified_start = true;
                    scratch.events.push((
                        voice,
                        ProcessingEvent::Playback(Event::BufferStart {
                            context: buffer.desc.context,
                        }),
                    ));
                } else if source.pending_advance != 0 {
                    let step = source.pending_advance.min(buffer.frames_to_boundary());
                    let playback =
                        advance_bounded(source, step, MAX_PLAYBACK_EVENTS - scratch.events.len())?;
                    if playback
                        .iter()
                        .any(|event| matches!(event, Event::BufferEnd { .. }))
                    {
                        source.previous_frame = None;
                    }
                    source.pending_advance -= step;
                    scratch.events.extend(
                        playback
                            .into_iter()
                            .map(|event| (voice, ProcessingEvent::Playback(event))),
                    );
                }
            } else {
                source.pending_advance = 0;
                source.mix_phase = 0;
                source.previous_frame = None;
            }
            scratch.staged_indices.push(index);
        }
        for &index in &scratch.staged_indices {
            let voice = scratch.sources[index];
            let staged = scratch.staged[index].as_mut().expect("staged source");
            let VoiceKind::Source(current) = &mut self.voice_mut(voice)?.kind else {
                return Err(Error::InvalidCall("not a source voice"));
            };
            std::mem::swap(current, staged);
        }
        Ok(scratch.end_events())
    }

    /// Return the largest device-frame span up to the requested maximum that
    /// stops at the first callback-enabled source buffer or loop boundary.
    /// Pending pre-render events must have been dispatched first.
    pub fn render_segment_limit(&self, engine: EngineId, maximum: usize) -> Result<usize, Error> {
        if maximum > MAX_RENDER_FRAMES {
            return Err(Error::InvalidArg("render span exceeds the bounded quantum"));
        }
        if !self.engine_clock_running(engine)? || maximum == 0 {
            return Ok(maximum);
        }
        let start = self
            .engines
            .get(engine.slot(), engine.generation())
            .expect("live engine")
            .rendered_frames;
        let end = start
            .checked_add(maximum as u64)
            .ok_or(Error::InvalidCall("the audio timeline overflows"))?;
        let mut limit = maximum;
        for &voice in self.source_voices(engine)? {
            let state = self.voice(voice)?;
            let VoiceKind::Source(source) = &state.kind else {
                return Err(Error::InvalidCall("not a source voice"));
            };
            if !source.started || !source.callbacks_enabled {
                continue;
            }
            let Some(buffer) = source.queue.front() else {
                continue;
            };
            if source.pending_advance != 0 || !buffer.notified_start {
                return Err(Error::InvalidCall(
                    "prepare callback boundaries before rendering",
                ));
            }
            let rate = self.output_rate(state)?;
            if rate > OUTPUT_RATE {
                return Err(Error::NotImplemented(
                    "callback source output rates above 48 kHz are not modelled",
                ));
            }
            let span = FrameSpan::at_rate(start, end, rate);
            let scale = u128::from(rate) * u128::from(RATIO_SCALE);
            let phase = u128::from(phase_at_rate(source, rate));
            let distance = u128::from(buffer.frames_to_boundary()) * scale - phase;
            let frames = distance.div_ceil(u128::from(source_step(source)));
            if frames <= span.count as u128 {
                // Frame n starts at n/rate, so the first device interval
                // containing that bus frame ends at floor(n*48000/rate)+1.
                let last = span.start + frames - 1;
                let boundary = last * u128::from(OUTPUT_RATE) / u128::from(rate) + 1;
                limit = limit.min((boundary - u128::from(start)) as usize);
            }
        }
        Ok(limit)
    }

    /// Render one interval to clipped interleaved stereo f32 for standalone
    /// use. Cursor and history changes commit only after the render succeeds.
    pub fn render_engine<F>(
        &mut self,
        engine: EngineId,
        frames: usize,
        read: F,
    ) -> Result<RenderedAudio<f32>, Error>
    where
        F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
    {
        let (pcm, events) = self.render_engine_unclipped(engine, frames, read)?;
        Ok((
            pcm.into_iter()
                .map(|sample| sample.clamp(-1.0, 1.0) as f32)
                .collect(),
            events,
        ))
    }

    /// Render one bounded interval as unclipped interleaved stereo at 48 kHz.
    /// A caller mixing several engines or shared output clients clips only
    /// after combining their outputs. Non-finite accumulation is an error.
    pub fn render_engine_unclipped<F>(
        &mut self,
        engine: EngineId,
        frames: usize,
        read: F,
    ) -> Result<RenderedAudio<f64>, Error>
    where
        F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
    {
        self.render_interval(engine, frames, true, read)
            .map_err(|failure| failure.error)
    }

    /// Render a callback-delimited interval with no processing-pass-end
    /// events. Dispatch preparation events first and cap the frame span
    /// using `render_segment_limit`.
    pub fn render_engine_segment_unclipped<F>(
        &mut self,
        engine: EngineId,
        frames: usize,
        read: F,
    ) -> Result<RenderedAudio<f64>, RenderFailure>
    where
        F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
    {
        if frames != self.render_segment_limit(engine, frames)? {
            return Err(
                Error::InvalidCall("the render segment crosses a callback boundary").into(),
            );
        }
        self.render_interval(engine, frames, false, read)
    }

    fn render_interval<F>(
        &mut self,
        engine: EngineId,
        frames: usize,
        pass_end: bool,
        read: F,
    ) -> Result<RenderedAudio<f64>, RenderFailure>
    where
        F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
    {
        if frames > MAX_RENDER_FRAMES {
            return Err(Error::InvalidArg("render span exceeds the bounded quantum").into());
        }
        if !self.engine_clock_running(engine)? || frames == 0 {
            return Ok((vec![0.0; frames * 2], Vec::new()));
        }
        // Hold the engine's scratch locally so voices stay borrowable, and
        // return it even when the render fails partway.
        let mut scratch = std::mem::take(
            &mut self
                .engines
                .get_mut(engine.slot(), engine.generation())
                .expect("running engine")
                .scratch,
        );
        let result = self.render_interval_scratch(engine, frames, pass_end, read, &mut scratch);
        self.engines
            .get_mut(engine.slot(), engine.generation())
            .expect("running engine")
            .scratch = scratch;
        result
    }

    fn render_interval_scratch<F>(
        &mut self,
        engine: EngineId,
        frames: usize,
        pass_end: bool,
        mut read: F,
        scratch: &mut RenderScratch,
    ) -> Result<RenderedAudio<f64>, RenderFailure>
    where
        F: FnMut(u64, &mut [u8]) -> Result<(), Error>,
    {
        let mastering = self.mastering_voice(engine)?;
        // A failed block leaves its partial events behind; the next block
        // starts clean while keeping the allocation.
        scratch.begin_events();
        {
            let state = self
                .engines
                .get(engine.slot(), engine.generation())
                .expect("live engine");
            scratch.sources.clear();
            scratch.sources.extend_from_slice(&state.sources);
            scratch.submixes.clear();
            scratch.submixes.extend_from_slice(&state.submixes);
        }
        // Same stage-then-creation order as `submix_voices`, without a fresh
        // vector per block. The stable sort keeps creation order within a
        // stage; at most 64 submixes exist, so recomputing each key is cheap
        // and avoids the temporary allocation of a cached-key sort.
        scratch.submixes.sort_by_key(|voice| {
            match &self.voice(*voice).expect("live submix").kind {
                VoiceKind::Submix(submix) => submix.stage,
                _ => unreachable!("submix list contains only submix voices"),
            }
        });
        let start = self
            .engines
            .get(engine.slot(), engine.generation())
            .expect("live engine")
            .rendered_frames;
        let end = start
            .checked_add(frames as u64)
            .ok_or(Error::InvalidCall("the audio timeline overflows"))?;
        let submix_count = scratch.submixes.len();
        scratch.bus_order.clear();
        for index in 0..=submix_count {
            let voice = if index < submix_count {
                scratch.submixes[index]
            } else {
                mastering
            };
            let (channels, rate) = self.voice_format(voice)?;
            if index == scratch.buses.len() {
                scratch.buses.push(BusBuffer::default());
            }
            scratch.buses[index].reset(start, end, channels, rate);
            scratch.bus_order.push((voice, index));
        }
        scratch
            .bus_order
            .sort_unstable_by_key(|(voice, _)| (voice.slot(), voice.generation()));
        scratch.staged_indices.clear();
        if scratch.staged.len() < scratch.sources.len() {
            scratch.staged.resize_with(scratch.sources.len(), || None);
        }
        let interpolation = self.interpolation;
        for index in 0..scratch.sources.len() {
            let voice = scratch.sources[index];
            let state = self.voice(voice)?;
            let VoiceKind::Source(source) = &state.kind else {
                return Err(Error::InvalidCall("not a source voice").into());
            };
            if !source.started {
                continue;
            }
            if pass_end && source.callbacks_enabled {
                return Err(Error::InvalidCall(
                    "callback-enabled sources require segmented rendering",
                )
                .into());
            }
            let rate = self.output_rate(state)?;
            let span = FrameSpan::at_rate(start, end, rate);
            let budget = MAX_PLAYBACK_EVENTS
                .checked_sub(scratch.events.len() + usize::from(pass_end))
                .ok_or(Error::OutOfMemory("the playback event budget is exhausted"))?;
            // Stage the source so a failed read leaves every voice
            // unadvanced; the staging storage is reused across blocks.
            let staged = scratch.staged[index].get_or_insert_with(|| source.clone());
            stage_source(staged, source);
            render_source(
                voice,
                staged,
                span.count,
                rate,
                budget,
                interpolation,
                &mut read,
                &mut scratch.source,
            )?;
            for send in &state.sends {
                let destination = bus_index(&scratch.bus_order, send.destination);
                route(
                    &scratch.source.pcm,
                    state.volume,
                    &state.channel_volumes,
                    &send.matrix,
                    &mut scratch.buses[destination].pcm,
                )?;
            }
            for event in &scratch.source.events {
                scratch
                    .events
                    .push((voice, ProcessingEvent::Playback(*event)));
            }
            if pass_end {
                scratch.events.push((voice, ProcessingEvent::PassEnd));
            }
            scratch.staged_indices.push(index);
        }
        for index in 0..submix_count {
            let voice = scratch.submixes[index];
            let state = self.voice(voice)?;
            scratch.buses[index].apply_volume(state.volume)?;
            let output_rate = self.output_rate(state)?;
            let span = FrameSpan::at_rate(start, end, output_rate);
            if !state.sends.is_empty() {
                if scratch.buses[index].rate == output_rate {
                    // Same-rate routing borrows the bus directly.
                    for send in &state.sends {
                        let destination = bus_index(&scratch.bus_order, send.destination);
                        let (bus, target) = buses_pair(&mut scratch.buses, index, destination);
                        route(
                            &bus.pcm,
                            1.0,
                            &state.channel_volumes,
                            &send.matrix,
                            &mut target.pcm,
                        )?;
                    }
                } else {
                    scratch.buses[index].resample_into(
                        output_rate,
                        span,
                        &state.mix_history,
                        &mut scratch.mix,
                    );
                    for send in &state.sends {
                        let destination = bus_index(&scratch.bus_order, send.destination);
                        route(
                            &scratch.mix,
                            1.0,
                            &state.channel_volumes,
                            &send.matrix,
                            &mut scratch.buses[destination].pcm,
                        )?;
                    }
                }
            }
        }
        let mastering_index = submix_count;
        let state = self.voice(mastering)?;
        scratch.buses[mastering_index].apply_volume(state.volume)?;
        let channels = scratch.buses[mastering_index].channels;
        let mut device = Vec::with_capacity(frames * 2);
        if scratch.buses[mastering_index].rate == OUTPUT_RATE {
            fold_device(&scratch.buses[mastering_index].pcm, channels, &mut device)?;
        } else {
            scratch.buses[mastering_index].resample_into(
                OUTPUT_RATE,
                FrameSpan::at_rate(start, end, OUTPUT_RATE),
                &state.mix_history,
                &mut scratch.mix,
            );
            fold_device(&scratch.mix, channels, &mut device)?;
        }
        // Commit in the same all-or-nothing phase as before: the source
        // cursors, then the two-frame bus histories (recorded in place
        // instead of through a per-block clone), then the timeline.
        for &index in &scratch.staged_indices {
            let voice = scratch.sources[index];
            let staged = scratch.staged[index].as_mut().expect("staged source");
            let VoiceKind::Source(current) = &mut self.voice_mut(voice)?.kind else {
                return Err(Error::InvalidCall("not a source voice").into());
            };
            std::mem::swap(current, staged);
        }
        for index in 0..=submix_count {
            let voice = if index < submix_count {
                scratch.submixes[index]
            } else {
                mastering
            };
            {
                let bus = &scratch.buses[index];
                self.voice_mut(voice)?
                    .mix_history
                    .record(bus.span, &bus.pcm, bus.channels);
            }
            scratch.buses[index].trim();
        }
        self.engines
            .get_mut(engine.slot(), engine.generation())
            .expect("live engine")
            .rendered_frames = end;
        Ok((device, scratch.end_events()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY_STEREO: [f32; 4] = [1.0, 0.0, 0.0, 1.0];

    fn ramp(n: usize) -> Vec<f32> {
        (0..n).map(|i| (i as f32 - 37.0) / 91.0).collect()
    }

    #[test]
    fn identity_route_matches_scalar_mix_for_widened_samples() {
        let input = ramp(256);
        let gain = 0.37f32;
        let mut output = vec![0.125; input.len()];
        route(&input, gain, &[1.0, 1.0], &IDENTITY_STEREO, &mut output).unwrap();
        for (index, (out, sample)) in output.iter().zip(&input).enumerate() {
            assert_eq!(
                *out,
                0.125 + f64::from(*sample) * f64::from(gain),
                "sample {index}"
            );
        }
    }

    #[test]
    fn identity_route_keeps_double_precision_submix_semantics() {
        let input: Vec<f64> = ramp(256).into_iter().map(f64::from).collect();
        let mut output = vec![-0.25; input.len()];
        route(&input, 1.0, &[1.0, 1.0], &IDENTITY_STEREO, &mut output).unwrap();
        for (out, sample) in output.iter().zip(&input) {
            assert_eq!(*out, -0.25 + sample);
        }
    }

    #[test]
    fn identity_route_falls_back_for_f64_gain_and_non_finite_inputs() {
        // f64 with a non-unit gain takes the general loop: the fast path
        // must neither assert nor drop the gain.
        let input: Vec<f64> = ramp(128).into_iter().map(f64::from).collect();
        let mut output = vec![1.0; input.len()];
        route(&input, 0.5, &[1.0, 1.0], &IDENTITY_STEREO, &mut output).unwrap();
        for (out, sample) in output.iter().zip(&input) {
            assert_eq!(*out, 1.0 + sample * 0.5);
        }
        // An infinity in a channel the identity matrix does not copy still
        // poisons the general sum (inf * 0 = NaN), so it must not take the
        // fast path and must report the overflow.
        let mut poisoned = vec![1.0f32; 128];
        poisoned[1] = f32::INFINITY;
        let mut output = vec![0.0; poisoned.len()];
        assert!(route(&poisoned, 1.0, &[1.0, 1.0], &IDENTITY_STEREO, &mut output).is_err());
    }
}
