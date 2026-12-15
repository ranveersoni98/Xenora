// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded 48 kHz stereo output for Apple Silicon and deterministic offline tests.
//! The producer supplies already mixed samples; playback never accesses guest memory.

#![deny(missing_docs)]

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::{AudioOutput, RealtimeAudio};

/// Sample rate of the mixer output accepted by both sinks.
pub const SAMPLE_RATE: u32 = 48_000;
/// Number of interleaved output channels.
pub const CHANNELS: usize = 2;
/// Queue capacity in stereo frames (about 170 ms at 48 kHz).
pub const DEFAULT_CAPACITY_FRAMES: usize = 8192;
/// Maximum permitted queue capacity in stereo frames.
pub const MAX_CAPACITY_FRAMES: usize = 65_536;

/// Upper bounds (nanoseconds) of the first seven native callback-duration
/// buckets in [`AudioDiagnostics::callback_duration_buckets`]. A duration
/// lands in the first bucket whose bound it is strictly below; durations at
/// or above the last bound fall in the eighth (overflow) bucket. A 512-frame
/// buffer at 48 kHz spans about 10.7 ms, so the last bound is the point at
/// which a callback consumes a whole typical buffer period.
pub const CALLBACK_DURATION_BUCKET_UPPER_NS: [u64; 7] = [
    1_000,      // 1 µs
    10_000,     // 10 µs
    100_000,    // 100 µs
    500_000,    // 500 µs
    1_000_000,  // 1 ms
    5_000_000,  // 5 ms
    10_000_000, // 10 ms
];

/// Number of native callback-duration buckets (seven bounded, one overflow).
pub const CALLBACK_DURATION_BUCKETS: usize = CALLBACK_DURATION_BUCKET_UPPER_NS.len() + 1;

/// Whether opt-in audio measurement is enabled (`XENORA_AUDIO_TRACE=1` or
/// `XENORA_XAUDIO2_LOG=1`, read once per process on first use, mirroring the env-gated tracing in
/// the Metal archive path). When disabled, the native callback performs no
/// timing calls, no signpost emission and no xrun logging; see the native
/// module for the overhead contract. The gate is latched, so setting the
/// variable after the first audio callback has no effect in this process.
pub(crate) fn audio_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    // `XENORA_XAUDIO2_LOG=1` also latches measurement on, so the loader's
    // sampled periodic mixer line can carry real callback-duration buckets
    // and underrun counts instead of zeroes (without it, buckets stay zero
    // by design and the line would only prove the producer side ran).
    *ENABLED.get_or_init(|| {
        std::env::var("XENORA_AUDIO_TRACE").as_deref() == Ok("1") || xaudio2_log_enabled()
    })
}

/// Whether sampled XAudio2-chain logging is enabled (`XENORA_XAUDIO2_LOG=1`,
/// read once per process). The loader service gates its `[xaudio2]` traces
/// on the same variable; this crate-visible copy gates the native
/// callback's negotiated-format and sampled xrun lines.
pub(crate) fn xaudio2_log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("XENORA_XAUDIO2_LOG").as_deref() == Ok("1"))
}

/// Bucket index for a native callback duration in nanoseconds (documented
/// on [`CALLBACK_DURATION_BUCKET_UPPER_NS`]).
pub(crate) fn callback_duration_bucket(duration_ns: u64) -> usize {
    CALLBACK_DURATION_BUCKET_UPPER_NS
        .iter()
        .position(|&upper| duration_ns < upper)
        .unwrap_or(CALLBACK_DURATION_BUCKETS - 1)
}

/// Error returned by queue validation or native device setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    /// A stereo sample slice had an odd sample count.
    IncompleteFrame,
    /// The queue size must be a power of two and bounded.
    InvalidCapacity,
    /// Audio samples must be finite.
    NonFiniteSample,
    /// No matching Core Audio output unit was found.
    DeviceUnavailable,
    /// The dedicated driver thread could not be started or stopped unexpectedly.
    DriverStopped,
    /// The native driver did not finish a control operation before its deadline.
    DriverTimeout,
    /// The native operation returned an OSStatus error.
    Native {
        /// The operation that failed.
        operation: &'static str,
        /// Core Audio status value.
        status: i32,
    },
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompleteFrame => write!(f, "audio needs complete stereo frames"),
            Self::InvalidCapacity => {
                write!(f, "audio queue capacity must be a bounded power of two")
            }
            Self::NonFiniteSample => write!(f, "audio samples must be finite"),
            Self::DeviceUnavailable => write!(f, "no native audio output unit is available"),
            Self::DriverStopped => write!(f, "the native audio driver is unavailable"),
            Self::DriverTimeout => write!(f, "the native audio driver did not respond in time"),
            Self::Native { operation, status } => {
                write!(f, "{operation} failed (OSStatus {status})")
            }
        }
    }
}

impl std::error::Error for AudioError {}

/// Monotonic queue counters, sampled independently across producer and consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDiagnostics {
    /// Frames accepted from the producer.
    pub submitted_frames: u64,
    /// Frames copied from the queue to output.
    pub rendered_frames: u64,
    /// Requested output frames filled with silence because the queue was empty.
    pub underrun_frames: u64,
    /// Renders (native callbacks or offline pulls) that filled at least one
    /// requested frame with silence. Unlike `underrun_frames`, which counts
    /// frames, this counts events: one per starved render however many
    /// frames it missed.
    pub underrun_events: u64,
    /// Frames offered beyond the queue capacity.
    pub rejected_frames: u64,
    /// Native render-callback durations bucketed by
    /// [`CALLBACK_DURATION_BUCKET_UPPER_NS`]. Only updated while
    /// `XENORA_AUDIO_TRACE=1`/`XENORA_XAUDIO2_LOG=1` measurement is latched on; all zeros otherwise
    /// (and always zero for the offline sink, which has no device callback).
    pub callback_duration_buckets: [u64; CALLBACK_DURATION_BUCKETS],
}

struct Shared {
    // Each atomic slot is a pair of f32 bit patterns. No allocation or lock is
    // needed on the consumer side, and no slice aliases producer storage.
    slots: Box<[AtomicU64]>,
    read: AtomicUsize,
    write: AtomicUsize,
    submitted: AtomicU64,
    rendered: AtomicU64,
    underrun: AtomicU64,
    underrun_events: AtomicU64,
    rejected: AtomicU64,
    callback_buckets: [AtomicU64; CALLBACK_DURATION_BUCKETS],
}

impl Shared {
    fn capacity(&self) -> usize {
        self.slots.len()
    }

    fn diagnostics(&self) -> AudioDiagnostics {
        AudioDiagnostics {
            submitted_frames: self.submitted.load(Ordering::Relaxed),
            rendered_frames: self.rendered.load(Ordering::Relaxed),
            underrun_frames: self.underrun.load(Ordering::Relaxed),
            underrun_events: self.underrun_events.load(Ordering::Relaxed),
            rejected_frames: self.rejected.load(Ordering::Relaxed),
            callback_duration_buckets: std::array::from_fn(|index| {
                self.callback_buckets[index].load(Ordering::Relaxed)
            }),
        }
    }
}

/// Stereo ring buffer which can be split into one producer and one consumer.
/// Both endpoints are movable between threads but cannot be cloned.
pub struct AudioRing(Arc<Shared>);

impl AudioRing {
    /// Allocate a queue with a bounded power-of-two frame capacity.
    pub fn new(capacity_frames: usize) -> Result<Self, AudioError> {
        if !capacity_frames.is_power_of_two() || capacity_frames > MAX_CAPACITY_FRAMES {
            return Err(AudioError::InvalidCapacity);
        }
        Ok(Self(Arc::new(Shared {
            slots: (0..capacity_frames).map(|_| AtomicU64::new(0)).collect(),
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            submitted: AtomicU64::new(0),
            rendered: AtomicU64::new(0),
            underrun: AtomicU64::new(0),
            underrun_events: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            callback_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        })))
    }

    /// Consume the ring and transfer its unique producer and consumer endpoints.
    pub fn split(self) -> (AudioProducer, AudioConsumer) {
        (AudioProducer(self.0.clone()), AudioConsumer(self.0))
    }
}

/// The single producer of interleaved stereo frames.
pub struct AudioProducer(Arc<Shared>);

impl AudioProducer {
    /// Submit whole finite stereo frames, returning the accepted frame count.
    /// When the queue fills, excess frames are explicitly left unaccepted.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        if !samples.len().is_multiple_of(CHANNELS) {
            return Err(AudioError::IncompleteFrame);
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(AudioError::NonFiniteSample);
        }
        let shared = &self.0;
        let write = shared.write.load(Ordering::Relaxed);
        let read = shared.read.load(Ordering::Acquire);
        let offered = samples.len() / CHANNELS;
        let accepted = offered.min(shared.capacity() - write.wrapping_sub(read));
        let mask = shared.capacity() - 1;
        for (offset, frame) in samples
            .as_chunks::<CHANNELS>()
            .0
            .iter()
            .take(accepted)
            .enumerate()
        {
            let bits = u64::from(frame[0].to_bits()) | (u64::from(frame[1].to_bits()) << 32);
            shared.slots[write.wrapping_add(offset) & mask].store(bits, Ordering::Relaxed);
        }
        shared
            .write
            .store(write.wrapping_add(accepted), Ordering::Release);
        shared
            .submitted
            .fetch_add(accepted as u64, Ordering::Relaxed);
        shared
            .rejected
            .fetch_add((offered - accepted) as u64, Ordering::Relaxed);
        Ok(accepted)
    }

    /// Frames currently queued, as observed by the producer.
    pub fn queued_frames(&self) -> usize {
        self.0
            .write
            .load(Ordering::Relaxed)
            .wrapping_sub(self.0.read.load(Ordering::Acquire))
    }

    /// Currently available space in frames.
    pub fn free_frames(&self) -> usize {
        self.0.capacity() - self.queued_frames()
    }

    /// Snapshot playback and queue counters.
    pub fn diagnostics(&self) -> AudioDiagnostics {
        self.0.diagnostics()
    }
}

/// The single consumer of interleaved stereo frames.
pub struct AudioConsumer(Arc<Shared>);

impl AudioConsumer {
    /// Pull a whole number of frames into the given output and fill missing
    /// frames with silence. Return the number of frames drawn from the queue.
    pub fn render_interleaved(&mut self, output: &mut [f32]) -> Result<usize, AudioError> {
        if !output.len().is_multiple_of(CHANNELS) {
            return Err(AudioError::IncompleteFrame);
        }
        Ok(self.render(output, |sample| sample))
    }

    // Used by the native owner after producer submission has been closed.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn queued_frames(&self) -> usize {
        let read = self.0.read.load(Ordering::Acquire);
        self.0.write.load(Ordering::Acquire).wrapping_sub(read)
    }

    // Every output slot is initialized. The native callback can render directly
    // into MaybeUninit<f32>, while ordinary callers use initialized f32 slices.
    fn render<T: Copy>(&self, output: &mut [T], convert: impl Fn(f32) -> T) -> usize {
        let shared = &self.0;
        let read = shared.read.load(Ordering::Relaxed);
        let write = shared.write.load(Ordering::Acquire);
        let requested = output.len() / CHANNELS;
        let copied = requested.min(write.wrapping_sub(read));
        let mask = shared.capacity() - 1;
        let (available, silence) = output.as_chunks_mut::<CHANNELS>().0.split_at_mut(copied);
        for (offset, frame) in available.iter_mut().enumerate() {
            let bits = shared.slots[read.wrapping_add(offset) & mask].load(Ordering::Relaxed);
            frame[0] = convert(f32::from_bits(bits as u32));
            frame[1] = convert(f32::from_bits((bits >> 32) as u32));
        }
        silence.fill([convert(0.0); CHANNELS]);
        shared
            .read
            .store(read.wrapping_add(copied), Ordering::Release);
        shared.rendered.fetch_add(copied as u64, Ordering::Relaxed);
        shared
            .underrun
            .fetch_add((requested - copied) as u64, Ordering::Relaxed);
        if copied < requested {
            // One event per starved render, however many frames it missed.
            // This branch is the common (fed) path's only added cost: a
            // predictable comparison on values already in registers, and a
            // relaxed increment only when an underrun actually occurs.
            shared.underrun_events.fetch_add(1, Ordering::Relaxed);
        }
        copied
    }

    /// Cumulative starved-render count ([`AudioDiagnostics::underrun_events`]).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn underrun_events(&self) -> u64 {
        self.0.underrun_events.load(Ordering::Relaxed)
    }

    /// Record one native callback duration. Called by the native render
    /// callback only while measurement is enabled; one relaxed increment of
    /// the selected bucket, no allocation or locking.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn record_callback_duration_ns(&self, duration_ns: u64) {
        let bucket = callback_duration_bucket(duration_ns);
        self.0.callback_buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }
}

/// A headless sink using exactly the same ring and consumer as native output.
pub struct OfflineAudioSink {
    producer: AudioProducer,
    consumer: AudioConsumer,
}

impl OfflineAudioSink {
    /// Allocate the default-size stereo ring.
    pub fn new() -> Self {
        let (producer, consumer) = AudioRing::new(DEFAULT_CAPACITY_FRAMES)
            .expect("the default audio capacity is valid")
            .split();
        Self { producer, consumer }
    }

    /// Submit complete stereo frames, returning the accepted count.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        self.producer.push_interleaved(samples)
    }

    /// Pull frames into the output and fill missing frames with silence.
    pub fn render_interleaved(&mut self, output: &mut [f32]) -> Result<usize, AudioError> {
        self.consumer.render_interleaved(output)
    }

    /// Count queued frames.
    pub fn queued_frames(&self) -> usize {
        self.producer.queued_frames()
    }

    /// Count available frame slots.
    pub fn free_frames(&self) -> usize {
        self.producer.free_frames()
    }

    /// Snapshot playback counters.
    pub fn diagnostics(&self) -> AudioDiagnostics {
        self.producer.diagnostics()
    }
}

impl Default for OfflineAudioSink {
    fn default() -> Self {
        Self::new()
    }
}

/// Linear interpolation between two finite samples.
/// Finite fractions are clamped to 0..=1, and nonfinite input yields NaN.
pub fn interpolate_linear(left: f32, right: f32, fraction: f32) -> f32 {
    if ![left, right, fraction]
        .iter()
        .all(|sample| sample.is_finite())
    {
        return f32::NAN;
    }
    let fraction = f64::from(fraction.clamp(0.0, 1.0));
    let (left, right) = (f64::from(left), f64::from(right));
    (left * (1.0 - fraction) + right * fraction) as f32
}

/// Bounded four-point Catmull–Rom interpolation between p1 and p2.
/// The result stays between the two segment endpoints even when p0 or p3
/// would otherwise cause overshoot. Finite fractions are clamped to 0..=1.
/// Nonfinite input yields NaN.
pub fn interpolate_cubic(p0: f32, p1: f32, p2: f32, p3: f32, fraction: f32) -> f32 {
    if ![p0, p1, p2, p3, fraction]
        .iter()
        .all(|sample| sample.is_finite())
    {
        return f32::NAN;
    }
    let fraction = f64::from(fraction.clamp(0.0, 1.0));
    if fraction == 0.0 {
        return p1;
    }
    if fraction == 1.0 {
        return p2;
    }
    // Widen before multiplying by the polynomial's constants. Even finite
    // f32 endpoint samples can overflow these intermediate coefficients.
    let [p0, p1, p2, p3] = [p0, p1, p2, p3].map(f64::from);
    let a = 0.5 * (-p0 + 3.0 * p1 - 3.0 * p2 + p3);
    let b = 0.5 * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3);
    let c = 0.5 * (p2 - p0);
    let sample = ((a * fraction + b) * fraction + c) * fraction + p1;
    sample.clamp(p1.min(p2), p1.max(p2)) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_duration_buckets_are_strictly_below_each_upper_bound() {
        assert_eq!(callback_duration_bucket(0), 0);
        assert_eq!(callback_duration_bucket(999), 0);
        assert_eq!(callback_duration_bucket(1_000), 1);
        assert_eq!(callback_duration_bucket(9_999), 1);
        assert_eq!(callback_duration_bucket(10_000), 2);
        assert_eq!(callback_duration_bucket(500_000), 4);
        assert_eq!(callback_duration_bucket(1_000_000), 5);
        assert_eq!(callback_duration_bucket(5_000_000), 6);
        assert_eq!(callback_duration_bucket(9_999_999), 6);
        assert_eq!(callback_duration_bucket(10_000_000), 7);
        assert_eq!(callback_duration_bucket(u64::MAX), 7);
    }

    #[test]
    fn underrun_events_count_starved_renders_not_frames() {
        let mut sink = OfflineAudioSink::new();
        let mut output = [0.0; 6];
        // Fully starved render of 3 frames: 3 underrun frames, 1 event.
        assert_eq!(sink.render_interleaved(&mut output), Ok(0));
        assert_eq!(sink.diagnostics().underrun_frames, 3);
        assert_eq!(sink.diagnostics().underrun_events, 1);
        // One fed frame then a 2-frame-short render: +2 frames, +1 event.
        assert_eq!(sink.push_interleaved(&[0.25, -0.25]), Ok(1));
        assert_eq!(sink.render_interleaved(&mut output), Ok(1));
        assert_eq!(sink.diagnostics().underrun_frames, 5);
        assert_eq!(sink.diagnostics().underrun_events, 2);
        // Fully fed render adds no event; offline sink never times callbacks.
        assert_eq!(sink.push_interleaved(&[0.0; 6]), Ok(3));
        assert_eq!(sink.render_interleaved(&mut output), Ok(3));
        assert_eq!(sink.diagnostics().underrun_events, 2);
        assert_eq!(
            sink.diagnostics().callback_duration_buckets,
            [0; CALLBACK_DURATION_BUCKETS]
        );
        // Zero-frame render is not an underrun event.
        assert_eq!(sink.render_interleaved(&mut []), Ok(0));
        assert_eq!(sink.diagnostics().underrun_events, 2);
    }
}
