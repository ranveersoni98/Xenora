// SPDX-License-Identifier: GPL-3.0-or-later

//! Counter sampling: per-pass GPU profiling plans and result decoding.
//!
//! Apple exposes hardware performance counters through
//! [`MTLCounterSampleBuffer`](https://developer.apple.com/documentation/metal/mtlcountersamplebuffer),
//! a device-allocated buffer that a render, compute or blit pass writes samples
//! into. A [`MTLCounterSet`](https://developer.apple.com/documentation/metal/mtlcounterset)
//! decides which counters a sample records (timestamps, per-stage utilization
//! or primitive/fragment statistics), and the resolved samples are decoded by
//! the structure type documented for that set:
//! [`MTLCounterResultTimestamp`](https://developer.apple.com/documentation/metal/mtlcounterresulttimestamp),
//! [`MTLCounterResultStageUtilization`](https://developer.apple.com/documentation/metal/mtlcounterresultstageutilization)
//! or
//! [`MTLCounterResultStatistic`](https://developer.apple.com/documentation/metal/mtlcounterresultstatistic).
//!
//! This module implements the GPU-free half of that flow:
//!
//! - [`CounterSet`] selection from the sets a device reports.
//! - [`SamplePlan`], which turns a sample-buffer capacity into one
//!   begin/end index pair per profiled pass.
//! - [`PassSampleIndices`], the four indices of a render-pass sample-buffer
//!   attachment (attach and detach values).
//! - [`CounterSamplingAvailability`], the device capability gate.
//! - Decoders for the three standard result structures, plus [`PassTiming`]
//!   for a timestamp pair.
//!
//! The decoders mirror the SDK structures in `MTLCounters.h` (all fields are
//! `uint64_t`, native endianness, no padding) and treat every counter equal to
//! `MTLCounterErrorValue` as an errored sample rather than a real value.
//!
//! ## Device-facing plan (not implemented in this step)
//!
//! Proving real sampling needs a GPU, and `crates/metal` does not currently
//! enable objc2-metal's `MTLCounters` feature, so no device call is compiled
//! here. A follow-up step would:
//!
//! 1. Add `"MTLCounters"` to the objc2-metal feature list in
//!    `crates/metal/Cargo.toml`.
//! 2. Fill [`CounterSamplingAvailability`] from
//!    `-[MTLDevice counterSets]` (`MTLDevice.h:1158`) and
//!    `-[MTLDevice supportsCounterSampling:]` (`MTLDevice.h:1197`), then call
//!    [`select_counter_set`] and [`CounterSamplingAvailability::render_route`].
//! 3. Create an `MTLCounterSampleBufferDescriptor` (`MTLCounters.h:138`) with
//!    the chosen counter set, `MTLStorageModeShared` (CPU readback requires
//!    shared, see `resolveCounterRange:` at `MTLCounters.h:193`) and a
//!    `sampleCount` from a [`SamplePlan`]; allocate it with
//!    `-[MTLDevice newCounterSampleBufferWithDescriptor:error:]`
//!    (`MTLDevice.h:1169`).
//! 4. Attach it to a render pass descriptor's
//!    `MTLRenderPassSampleBufferAttachmentDescriptor` (`MTLRenderPass.h:236`),
//!    writing the indices from [`PassSampleIndices::whole_pass`], or call
//!    `-[MTLRenderCommandEncoder sampleCountersInBuffer:atSampleIndex:withBarrier:]`
//!    (`MTLRenderCommandEncoder.h:1063`) at draw boundaries. Compute and blit
//!    encoders expose the same sampling method (`MTLComputeCommandEncoder.h:346`,
//!    `MTLBlitCommandEncoder.h:246`).
//! 5. Detach by setting the attachment's sample buffer to nil and every index
//!    to [`MTL_COUNTER_DONT_SAMPLE`] ([`PassSampleIndices::DETACHED`]).
//! 6. After the command buffer completes, call `resolveCounterRange:` and feed
//!    the returned `NSData` bytes to the matching `decode_*_samples` function.

use std::fmt;
use std::mem::size_of;

/// `MTLCounterDontSample`: the index value that omits a sample
/// (`MTLCounters.h:20`, `(NSUInteger)-1`).
pub const MTL_COUNTER_DONT_SAMPLE: usize = usize::MAX;

/// `MTLCounterErrorValue`: the value written for a counter that could not be
/// sampled (`MTLCounters.h:19`, `(uint64_t)~0ULL`).
pub const MTL_COUNTER_ERROR_VALUE: u64 = u64::MAX;

/// The three standard counter sets Apple defines (`MTLCommonCounterSet`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CounterSet {
    /// Only a GPU timestamp per sample.
    Timestamp,
    /// Cycles per stage (vertex, tessellation, fragment, render target).
    StageUtilization,
    /// Invocation and primitive statistics.
    Statistic,
}

/// Counter-set preference for a per-pass profile: stage utilization gives
/// the most useful breakdown, a timestamp is a lighter fallback, and the
/// statistic set is the last resort.
pub const COUNTER_SET_PREFERENCE: [CounterSet; 3] = [
    CounterSet::StageUtilization,
    CounterSet::Timestamp,
    CounterSet::Statistic,
];

impl CounterSet {
    /// The SDK constant that names this set, for logs. The literal
    /// `NSString` value is an implementation detail of the SDK.
    pub const fn sdk_constant(self) -> &'static str {
        match self {
            Self::Timestamp => "MTLCommonCounterSetTimestamp",
            Self::StageUtilization => "MTLCommonCounterSetStageUtilization",
            Self::Statistic => "MTLCommonCounterSetStatistic",
        }
    }

    /// Bytes per resolved sample: the size of the matching
    /// `MTLCounterResult*` structure.
    pub const fn sample_stride(self) -> usize {
        match self {
            Self::Timestamp => size_of::<TimestampSample>(),
            Self::StageUtilization => size_of::<StageUtilizationSample>(),
            Self::Statistic => size_of::<StatisticSample>(),
        }
    }

    /// Byte size of a sample buffer for `sample_count` samples, or `None` on
    /// overflow.
    pub const fn sample_buffer_bytes(self, sample_count: usize) -> Option<usize> {
        self.sample_stride().checked_mul(sample_count)
    }
}

/// Pick the most useful counter set the device reports, in
/// [`COUNTER_SET_PREFERENCE`] order.
pub fn select_counter_set(available: &[CounterSet]) -> Option<CounterSet> {
    COUNTER_SET_PREFERENCE
        .iter()
        .copied()
        .find(|preferred| available.contains(preferred))
}

/// One resolved timestamp sample (`MTLCounterResultTimestamp`,
/// `MTLCounters.h:73`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimestampSample {
    /// GPU time at the sample point, in the GPU's timestamp units. This API
    /// exposes no clock conversion, so treat it as opaque ticks.
    pub timestamp: u64,
}

impl TimestampSample {
    /// Whether the counter is `MTLCounterErrorValue`.
    pub const fn has_error_value(&self) -> bool {
        self.timestamp == MTL_COUNTER_ERROR_VALUE
    }
}

/// One resolved stage-utilization sample
/// (`MTLCounterResultStageUtilization`, `MTLCounters.h:78`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageUtilizationSample {
    pub total_cycles: u64,
    pub vertex_cycles: u64,
    pub tessellation_cycles: u64,
    pub post_tessellation_vertex_cycles: u64,
    pub fragment_cycles: u64,
    pub render_target_cycles: u64,
}

impl StageUtilizationSample {
    /// Whether any counter is `MTLCounterErrorValue`.
    pub const fn has_error_value(&self) -> bool {
        self.total_cycles == MTL_COUNTER_ERROR_VALUE
            || self.vertex_cycles == MTL_COUNTER_ERROR_VALUE
            || self.tessellation_cycles == MTL_COUNTER_ERROR_VALUE
            || self.post_tessellation_vertex_cycles == MTL_COUNTER_ERROR_VALUE
            || self.fragment_cycles == MTL_COUNTER_ERROR_VALUE
            || self.render_target_cycles == MTL_COUNTER_ERROR_VALUE
    }
}

/// One resolved statistic sample (`MTLCounterResultStatistic`,
/// `MTLCounters.h:88`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatisticSample {
    pub tessellation_input_patches: u64,
    pub vertex_invocations: u64,
    pub post_tessellation_vertex_invocations: u64,
    pub clipper_invocations: u64,
    pub clipper_primitives_out: u64,
    pub fragment_invocations: u64,
    pub fragments_passed: u64,
    pub compute_kernel_invocations: u64,
}

impl StatisticSample {
    /// Whether any counter is `MTLCounterErrorValue`.
    pub const fn has_error_value(&self) -> bool {
        self.tessellation_input_patches == MTL_COUNTER_ERROR_VALUE
            || self.vertex_invocations == MTL_COUNTER_ERROR_VALUE
            || self.post_tessellation_vertex_invocations == MTL_COUNTER_ERROR_VALUE
            || self.clipper_invocations == MTL_COUNTER_ERROR_VALUE
            || self.clipper_primitives_out == MTL_COUNTER_ERROR_VALUE
            || self.fragment_invocations == MTL_COUNTER_ERROR_VALUE
            || self.fragments_passed == MTL_COUNTER_ERROR_VALUE
            || self.compute_kernel_invocations == MTL_COUNTER_ERROR_VALUE
    }
}

/// A counter-sampling planning or decoding failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterError {
    /// A sample buffer needs at least one sample.
    ZeroSampleCount,
    /// A pass profile needs begin/end pairs, so the capacity must be even.
    OddSampleCount(usize),
    /// The pass index exceeds the number of pairs in the plan.
    PassOutOfRange { pass: usize, pass_count: usize },
    /// Resolved bytes are not a whole number of samples.
    TruncatedResolvedData { len: usize, stride: usize },
}

impl fmt::Display for CounterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroSampleCount => f.write_str("counter sample count must be non-zero"),
            Self::OddSampleCount(count) => write!(
                f,
                "counter sample count {count} is odd; pass samples come in begin/end pairs"
            ),
            Self::PassOutOfRange { pass, pass_count } => {
                write!(f, "pass {pass} is out of range for {pass_count} passes")
            }
            Self::TruncatedResolvedData { len, stride } => write!(
                f,
                "resolved counter data length {len} is not a multiple of the sample stride {stride}"
            ),
        }
    }
}

impl std::error::Error for CounterError {}

/// Begin/end sample indices for one profiled pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleIndexPair {
    pub begin: usize,
    pub end: usize,
}

impl SampleIndexPair {
    /// The index range covering both samples, suitable for
    /// `resolveCounterRange:`.
    pub const fn resolve_range(self) -> std::ops::RangeInclusive<usize> {
        self.begin..=self.end
    }
}

/// A sample-buffer capacity split into begin/end pairs, one pair per pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplePlan {
    sample_count: usize,
}

impl SamplePlan {
    /// Plan `sample_count` samples as begin/end pairs. The count must be
    /// non-zero and even.
    pub const fn new(sample_count: usize) -> Result<Self, CounterError> {
        if sample_count == 0 {
            return Err(CounterError::ZeroSampleCount);
        }
        if !sample_count.is_multiple_of(2) {
            return Err(CounterError::OddSampleCount(sample_count));
        }
        Ok(Self { sample_count })
    }

    pub const fn sample_count(self) -> usize {
        self.sample_count
    }

    pub const fn pass_count(self) -> usize {
        self.sample_count / 2
    }

    /// The begin/end indices for `pass`, or [`CounterError::PassOutOfRange`].
    pub const fn pass(self, pass: usize) -> Result<SampleIndexPair, CounterError> {
        let pass_count = self.pass_count();
        if pass >= pass_count {
            return Err(CounterError::PassOutOfRange { pass, pass_count });
        }
        Ok(SampleIndexPair {
            begin: pass * 2,
            end: pass * 2 + 1,
        })
    }
}

/// The four sample indices of
/// `MTLRenderPassSampleBufferAttachmentDescriptor` (`MTLRenderPass.h:236`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassSampleIndices {
    pub start_of_vertex: usize,
    pub end_of_vertex: usize,
    pub start_of_fragment: usize,
    pub end_of_fragment: usize,
}

impl PassSampleIndices {
    /// Detached: every index is `MTLCounterDontSample`, so no sample is
    /// taken even if a sample buffer is still set.
    pub const DETACHED: Self = Self {
        start_of_vertex: MTL_COUNTER_DONT_SAMPLE,
        end_of_vertex: MTL_COUNTER_DONT_SAMPLE,
        start_of_fragment: MTL_COUNTER_DONT_SAMPLE,
        end_of_fragment: MTL_COUNTER_DONT_SAMPLE,
    };

    /// Sample the whole pass: `begin` at the start of vertex processing and
    /// `end` at the end of fragment processing, with the two interior stage
    /// boundaries omitted.
    ///
    /// The interior indices must stay `MTLCounterDontSample` on devices
    /// without `MTLCounterSamplingPointAtStageBoundary`, otherwise render
    /// pass creation fails (`MTLRenderPass.h:250-280`).
    pub const fn whole_pass(pair: SampleIndexPair) -> Self {
        Self {
            start_of_vertex: pair.begin,
            end_of_vertex: MTL_COUNTER_DONT_SAMPLE,
            start_of_fragment: MTL_COUNTER_DONT_SAMPLE,
            end_of_fragment: pair.end,
        }
    }

    /// Whether any index is set to take a sample.
    pub const fn is_attached(&self) -> bool {
        self.start_of_vertex != MTL_COUNTER_DONT_SAMPLE
            || self.end_of_vertex != MTL_COUNTER_DONT_SAMPLE
            || self.start_of_fragment != MTL_COUNTER_DONT_SAMPLE
            || self.end_of_fragment != MTL_COUNTER_DONT_SAMPLE
    }
}

/// The sampling points of `MTLCounterSamplingPoint` (`MTLDevice.h:354`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplingPoint {
    /// Stage boundaries of render, compute and blit encoders.
    StageBoundary,
    /// Draw boundaries on a render encoder.
    DrawBoundary,
    /// Dispatch boundaries on a compute encoder.
    DispatchBoundary,
    /// Tile dispatch boundaries.
    TileDispatchBoundary,
    /// Blit boundaries.
    BlitBoundary,
}

/// The device facts that decide whether counter sampling can run. The device
/// layer fills these from `-[MTLDevice counterSets]` and
/// `-[MTLDevice supportsCounterSampling:]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CounterSamplingAvailability {
    /// Whether the device reports any counter set at all.
    pub has_counter_sets: bool,
    pub stage_boundary: bool,
    pub draw_boundary: bool,
    pub dispatch_boundary: bool,
    pub tile_dispatch_boundary: bool,
    pub blit_boundary: bool,
}

/// How a render pass can be sampled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplingRoute {
    /// Attach the sample buffer to the render pass descriptor.
    RenderPassAttachment,
    /// Call `sampleCountersInBuffer:` on the render encoder at draw
    /// boundaries.
    RenderEncoder,
    /// The device cannot sample this pass.
    Unsupported,
}

impl CounterSamplingAvailability {
    pub const fn supports(&self, point: SamplingPoint) -> bool {
        match point {
            SamplingPoint::StageBoundary => self.stage_boundary,
            SamplingPoint::DrawBoundary => self.draw_boundary,
            SamplingPoint::DispatchBoundary => self.dispatch_boundary,
            SamplingPoint::TileDispatchBoundary => self.tile_dispatch_boundary,
            SamplingPoint::BlitBoundary => self.blit_boundary,
        }
    }

    /// Prefer the render-pass attachment route (it needs stage-boundary
    /// support), fall back to encoder sampling at draw boundaries.
    pub const fn render_route(&self) -> SamplingRoute {
        if !self.has_counter_sets {
            SamplingRoute::Unsupported
        } else if self.stage_boundary {
            SamplingRoute::RenderPassAttachment
        } else if self.draw_boundary {
            SamplingRoute::RenderEncoder
        } else {
            SamplingRoute::Unsupported
        }
    }

    /// Whether compute dispatch sampling is possible.
    pub const fn compute_supported(&self) -> bool {
        self.has_counter_sets && self.dispatch_boundary
    }

    /// Whether blit sampling is possible.
    pub const fn blit_supported(&self) -> bool {
        self.has_counter_sets && self.blit_boundary
    }
}

/// A begin/end timestamp pair decoded into elapsed GPU ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassTiming {
    /// Timestamp ticks at the begin sample, or `None` for an error sample.
    pub begin_ticks: Option<u64>,
    /// Timestamp ticks at the end sample, or `None` for an error sample.
    pub end_ticks: Option<u64>,
}

impl PassTiming {
    pub const fn new(begin: TimestampSample, end: TimestampSample) -> Self {
        Self {
            begin_ticks: if begin.has_error_value() {
                None
            } else {
                Some(begin.timestamp)
            },
            end_ticks: if end.has_error_value() {
                None
            } else {
                Some(end.timestamp)
            },
        }
    }

    /// GPU timestamp ticks between the two samples, or `None` when either
    /// sample errored or the end precedes the begin. Timestamps are opaque
    /// GPU ticks; converting them to time needs the GPU clock, which this API
    /// does not expose.
    pub const fn elapsed_ticks(&self) -> Option<u64> {
        let (Some(begin), Some(end)) = (self.begin_ticks, self.end_ticks) else {
            return None;
        };
        end.checked_sub(begin)
    }
}

/// Reads one `MTLCounterResult*` record from resolved bytes.
trait CounterRecord: Copy {
    const STRIDE: usize;

    fn read(bytes: &[u8]) -> Self;
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_ne_bytes(word)
}

fn decode_records<T: CounterRecord>(bytes: &[u8]) -> Result<Vec<T>, CounterError> {
    if !bytes.len().is_multiple_of(T::STRIDE) {
        return Err(CounterError::TruncatedResolvedData {
            len: bytes.len(),
            stride: T::STRIDE,
        });
    }
    Ok(bytes.chunks_exact(T::STRIDE).map(T::read).collect())
}

impl CounterRecord for TimestampSample {
    const STRIDE: usize = size_of::<Self>();

    fn read(bytes: &[u8]) -> Self {
        Self {
            timestamp: read_u64(bytes, 0),
        }
    }
}

impl CounterRecord for StageUtilizationSample {
    const STRIDE: usize = size_of::<Self>();

    fn read(bytes: &[u8]) -> Self {
        Self {
            total_cycles: read_u64(bytes, 0),
            vertex_cycles: read_u64(bytes, 8),
            tessellation_cycles: read_u64(bytes, 16),
            post_tessellation_vertex_cycles: read_u64(bytes, 24),
            fragment_cycles: read_u64(bytes, 32),
            render_target_cycles: read_u64(bytes, 40),
        }
    }
}

impl CounterRecord for StatisticSample {
    const STRIDE: usize = size_of::<Self>();

    fn read(bytes: &[u8]) -> Self {
        Self {
            tessellation_input_patches: read_u64(bytes, 0),
            vertex_invocations: read_u64(bytes, 8),
            post_tessellation_vertex_invocations: read_u64(bytes, 16),
            clipper_invocations: read_u64(bytes, 24),
            clipper_primitives_out: read_u64(bytes, 32),
            fragment_invocations: read_u64(bytes, 40),
            fragments_passed: read_u64(bytes, 48),
            compute_kernel_invocations: read_u64(bytes, 56),
        }
    }
}

/// Decode resolved `MTLCommonCounterSetTimestamp` samples.
pub fn decode_timestamp_samples(bytes: &[u8]) -> Result<Vec<TimestampSample>, CounterError> {
    decode_records(bytes)
}

/// Decode resolved `MTLCommonCounterSetStageUtilization` samples.
pub fn decode_stage_utilization_samples(
    bytes: &[u8],
) -> Result<Vec<StageUtilizationSample>, CounterError> {
    decode_records(bytes)
}

/// Decode resolved `MTLCommonCounterSetStatistic` samples.
pub fn decode_statistic_samples(bytes: &[u8]) -> Result<Vec<StatisticSample>, CounterError> {
    decode_records(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bytes(values: &[u64]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    #[test]
    fn sample_strides_match_the_sdk_structures() {
        assert_eq!(CounterSet::Timestamp.sample_stride(), 8);
        assert_eq!(CounterSet::StageUtilization.sample_stride(), 48);
        assert_eq!(CounterSet::Statistic.sample_stride(), 64);
        assert_eq!(CounterSet::Timestamp.sample_buffer_bytes(4), Some(32));
        assert_eq!(CounterSet::Statistic.sample_buffer_bytes(usize::MAX), None);
    }

    #[test]
    fn counter_set_selection_prefers_the_documented_order() {
        assert_eq!(
            select_counter_set(&[CounterSet::Statistic, CounterSet::StageUtilization]),
            Some(CounterSet::StageUtilization)
        );
        assert_eq!(
            select_counter_set(&[CounterSet::Statistic, CounterSet::Timestamp]),
            Some(CounterSet::Timestamp)
        );
        assert_eq!(
            select_counter_set(&[CounterSet::Statistic]),
            Some(CounterSet::Statistic)
        );
        assert_eq!(select_counter_set(&[]), None);
    }

    #[test]
    fn sample_plan_rejects_zero_and_odd_counts() {
        assert_eq!(SamplePlan::new(0), Err(CounterError::ZeroSampleCount));
        assert_eq!(SamplePlan::new(3), Err(CounterError::OddSampleCount(3)));
        assert_eq!(
            SamplePlan::new(usize::MAX),
            Err(CounterError::OddSampleCount(usize::MAX))
        );
    }

    #[test]
    fn sample_plan_pairs_each_pass() {
        let plan = SamplePlan::new(5 * 2).unwrap();
        assert_eq!(plan.sample_count(), 10);
        assert_eq!(plan.pass_count(), 5);
        assert_eq!(plan.pass(0).unwrap(), SampleIndexPair { begin: 0, end: 1 });
        assert_eq!(plan.pass(4).unwrap(), SampleIndexPair { begin: 8, end: 9 });
        assert_eq!(
            plan.pass(5),
            Err(CounterError::PassOutOfRange {
                pass: 5,
                pass_count: 5
            })
        );
        assert_eq!(
            plan.pass(usize::MAX),
            Err(CounterError::PassOutOfRange {
                pass: usize::MAX,
                pass_count: 5
            })
        );
        assert_eq!(plan.pass(1).unwrap().resolve_range(), 2..=3);
    }

    #[test]
    fn whole_pass_attachment_uses_only_the_outer_boundaries() {
        let pair = SampleIndexPair { begin: 4, end: 5 };
        let indices = PassSampleIndices::whole_pass(pair);
        assert_eq!(indices.start_of_vertex, 4);
        assert_eq!(indices.end_of_vertex, MTL_COUNTER_DONT_SAMPLE);
        assert_eq!(indices.start_of_fragment, MTL_COUNTER_DONT_SAMPLE);
        assert_eq!(indices.end_of_fragment, 5);
        assert!(indices.is_attached());
        assert_eq!(MTL_COUNTER_DONT_SAMPLE, usize::MAX);
    }

    #[test]
    fn detached_attachment_takes_no_samples() {
        assert!(!PassSampleIndices::DETACHED.is_attached());
        assert_eq!(
            PassSampleIndices::DETACHED,
            PassSampleIndices {
                start_of_vertex: MTL_COUNTER_DONT_SAMPLE,
                end_of_vertex: MTL_COUNTER_DONT_SAMPLE,
                start_of_fragment: MTL_COUNTER_DONT_SAMPLE,
                end_of_fragment: MTL_COUNTER_DONT_SAMPLE,
            }
        );
    }

    #[test]
    fn availability_gates_each_sampling_point() {
        let none = CounterSamplingAvailability::default();
        assert!(!none.supports(SamplingPoint::StageBoundary));
        assert_eq!(none.render_route(), SamplingRoute::Unsupported);
        assert!(!none.compute_supported());
        assert!(!none.blit_supported());

        let draw_only = CounterSamplingAvailability {
            has_counter_sets: true,
            draw_boundary: true,
            ..CounterSamplingAvailability::default()
        };
        assert_eq!(draw_only.render_route(), SamplingRoute::RenderEncoder);

        let stage = CounterSamplingAvailability {
            has_counter_sets: true,
            stage_boundary: true,
            ..CounterSamplingAvailability::default()
        };
        assert_eq!(stage.render_route(), SamplingRoute::RenderPassAttachment);

        let no_sets = CounterSamplingAvailability {
            has_counter_sets: false,
            stage_boundary: true,
            blit_boundary: true,
            ..CounterSamplingAvailability::default()
        };
        assert_eq!(no_sets.render_route(), SamplingRoute::Unsupported);
        assert!(!no_sets.blit_supported());

        let full = CounterSamplingAvailability {
            has_counter_sets: true,
            stage_boundary: true,
            draw_boundary: true,
            dispatch_boundary: true,
            tile_dispatch_boundary: true,
            blit_boundary: true,
        };
        assert!(full.supports(SamplingPoint::TileDispatchBoundary));
        assert!(full.compute_supported());
        assert!(full.blit_supported());
    }

    #[test]
    fn timestamp_samples_decode_and_flag_errors() {
        let bytes = sample_bytes(&[100, 250, MTL_COUNTER_ERROR_VALUE]);
        let samples = decode_timestamp_samples(&bytes).unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].timestamp, 100);
        assert_eq!(samples[1].timestamp, 250);
        assert!(!samples[1].has_error_value());
        assert!(samples[2].has_error_value());
        assert!(decode_timestamp_samples(&[]).unwrap().is_empty());
    }

    #[test]
    fn stage_utilization_samples_decode_field_by_field() {
        let bytes = sample_bytes(&[10, 20, 30, 40, 50, 60]);
        let samples = decode_stage_utilization_samples(&bytes).unwrap();
        assert_eq!(
            samples,
            vec![StageUtilizationSample {
                total_cycles: 10,
                vertex_cycles: 20,
                tessellation_cycles: 30,
                post_tessellation_vertex_cycles: 40,
                fragment_cycles: 50,
                render_target_cycles: 60,
            }]
        );
        assert!(!samples[0].has_error_value());

        let errored = sample_bytes(&[1, 2, MTL_COUNTER_ERROR_VALUE, 4, 5, 6]);
        assert!(decode_stage_utilization_samples(&errored).unwrap()[0].has_error_value());
    }

    #[test]
    fn statistic_samples_decode_field_by_field() {
        let bytes = sample_bytes(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let samples = decode_statistic_samples(&bytes).unwrap();
        assert_eq!(
            samples,
            vec![StatisticSample {
                tessellation_input_patches: 1,
                vertex_invocations: 2,
                post_tessellation_vertex_invocations: 3,
                clipper_invocations: 4,
                clipper_primitives_out: 5,
                fragment_invocations: 6,
                fragments_passed: 7,
                compute_kernel_invocations: 8,
            }]
        );
        assert!(!samples[0].has_error_value());
    }

    #[test]
    fn truncated_resolved_data_is_rejected() {
        assert_eq!(
            decode_timestamp_samples(&[0; 7]),
            Err(CounterError::TruncatedResolvedData { len: 7, stride: 8 })
        );
        assert_eq!(
            decode_stage_utilization_samples(&[0; 49]),
            Err(CounterError::TruncatedResolvedData {
                len: 49,
                stride: 48
            })
        );
        assert_eq!(
            decode_statistic_samples(&[0; 65]),
            Err(CounterError::TruncatedResolvedData {
                len: 65,
                stride: 64
            })
        );
    }

    #[test]
    fn pass_timing_subtracts_valid_timestamp_pairs() {
        let begin = TimestampSample { timestamp: 100 };
        let end = TimestampSample { timestamp: 250 };
        let timing = PassTiming::new(begin, end);
        assert_eq!(timing.begin_ticks, Some(100));
        assert_eq!(timing.end_ticks, Some(250));
        assert_eq!(timing.elapsed_ticks(), Some(150));

        let same = PassTiming::new(begin, begin);
        assert_eq!(same.elapsed_ticks(), Some(0));

        let reversed = PassTiming::new(end, begin);
        assert_eq!(reversed.elapsed_ticks(), None);

        let errored = PassTiming::new(
            begin,
            TimestampSample {
                timestamp: MTL_COUNTER_ERROR_VALUE,
            },
        );
        assert_eq!(errored.end_ticks, None);
        assert_eq!(errored.elapsed_ticks(), None);
    }

    #[test]
    fn counter_error_messages_are_specific() {
        assert_eq!(
            CounterError::OddSampleCount(3).to_string(),
            "counter sample count 3 is odd; pass samples come in begin/end pairs"
        );
        assert_eq!(
            CounterError::PassOutOfRange {
                pass: 2,
                pass_count: 1
            }
            .to_string(),
            "pass 2 is out of range for 1 passes"
        );
    }
}
