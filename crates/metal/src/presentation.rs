// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::Message;
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSDictionary, NSString};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandBufferStatus,
    MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLDrawable, MTLFunction, MTLLoadAction,
    MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResidencySet,
    MTLResource, MTLResourceOptions, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use xenora_texture::{FilterMode, SamplerDesc};

use crate::compute::{
    MetalError, NativeCompute, check_command_status, compile_options, find_function,
};
use crate::frame::compile_static_library;
use crate::metalfx::{
    MetalFxLanczosConfig, MetalFxLanczosPrepared, MetalFxLanczosStage, MetalFxMode, MetalFxRoute,
    MetalFxSpatialConfig, MetalFxSpatialPrepared, MetalFxSpatialStage, macos_version,
    metalfx_route, spatial_supported_input_format,
};
use crate::resources::{refresh_detached_residency_keepalive, residency_refresh_due};
use crate::sampler::MetalSampler;

/// Maximum width or height accepted by the bounded presentation contract.
pub const MAX_PRESENT_DIMENSION: usize = 4096;
/// Default native Metal presentation width (720p, 16:9).
pub const DEFAULT_PRESENT_WIDTH: usize = 1280;
/// Default native Metal presentation height (720p, 16:9).
pub const DEFAULT_PRESENT_HEIGHT: usize = 720;
/// High-quality native Metal presentation width (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_WIDTH: usize = 2560;
/// High-quality native Metal presentation height (1440p QHD, 16:9).
pub const HIGH_QUALITY_PRESENT_HEIGHT: usize = 1440;
/// Maximum number of submitted frames that may be incomplete at once.
pub const MAX_PRESENT_FRAMES_IN_FLIGHT: usize = 3;
/// Default frames-in-flight limit when
/// `XENORA_PRESENT_FRAMES_IN_FLIGHT` is unset: 2, one below the
/// drawable pool depth. The pool stays at
/// [`MAX_PRESENT_FRAMES_IN_FLIGHT`] (3) regardless, decoupling GPU
/// retirement (bounded by this limit) from display recycling
/// (bounded by the pool), so a drawable is always available outside
/// the GPU-in-flight set without surrendering a frame of latency to
/// a deeper pipeline. The env override still accepts exactly 2 or 3.
pub const DEFAULT_PRESENT_FLIGHT_LIMIT: usize = 2;
/// The pixel format used by the headless texture ring.
///
/// # Color contract (canonical statement for the present chain)
///
/// Xenora has exactly two color rules, and every format mapping in
/// `resources.rs`, `render_parts/prepared_types.rs` and this file follows
/// them:
///
/// 1. **DXGI-tagged textures keep DXGI semantics.** `RGBA8Unorm` /
///    `BGRA8Unorm` (DXGI 28/87) are linear byte containers: sampling
///    returns `byte / 255` unchanged. `RGBA8Unorm_sRGB` /
///    `BGRA8Unorm_sRGB` (DXGI 29/91) are sRGB-encoded: sampling decodes
///    to linear in hardware and rendering into them encodes linear back
///    to sRGB bytes. Alpha is never converted. Changing either mapping
///    would change values guest shaders sample, so neither is changed.
/// 2. **The final presented frame is a display-encoded sRGB byte image,
///    transported byte-exactly.** CPU frame bytes are uploaded into
///    non-sRGB `RGBA8Unorm` source/ring textures (rule 1: identity on
///    sample), pass through the present quad or blit into the non-sRGB
///    `BGRA8Unorm` drawable (identity on write), and only the
///    `CAMetalLayer.colorspace` declaration marks those bytes as sRGB
///    for WindowServer color matching. The layer format therefore stays
///    `BGRA8Unorm`: switching it to `BGRA8Unorm_sRGB` would make the
///    quad encode linear to sRGB and change every presented byte.
///
/// Known gap, by design of rule 2: sampling a genuine `_sRGB` guest
/// texture (DXGI 29/91) through the present quad decodes it to linear
/// and stores those linear values into the non-sRGB drawable, which is
/// then displayed tagged as sRGB — too dark. No current caller does
/// this (the texture-present caller forwards DXGI 28 sources only, and
/// the bytes path uploads already-encoded bytes), and fixing it needs
/// an sRGB present pipeline, so it is documented here rather than
/// papered over. Guest-internal sampling of 29 textures is unaffected
/// and remains exact under rule 1.
pub const PRESENT_PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::RGBA8Unorm;
/// CAMetalLayer supports BGRA8Unorm for ordinary 8-bit native display.
/// Non-sRGB on purpose: see the color contract on
/// [`PRESENT_PIXEL_FORMAT`]. The sRGB tagging lives in
/// `CAMetalLayer.colorspace`, set at layer construction.
const LAYER_PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
const PRESENT_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
/// Slice for one CPU hold of the previous frame's shared event while
/// acquiring the next frame (see `hold_previous_frame_on_cpu`). Mirrors
/// the timeline scheduler's 10 ms dependency poll.
const PREVIOUS_FRAME_POLL_MS: u64 = 10;
/// Total budget for one CPU hold of the previous frame's shared event.
/// The hold is bounded by the same 1 s budget as `wait_for_frame` and
/// the `nextDrawable` timeout: every wait on the acquire path then
/// fails with an explicit, retryable error instead of blocking the
/// acquiring (window / display-link / submit) thread indefinitely.
/// Expiring the budget is safe here because no command buffer or GPU
/// event wait exists yet when the hold runs: the acquire has consumed
/// no sequence number, so a later retry observes the signal whenever
/// the producer lands, however long it ultimately takes.
const PREVIOUS_FRAME_HOLD_TIMEOUT: Duration = PRESENT_WAIT_TIMEOUT;
/// Number of `PREVIOUS_FRAME_POLL_MS` slices in
/// [`PREVIOUS_FRAME_HOLD_TIMEOUT`] (100 at the current constants).
const PREVIOUS_FRAME_MAX_SLICES: u64 =
    (PREVIOUS_FRAME_HOLD_TIMEOUT.as_millis() / PREVIOUS_FRAME_POLL_MS as u128) as u64;
/// Minimum on-glass duration requested by the opt-in 30 Hz timed
/// present (`XENORA_PRESENT_30HZ_PACING`): `presentDrawable:
/// afterMinimumDuration:` holds each drawable for at least this long,
/// i.e. 33⅓ ms — the guest's 33,333 µs frame constant, not Xenora's
/// 16,667 µs (60 Hz) default frame interval, which lives loader-side.
const TIMED_PACING_30HZ_MIN_PRESENT_DURATION_SECS: f64 = 1.0 / 30.0;

const PRESENT_SHADER_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

struct PresentVarying {
    float4 position [[position]];
    float2 uv;
};

vertex PresentVarying xenora_present_vertex(uint vertex_id [[vertex_id]]) {
    float2 pos = float2(
        (vertex_id == 1) ? 3.0f : -1.0f,
        (vertex_id == 2) ? -3.0f : 1.0f
    );
    float2 uv = float2(
        (vertex_id == 1) ? 2.0f : 0.0f,
        (vertex_id == 2) ? 2.0f : 0.0f
    );
    PresentVarying out;
    out.position = float4(pos, 0.0f, 1.0f);
    out.uv = uv;
    return out;
}

fragment float4 xenora_present_fragment(
    PresentVarying in [[stage_in]],
    texture2d<float> source [[texture(0)]],
    sampler samp [[sampler(0)]])
{
    return source.sample(samp, in.uv);
}

static float3 xenora_linear_to_srgb(float3 linear) {
    float3 c = clamp(linear, 0.0f, 1.0f);
    float3 low = c * 12.92f;
    float3 high = 1.055f * pow(c, float3(1.0f / 2.4f)) - 0.055f;
    return select(high, low, c <= 0.0031308f);
}

fragment float4 xenora_present_fragment_srgb(
    PresentVarying in [[stage_in]],
    texture2d<float> source [[texture(0)]],
    sampler samp [[sampler(0)]])
{
    float4 c = source.sample(samp, in.uv);
    return float4(xenora_linear_to_srgb(c.rgb), c.a);
}
";

/// Standard 16:9 native Metal presentation presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationPreset {
    /// 1280 x 720 (16:9), default.
    P720,
    /// 1920 x 1080 (16:9).
    P1080,
    /// 2560 x 1440 (16:9), high-quality mode.
    P1440,
}

impl PresentationPreset {
    pub const fn extent(self) -> (usize, usize) {
        match self {
            Self::P720 => (DEFAULT_PRESENT_WIDTH, DEFAULT_PRESENT_HEIGHT),
            Self::P1080 => (1920, 1080),
            Self::P1440 => (HIGH_QUALITY_PRESENT_WIDTH, HIGH_QUALITY_PRESENT_HEIGHT),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "720p" => Some(Self::P720),
            "1080p" => Some(Self::P1080),
            "1440p" => Some(Self::P1440),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
        }
    }
}

/// Target native Metal output resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationResolution {
    Preset(PresentationPreset),
    Custom { width: usize, height: usize },
}

impl Default for PresentationResolution {
    fn default() -> Self {
        Self::Preset(PresentationPreset::P720)
    }
}

impl PresentationResolution {
    pub const fn extent(self) -> (usize, usize) {
        match self {
            Self::Preset(preset) => preset.extent(),
            Self::Custom { width, height } => (width, height),
        }
    }

    pub fn validate(self) -> Result<(), MetalError> {
        let (width, height) = self.extent();
        validate_present_extent(width, height)
    }

    /// Presets maintain a 16:9 aspect ratio; custom extents preserve 16:9 if
    /// their requested dimensions already match 16:9, otherwise filling the
    /// explicit custom bounds.
    pub const fn aspect_ratio(self) -> Option<(usize, usize)> {
        let (width, height) = self.extent();
        match self {
            Self::Preset(_) => Some((16, 9)),
            Self::Custom { .. } if is_16_by_9(width, height) => Some((16, 9)),
            Self::Custom { .. } => None,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Preset(preset) => preset.name().to_owned(),
            Self::Custom { width, height } => format!("{width}x{height}"),
        }
    }
}

/// True when `width:height` equals 16:9 exactly.
///
/// Tested by divisibility rather than `width * 9 == height * 16`: 16 and 9
/// are coprime, so a 16:9 extent is exactly `width = 16k`, `height = 9k`
/// for one integer `k`. The product form overflows (`usize`) for large
/// extents, which panics in a debug build; callers may pass unvalidated
/// values (the CLI parses `--width`/`--height` as `usize` and calls this
/// before its `1..=4096` range check).
pub const fn is_16_by_9(width: usize, height: usize) -> bool {
    width > 0 && height > 0 && width % 16 == 0 && height % 9 == 0 && width / 16 == height / 9
}

/// Compute a centered letterboxed/pillarboxed rectangle `(x, y, width, height)`
/// maintaining `aspect_num:aspect_den` inside `dst_width x dst_height`.
pub fn fit_aspect_rect(
    dst_width: usize,
    dst_height: usize,
    aspect_num: usize,
    aspect_den: usize,
) -> (usize, usize, usize, usize) {
    if dst_width == 0 || dst_height == 0 || aspect_num == 0 || aspect_den == 0 {
        return (0, 0, dst_width, dst_height);
    }
    let lhs = dst_width.saturating_mul(aspect_den);
    let rhs = dst_height.saturating_mul(aspect_num);
    if lhs == rhs {
        (0, 0, dst_width, dst_height)
    } else if lhs > rhs {
        let fitted_w = (dst_height.saturating_mul(aspect_num) / aspect_den).max(1);
        let x = (dst_width - fitted_w) / 2;
        (x, 0, fitted_w, dst_height)
    } else {
        let fitted_h = (dst_width.saturating_mul(aspect_den) / aspect_num).max(1);
        let y = (dst_height - fitted_h) / 2;
        (0, y, dst_width, fitted_h)
    }
}

/// Convert Cocoa logical view points and `backingScaleFactor` to bounded Metal
/// drawable pixels, preserving aspect ratio if scaled down to fit
/// [`MAX_PRESENT_DIMENSION`].
pub fn retina_drawable_extent(
    logical_width: f64,
    logical_height: f64,
    backing_scale: f64,
) -> (usize, usize) {
    if !logical_width.is_finite()
        || !logical_height.is_finite()
        || logical_width <= 0.0
        || logical_height <= 0.0
    {
        return (0, 0);
    }
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale
    } else {
        1.0
    };
    let mut px_w = (logical_width * scale).round().max(1.0);
    let mut px_h = (logical_height * scale).round().max(1.0);
    let max_dim = MAX_PRESENT_DIMENSION as f64;
    if px_w > max_dim || px_h > max_dim {
        let shrink = (max_dim / px_w).min(max_dim / px_h);
        px_w = (px_w * shrink).floor().max(1.0);
        px_h = (px_h * shrink).floor().max(1.0);
    }
    (px_w as usize, px_h as usize)
}

/// Sampling filter applied when scaling an independent guest render target to
/// the native presentation surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpscaleFilter {
    Bilinear,
    Nearest,
}

/// Descriptor for a single presentation upscale/composite pass.
///
/// Captures source extent, destination extent, viewport rectangle, filter mode,
/// frame sequence, temporal jitter, and frame delta time so future MetalFX
/// temporal upscaling (`MTLFXTemporalScaler`) and frame interpolation stages
/// can consume it without changing guest or CLI callers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentationStageDesc {
    pub source_extent: (usize, usize),
    pub target_extent: (usize, usize),
    pub viewport: (usize, usize, usize, usize),
    pub filter: UpscaleFilter,
    pub sequence: u64,
    pub temporal_jitter: [f32; 2],
    pub delta_time_ns: u64,
}

/// Extension trait for optional native post-processing / future MetalFX
/// temporal upscaling or frame interpolation stages.
pub trait PresentationPostProcessor: Send + Sync {
    fn name(&self) -> &'static str;
    fn prepare(&mut self, stage: &PresentationStageDesc) -> Result<(), MetalError>;
    /// MetalFX mode this processor represents. The hook itself cannot
    /// encode, so presenters read the mode back here and drive the real
    /// spatial encode stage themselves. Default `Off`.
    fn metalfx_mode(&self) -> MetalFxMode {
        MetalFxMode::Off
    }
}

/// Bounded resource-reuse and frame-timing metrics collected by [`MetalPresenter`].
///
/// The `*_present*` fields are measured on glass: they come from the
/// drawable presented handler (`MTLDrawable.presentedTime`, host time in
/// seconds on the `CACurrentMediaTime` timebase), not from submission.
/// They stay zero in headless mode and until the first presented handler
/// fires, and they lag in-flight frames until their handlers run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PresentationStats {
    pub frames_submitted: u64,
    /// Submitted frames that actually encoded a MetalFX spatial pass.
    pub spatial_encoded_frames: u64,
    /// Submitted spatial requests handled by conventional scaling.
    pub spatial_bypassed_frames: u64,
    /// Submitted frames that actually encoded a MetalFX temporal pass
    /// via an installed [`TemporalScalerStage`].
    pub temporal_encoded_frames: u64,
    /// Submitted `Temporal`-mode texture frames carrying temporal packet
    /// inputs that were presented conventionally instead (incomplete
    /// inputs, no stage installed, live resize, or a stage refusal).
    pub temporal_bypassed_frames: u64,
    /// Submitted frames that actually encoded an MPS Lanczos pass
    /// (downscale routing, or spatial-unavailable upscale fallback).
    pub lanczos_encoded_frames: u64,
    /// Submitted frames routed to Lanczos (downscale, or spatial
    /// unavailable) that fell back to conventional scaling. A subset
    /// of `spatial_bypassed_frames`.
    pub lanczos_bypassed_frames: u64,
    /// Frames encoded from a caller-supplied GPU texture via
    /// `PresentFrame::encode_present_texture` (zero CPU frame copies:
    /// no readback, no mailbox clone, no `replaceRegion` upload).
    pub texture_frames_presented: u64,
    /// Subset of `texture_frames_presented` encoded as a GPU blit
    /// (`copyFromTexture`) instead of the sampling quad. Only possible
    /// headless, where the target is not framebuffer-only.
    pub texture_blit_frames_presented: u64,
    pub resizes: u64,
    pub source_texture_allocations: u64,
    pub source_texture_reuses: u64,
    /// Shared staging buffers allocated for `encode_upload_rgba8` (one
    /// reusable buffer per frames-in-flight slot; a slot reallocates only
    /// when the needed upload grows past its cached capacity). The scaled
    /// bytes path and the texture path use no staging buffer, so this
    /// stays zero for presenters that never call `encode_upload_rgba8`.
    /// Counted in the staging ring itself (`encode_upload_rgba8` takes
    /// `&self`, so it cannot increment the plain stats field) and folded
    /// into this snapshot by [`MetalPresenter::stats`].
    pub staging_buffer_allocations: u64,
    pub total_encode_ns: u64,
    pub max_encode_ns: u64,
    /// Successfully encoded frames (sampling quad or texture blit) whose
    /// CPU encode time was at least 1 ms (`>= 1_000_000` ns). Together
    /// with `total_encode_ns` (the sum) and `max_encode_ns` (the longest
    /// call) this is the present encode's stopwatch triple, so a snapshot
    /// distinguishes one long encode from many at-least-1 ms encodes.
    /// CPU encoder time only: GPU execution and present waits are the
    /// separate `gpu_*` / `*_present*` fields, never folded in here.
    pub encode_ns_at_least_1ms_frames: u64,
    pub last_source_extent: (usize, usize),
    pub last_target_extent: (usize, usize),
    /// Host time of the most recent drawable actually presented; 0.0 until then.
    pub last_presented_time_secs: f64,
    /// Drawables reported presented on glass (`presentedTime > 0`).
    pub frames_presented_on_glass: u64,
    /// Drawables never shown (`presentedTime == 0.0`, or invalid/non-finite).
    pub frames_never_presented: u64,
    /// Gap between the last two on-glass `presentedTime`s, in nanoseconds.
    pub last_present_delta_ns: u64,
    /// Smallest on-glass present gap seen, in nanoseconds.
    pub min_present_delta_ns: u64,
    /// Largest on-glass present gap seen, in nanoseconds.
    pub max_present_delta_ns: u64,
    /// Mean on-glass present gap, in nanoseconds: the cumulative delta sum
    /// divided by the delta count at snapshot time, or 0 when no delta has
    /// been recorded yet. Unlike `max_present_delta_ns`, a single startup
    /// stall cannot poison this value forever.
    pub mean_present_delta_ns: u64,
    /// Nearest-rank p50, p95 and p99 of the most recent 512 valid display
    /// intervals. Zeroes indicate that no interval has been observed.
    pub recent_present_percentiles_ns: [u64; 3],
    /// Counts of on-glass present gaps by duration bucket, in nanoseconds:
    /// `[0]` < 20 ms, `[1]` 20–28 ms, `[2]` 28–38 ms, `[3]` 38–50 ms
    /// (50 ms inclusive), `[4]` > 50 ms. The entries sum to the number of
    /// deltas recorded; the bucket containing 33⅓ ms (`[2]`) is the 30 Hz
    /// cadence bucket when pacing is active.
    pub present_delta_buckets: [u64; 5],
    /// Frames whose command-buffer GPU interval (`GPUStartTime` to
    /// `GPUEndTime`) was sampled once, at retirement in `retire_through`.
    /// A frame counts only when the guard in `gpu_duration_ns` accepts its
    /// timestamps; a frame whose timestamps fail that guard is not counted
    /// here (and is never re-sampled — see the sampling watermark on
    /// `MetalPresenter`).
    pub gpu_sampled_frames: u64,
    /// Cumulative GPU execution time over `gpu_sampled_frames`, in
    /// nanoseconds. Saturating: it clamps at `u64::MAX` rather than
    /// wrapping on absurd timestamps.
    pub gpu_ns_total: u64,
    /// Largest single sampled GPU execution time, in nanoseconds.
    pub gpu_ns_max: u64,
    /// GPU execution time of the most recently sampled frame, in nanoseconds.
    pub gpu_ns_last: u64,
    /// On-glass frame gaps strictly over 100 ms (the long-hitch cut): a
    /// frame that could not hold even a 10 Hz cadence. Folding happens in
    /// the drawable presented handler (`PresentedTiming`), so this is
    /// measured cadence, not submission timing.
    pub frames_over_100ms: u64,
    /// On-glass frame gaps strictly over 150 ms (the severe-hitch cut).
    /// A subset of `frames_over_100ms`.
    pub frames_over_150ms: u64,
    /// Sampled frames whose GPU execution time was strictly over 33 ms
    /// (`> 33_000_000` ns; exactly 33 ms does not count) — the frames that
    /// could not have held a 30 Hz cadence on GPU time alone.
    pub gpu_ns_over_33ms: u64,
    /// Retained for API compatibility; always zero. Xenora no longer
    /// owns a headless queue residency set, so replaced ring textures
    /// are released synchronously in the `resize` commit (after
    /// `retire_through`) instead of being deferred for later removal
    /// from a set, and the layer-managed set's contents are never
    /// modified (no `removeAllocation` calls exist for it either).
    pub residency_removals_deferred: u64,
    /// Retained for API compatibility; always zero, for the same
    /// reason as `residency_removals_deferred`: there is no owned set
    /// to drain removals from, synchronously or otherwise.
    pub residency_removals_drained: u64,
    /// Retained for API compatibility; always zero. No replaced texture
    /// is ever queued awaiting removal: the old headless ring drops in
    /// the `resize` commit that installs its replacement.
    pub pending_residency_removals: u64,
}

impl PresentationStats {
    pub const fn average_encode_ns(&self) -> u64 {
        match self.total_encode_ns.checked_div(self.frames_submitted) {
            Some(value) => value,
            None => 0,
        }
    }

    /// Mean sampled GPU execution time (`gpu_ns_total / gpu_sampled_frames`),
    /// or 0 when no frame has been sampled yet.
    pub const fn average_gpu_ns(&self) -> u64 {
        match self.gpu_ns_total.checked_div(self.gpu_sampled_frames) {
            Some(value) => value,
            None => 0,
        }
    }
}

/// Allocation-free sink for on-glass presentation timing.
///
/// The drawable presented handler runs on a Metal-internal queue after
/// `finish_inner` has returned, so it cannot touch `MetalPresenter`
/// directly. It only updates these atomics; [`MetalPresenter::stats`]
/// folds them into a [`PresentationStats`] snapshot on read.
struct PresentedTiming {
    last_presented_time_bits: AtomicU64,
    frames_presented_on_glass: AtomicU64,
    frames_never_presented: AtomicU64,
    last_delta_ns: AtomicU64,
    min_delta_ns: AtomicU64,
    max_delta_ns: AtomicU64,
    delta_sum_ns: AtomicU64,
    delta_count: AtomicU64,
    delta_buckets: [AtomicU64; 5],
    /// On-glass gaps strictly over the two hitch cuts (see the matching
    /// `PresentationStats` fields). The bucket histogram stops at 50 ms,
    /// so these two counters are what makes a multi-hundred-millisecond
    /// stall visible in a snapshot.
    over_100ms: AtomicU64,
    over_150ms: AtomicU64,
    recent_deltas: [AtomicU64; RECENT_PRESENT_DELTAS],
}

/// Length of the recent on-glass present-interval history. A ring: entry
/// `n % RECENT_PRESENT_DELTAS` holds the n-th recorded interval.
const RECENT_PRESENT_DELTAS: usize = 512;

/// Number of history entries a snapshot must read: the recorded interval
/// count, capped at the ring length. Zero is the common early state (no
/// presented callback has measured a gap yet), so a snapshot can return
/// without copying or sorting the whole history. Entries past the count
/// were never written, so reading them would only add zeroes to the sort.
const fn presented_history_sample_count(recorded: u64) -> usize {
    if recorded < RECENT_PRESENT_DELTAS as u64 {
        recorded as usize
    } else {
        RECENT_PRESENT_DELTAS
    }
}

/// Copy the live entries of the present-interval history through `load`
/// into `store`, returning how many were copied. A zero recorded count
/// returns before the first load, so the common early snapshot never
/// touches the history at all; a short history loads only its live
/// entries instead of the whole ring.
fn copy_present_history(
    recorded: u64,
    mut load: impl FnMut(usize) -> u64,
    mut store: impl FnMut(usize, u64),
) -> usize {
    let sample_count = presented_history_sample_count(recorded);
    for index in 0..sample_count {
        store(index, load(index));
    }
    sample_count
}

/// Bucket index for an on-glass present gap, in nanoseconds:
/// `< 20 ms`, `20–28 ms`, `28–38 ms`, `38–50 ms`, `> 50 ms`. Lower bounds
/// are inclusive; the 38–50 ms bucket also includes exactly 50 ms, so only
/// gaps strictly greater than 50 ms land in the last bucket.
const fn present_delta_bucket(delta_ns: u64) -> usize {
    const MS: u64 = 1_000_000;
    if delta_ns < 20 * MS {
        0
    } else if delta_ns < 28 * MS {
        1
    } else if delta_ns < 38 * MS {
        2
    } else if delta_ns <= 50 * MS {
        3
    } else {
        4
    }
}

/// GPU execution time strictly above this counts toward
/// [`PresentationStats::gpu_ns_over_33ms`].
const GPU_OVER_33MS_NS: u64 = 33_000_000;

/// Hitch cuts for on-glass present gaps, in nanoseconds: a gap strictly
/// over the cut counts. 100 ms is the long-hitch line (below 10 Hz);
/// 150 ms is severe. Exactly the cut does not count, matching the
/// `gpu_ns_over_33ms` convention.
const HITCH_100MS_NS: u64 = 100_000_000;
const HITCH_150MS_NS: u64 = 150_000_000;

/// CPU encode time at or above this counts toward
/// [`PresentationStats::encode_ns_at_least_1ms_frames`]: the 1 ms cut
/// Stefan2142's macbox stopwatch series (upstream PR #117) uses to
/// report its named stopwatches (sum, call count, longest call) on a
/// long frame.
const ENCODE_AT_LEAST_1MS_NS: u64 = 1_000_000;

/// Convert a command buffer's `GPUStartTime`/`GPUEndTime` pair (seconds)
/// to a GPU execution duration in nanoseconds, or `None` when the pair
/// cannot be trusted. The guard mirrors `render.rs` (which additionally
/// requires a strictly positive duration there): the start must be
/// finite and `> 0.0` (0.0 means the GPU never started the buffer), the
/// end must be finite, and the end must not precede the start. An exactly
/// zero duration (`end == start`) is accepted and yields `Some(0)`.
/// Pure so the guard is testable without a GPU.
fn gpu_duration_ns(gpu_start_secs: f64, gpu_end_secs: f64) -> Option<u64> {
    if !gpu_start_secs.is_finite()
        || gpu_start_secs <= 0.0
        || !gpu_end_secs.is_finite()
        || gpu_end_secs < gpu_start_secs
    {
        return None;
    }
    let scaled_ns = (gpu_end_secs - gpu_start_secs) * 1_000_000_000.0;
    if scaled_ns >= u64::MAX as f64 {
        Some(u64::MAX)
    } else {
        Some(scaled_ns.round() as u64)
    }
}

/// Fold one sampled GPU execution duration into the `gpu_*` fields.
/// Pure (apart from `stats`) so the accumulation is testable without a
/// GPU. Counters saturate rather than wrapping.
fn record_gpu_sample(stats: &mut PresentationStats, duration_ns: u64) {
    stats.gpu_sampled_frames = stats.gpu_sampled_frames.saturating_add(1);
    stats.gpu_ns_total = stats.gpu_ns_total.saturating_add(duration_ns);
    stats.gpu_ns_max = stats.gpu_ns_max.max(duration_ns);
    stats.gpu_ns_last = duration_ns;
    if duration_ns > GPU_OVER_33MS_NS {
        stats.gpu_ns_over_33ms = stats.gpu_ns_over_33ms.saturating_add(1);
    }
}

/// Fold one successfully encoded frame's CPU encode duration into the
/// encode fields. Pure (apart from `stats`) so the accumulation is
/// testable without a GPU. Counters saturate rather than wrapping.
/// Only the two encode endpoints call this (the sampling quad and the
/// texture blit), so the count covers encodes this layer actually
/// emitted, never implicit GPU work or waits.
fn record_encode_sample(stats: &mut PresentationStats, elapsed_ns: u64) {
    stats.total_encode_ns = stats.total_encode_ns.saturating_add(elapsed_ns);
    stats.max_encode_ns = stats.max_encode_ns.max(elapsed_ns);
    if elapsed_ns >= ENCODE_AT_LEAST_1MS_NS {
        stats.encode_ns_at_least_1ms_frames = stats.encode_ns_at_least_1ms_frames.saturating_add(1);
    }
}

impl PresentedTiming {
    fn new() -> Self {
        Self {
            last_presented_time_bits: AtomicU64::new(0),
            frames_presented_on_glass: AtomicU64::new(0),
            frames_never_presented: AtomicU64::new(0),
            last_delta_ns: AtomicU64::new(0),
            // Sentinel: no delta recorded yet (see `snapshot_into`).
            min_delta_ns: AtomicU64::new(u64::MAX),
            max_delta_ns: AtomicU64::new(0),
            delta_sum_ns: AtomicU64::new(0),
            delta_count: AtomicU64::new(0),
            over_100ms: AtomicU64::new(0),
            over_150ms: AtomicU64::new(0),
            recent_deltas: [const { AtomicU64::new(0) }; RECENT_PRESENT_DELTAS],
            delta_buckets: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    fn record(&self, presented_time_secs: f64) {
        // `presentedTime == 0.0` means the drawable was never shown on
        // glass. Count it as dropped; never feed it into the cadence.
        if !presented_time_secs.is_finite() || presented_time_secs <= 0.0 {
            self.frames_never_presented.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.frames_presented_on_glass
            .fetch_add(1, Ordering::Relaxed);
        // Publish the on-glass time as a monotonic maximum. Presented
        // handlers run asynchronously on Metal's queue and can overlap,
        // so a callback for an earlier drawable may arrive after a later
        // one. A blind swap would let it rewind the watermark: the next
        // callback would then measure a delta across two display
        // intervals (inflating the mean, percentiles and hitch counters),
        // and two concurrent callbacks could both measure from the same
        // previous time. The compare-exchange keeps the latest on-glass
        // time and hands the delta to exactly one callback.
        let new_bits = presented_time_secs.to_bits();
        let mut previous_bits = self.last_presented_time_bits.load(Ordering::Acquire);
        loop {
            if f64::from_bits(previous_bits) >= presented_time_secs {
                return;
            }
            match self.last_presented_time_bits.compare_exchange_weak(
                previous_bits,
                new_bits,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => previous_bits = actual,
            }
        }
        if previous_bits == 0 {
            return;
        }
        let previous = f64::from_bits(previous_bits);
        let scaled_ns = (presented_time_secs - previous) * 1_000_000_000.0;
        let delta_ns = if scaled_ns >= u64::MAX as f64 {
            u64::MAX
        } else {
            scaled_ns.round() as u64
        };
        if delta_ns == 0 {
            return;
        }
        self.record_delta_ns(delta_ns);
    }

    /// Folds one already-converted on-glass gap (ns) into the atomics.
    /// Split from `record` so the hitch thresholds are pinned with
    /// exact integer boundaries instead of float-seconds rounding.
    fn record_delta_ns(&self, delta_ns: u64) {
        self.last_delta_ns.store(delta_ns, Ordering::Relaxed);
        self.min_delta_ns.fetch_min(delta_ns, Ordering::Relaxed);
        self.max_delta_ns.fetch_max(delta_ns, Ordering::Relaxed);
        if delta_ns > HITCH_100MS_NS {
            self.over_100ms.fetch_add(1, Ordering::Relaxed);
            if delta_ns > HITCH_150MS_NS {
                self.over_150ms.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.delta_sum_ns.fetch_add(delta_ns, Ordering::Relaxed);
        let index = self.delta_count.fetch_add(1, Ordering::Relaxed) as usize;
        self.recent_deltas[index % self.recent_deltas.len()].store(delta_ns, Ordering::Relaxed);
        self.delta_buckets[present_delta_bucket(delta_ns)].fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot_into(&self, stats: &mut PresentationStats) {
        // Snapshotting is advisory while presented callbacks are active.
        // Keep sorting and allocation off the drawable callback.
        //
        // The history is a ring whose live length is the recorded count,
        // and that count is usually small (or zero before the first
        // presented callback). Read only the live entries: a zero count
        // returns without touching the history at all, and a short history
        // sorts a short slice instead of 512 entries that are all zero.
        let recorded = self.delta_count.load(Ordering::Relaxed);
        let mut samples = [0u64; RECENT_PRESENT_DELTAS];
        let sample_count = copy_present_history(
            recorded,
            |index| self.recent_deltas[index].load(Ordering::Relaxed),
            |index, value| samples[index] = value,
        );
        if sample_count == 0 {
            stats.recent_present_percentiles_ns = [0; 3];
        } else {
            let samples = &mut samples[..sample_count];
            samples.sort_unstable();
            let valid = &samples[samples.partition_point(|&n| n == 0)..];
            stats.recent_present_percentiles_ns = [50, 95, 99].map(|p| {
                if valid.is_empty() {
                    0
                } else {
                    valid[(valid.len() * p).div_ceil(100) - 1]
                }
            });
        }
        stats.last_presented_time_secs =
            f64::from_bits(self.last_presented_time_bits.load(Ordering::Relaxed));
        stats.frames_presented_on_glass = self.frames_presented_on_glass.load(Ordering::Relaxed);
        stats.frames_never_presented = self.frames_never_presented.load(Ordering::Relaxed);
        stats.frames_over_100ms = self.over_100ms.load(Ordering::Relaxed);
        stats.frames_over_150ms = self.over_150ms.load(Ordering::Relaxed);
        stats.last_present_delta_ns = self.last_delta_ns.load(Ordering::Relaxed);
        let max_delta_ns = self.max_delta_ns.load(Ordering::Relaxed);
        stats.max_present_delta_ns = max_delta_ns;
        stats.min_present_delta_ns = if max_delta_ns == 0 {
            0
        } else {
            self.min_delta_ns.load(Ordering::Relaxed)
        };
        // Mean is derived here, at snapshot time, from the cumulative sum
        // and count; `checked_div` yields 0 when no delta was recorded.
        let delta_count = self.delta_count.load(Ordering::Relaxed);
        stats.mean_present_delta_ns = self
            .delta_sum_ns
            .load(Ordering::Relaxed)
            .checked_div(delta_count)
            .unwrap_or(0);
        for (count, bucket) in stats
            .present_delta_buckets
            .iter_mut()
            .zip(self.delta_buckets.iter())
        {
            *count = bucket.load(Ordering::Relaxed);
        }
    }
}

// The typed `MTLDrawable::addPresentedHandler` binding (objc2-metal's
// `block2` feature, enabled in Cargo.toml) takes an `RcBlock`; Metal
// copies and retains it until the drawable's presentation is reported.
// The presenter builds this block once at construction
// (`MetalPresenter::presented_handler`) and registers the same block on
// every drawable, so the present path allocates no block (and clones no
// `Arc`) per frame; Metal's own per-drawable copy is unchanged.
fn register_presented_handler(
    drawable: &ProtocolObject<dyn CAMetalDrawable>,
    handler: &RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLDrawable>>)>,
) {
    // SAFETY: `handler` matches MTLDrawablePresentedHandler exactly and
    // captures only the presenter's Arc<PresentedTiming>. CAMetalDrawable
    // conforms to MTLDrawable.
    unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(handler)) };
}

/// Minimum macOS major version for `CAMetalLayer.residencySet`
/// (`API_AVAILABLE(macos(26.0))` in `CAMetalLayer.h`). This is now the
/// only queue residency set Xenora attaches: the former Xenora-owned
/// headless ring set (macOS 15+, `MTLResidencySet.h`) was removed
/// because it pinned the whole headless ring resident (`requestResidency`
/// on a queue-attached set, held for the presenter's lifetime) for no
/// correctness benefit — see `adopt_present_residency_set`.
const LAYER_RESIDENCY_SET_MIN_MACOS_MAJOR: isize = 26;

/// Whether the OS version carries `CAMetalLayer.residencySet` (macOS
/// 26+). Pure so the availability gate is testable without a GPU.
const fn queue_residency_os_supported(major_version: isize) -> bool {
    major_version >= LAYER_RESIDENCY_SET_MIN_MACOS_MAJOR
}

/// Whether this presenter's queue residency set is due for a keepalive
/// re-request at `now`: only a layer-managed set can be due (headless
/// mode attaches nothing), and only once its last
/// `requestResidency` has aged past the shared 250 ms keepalive
/// cadence (see `resources.rs`). Pure so the gate is testable without
/// a GPU.
fn queue_residency_refresh_due(layer_managed: bool, last_refresh: Instant, now: Instant) -> bool {
    layer_managed && residency_refresh_due(last_refresh, now)
}

/// Renew the adopted residency set's claim when the keepalive cadence is
/// due, returning whether a `requestResidency` was made.
///
/// The clock and the request are lazy (`FnOnce`) on purpose: with no
/// adopted set (always headless, and layer mode below macOS 26) the
/// present path must do nothing at all here, not even read the clock.
/// Only a due keepalive advances `last_refresh`, so a not-due present
/// leaves the cadence window intact.
fn refresh_queue_residency_keepalive(
    active: bool,
    last_refresh: &mut Instant,
    now: impl FnOnce() -> Instant,
    request: impl FnOnce(),
) -> bool {
    if !active {
        return false;
    }
    let now = now();
    if !queue_residency_refresh_due(active, *last_refresh, now) {
        return false;
    }
    request();
    *last_refresh = now;
    true
}

/// The residency set a presenter renews for its lifetime (see the
/// `queue_residency_set` field on [`MetalPresenter`]). Never attached
/// to a command queue: the claim is renewed periodically instead.
enum QueueResidencySet {
    /// No residency set: either headless mode (deliberately, at
    /// every OS version — see `adopt_present_residency_set`) or
    /// a failed version/selector gate in layer mode (logged once at
    /// construction). The presenter then runs exactly as it did before
    /// residency hints existed: Metal makes resources resident on demand.
    Unavailable,
    /// The `CAMetalLayer`-owned auto-tracking set (macOS 26+), which
    /// always tracks the layer's latest drawable resources. Its
    /// contents are never modified here (no add/remove/commit — the
    /// header forbids applications changing it); it is only asked to
    /// request residency at a bounded cadence. On drop `endResidency`
    /// ends the claim this presenter requested, so it cannot keep
    /// pinning drawables after the presenter is gone; the layer's own
    /// contents stay untouched and a later presenter (or on-demand
    /// residency) re-requests.
    LayerManaged(Retained<ProtocolObject<dyn MTLResidencySet>>),
}

impl QueueResidencySet {
    fn retained(&self) -> Option<&ProtocolObject<dyn MTLResidencySet>> {
        match self {
            Self::Unavailable => None,
            Self::LayerManaged(set) => Some(set),
        }
    }

    fn is_active(&self) -> bool {
        self.retained().is_some()
    }

    /// Renew the claim on the adopted set, if any. A no-op with no set, so
    /// the present path never re-matches the enum itself.
    fn request_residency(&self) {
        if let Self::LayerManaged(set) = self {
            set.requestResidency();
        }
    }
}

/// Adopt the layer's residency set for this presenter (layer mode
/// only) and request residency ahead of first use. Headless mode
/// deliberately adopts nothing.
///
/// The set is deliberately kept **detached** from the command queue.
/// Attaching a whole residency set to a queue makes every submission on
/// that queue account for the complete set; with the layer's
/// auto-tracking set (which grows with the drawable pool) peer
/// measurements report 100-240 ms stalls at attach/submission
/// (the Wine reference launcher docs/macos.md:1007-1009). Metal's documented model makes
/// residency a hint rather than a precondition: resources are made
/// resident on demand when a command buffer uses them, and
/// `requestResidency` renews the set's claim without queue-wide
/// accounting. The presenter therefore renews the claim on the present
/// path at the shared 250 ms cadence (`queue_residency_refresh_due`)
/// and never calls `addResidencySet:`/`removeResidencySet:`.
///
/// Headless mode adopts no set at any OS version. The former owned
/// ring set kept every ring texture resident for the presenter's whole
/// lifetime (`requestResidency` on a queue-attached set), pinning the
/// ring's wired memory even while its frames were idle, and a resize
/// transiently retained the replaced ring beside the new one. That
/// bought nothing correctness-wise: residency is a driver hint, not a
/// precondition — resources were made resident on demand before queue
/// residency existed in this file (the `Unavailable` fallback below
/// ran that way), and Metal still makes a texture resident on demand
/// when a command buffer uses it. The only cost of the fallback is a
/// possible first-use residency hit on the ring, the same cost every
/// non-set presentation path already pays.
///
/// Sets cannot nest — verified in the SDK headers: `MTLResidencySet`
/// is a plain `NSObject` protocol while `addAllocation:` takes an
/// `id<MTLAllocation>` (`MTLHeap` and `MTLResource` conform; a
/// residency set does not). The heap arena's set therefore cannot be
/// folded into this one in any case; in layer mode the layer's own
/// set (adopted read-only) covers the ephemeral drawables instead.
///
/// Failure is not fatal: residency is a driver hint (resources were
/// made resident on demand before this existed), so an unavailable
/// gate logs once and yields [`QueueResidencySet::Unavailable`].
fn adopt_present_residency_set(target: &PresentTarget) -> QueueResidencySet {
    // Headless: no queue-attached set, ever (see above). Returning
    // before any selector/OS check also keeps the headless path free
    // of the log lines the old creation-failure fallbacks emitted.
    if matches!(target, PresentTarget::Headless { .. }) {
        return QueueResidencySet::Unavailable;
    }
    let (major_version, ..) = macos_version();
    if !queue_residency_os_supported(major_version) {
        return QueueResidencySet::Unavailable;
    }
    match target {
        PresentTarget::Headless { .. } => QueueResidencySet::Unavailable,
        PresentTarget::Layer { layer } => {
            // The typed getter returns a non-optional retained set, so
            // it is only called behind the macOS 26 gate above and a
            // live layer device (the header states the set is
            // unavailable when `device` is nil). The stored set stays
            // valid because the layer's device is set once at
            // construction and never changed by Xenora; the per-frame
            // device check in `acquire_frame` refuses any later
            // external change.
            if layer.device().is_none() || !layer.respondsToSelector(sel!(residencySet)) {
                eprintln!(
                    "[presentation] CAMetalLayer residencySet unavailable; \
                     presenting without a residency hint"
                );
                return QueueResidencySet::Unavailable;
            }
            let set = layer.residencySet();
            // Detached claim only: never `addResidencySet:` (see the
            // queue-wide stall note above). Renewal happens on the
            // present path at the shared 250 ms cadence.
            set.requestResidency();
            QueueResidencySet::LayerManaged(set)
        }
    }
}

/// A bounded presentation surface backed either by a `CAMetalLayer` or by a
/// deterministic headless texture ring.
///
/// Frames are numbered from one. Before frame `n` is acquired, the presenter
/// waits for frame `n - MAX_PRESENT_FRAMES_IN_FLIGHT` to complete on the GPU. Every
/// successful finish encodes the frame number into one `MTLSharedEvent`, so
/// the same ordering rule applies to layer-backed and headless frames.
pub struct MetalPresenter {
    flight_limit: usize,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// The residency set this presenter renews (see
    /// `adopt_present_residency_set`): layer mode adopts the layer's
    /// auto-tracking set on macOS 26+; headless mode adopts nothing at
    /// any OS version, so its ring is resident only while command
    /// buffers actually use it (on-demand residency). The set is never
    /// attached to `queue` (queue-wide attachment stalls submissions,
    /// see the adoption note); the claim is renewed on the present path
    /// and ended on drop, so it cannot keep resources resident after
    /// the presenter is gone.
    queue_residency_set: QueueResidencySet,
    /// Instant of the last keepalive `requestResidency` on
    /// `queue_residency_set` (stamped at construction, when
    /// `adopt_present_residency_set` made the first request). The
    /// present path re-requests on the shared 250 ms cadence.
    queue_residency_last_refresh: Instant,
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    target: PresentTarget,
    width: usize,
    height: usize,
    next_sequence: u64,
    retired_sequence: u64,
    /// Watermark: highest frame sequence already considered for GPU-time
    /// sampling in `retire_through` (whether its timestamps were accepted
    /// or rejected by `gpu_duration_ns`). Each sequence is sampled at
    /// most once, even though `retire_through` may be called repeatedly
    /// for the same target sequence.
    gpu_sampled_sequence: u64,
    submitted: VecDeque<SubmittedFrame>,
    source_ring: [Option<CachedSourceTexture>; MAX_PRESENT_FRAMES_IN_FLIGHT],
    /// Reusable staging buffers for `encode_upload_rgba8`, one per
    /// frames-in-flight slot. Interior mutability because that encode
    /// takes `&self` (its long-standing signature; immutable-binding
    /// callers in the test suites rely on it), so it cannot mutate the
    /// plain presenter fields the way the `&mut self` encodes do. The
    /// borrow is held only inside a single encode call, which never
    /// re-enters this presenter, and slot reuse follows the same
    /// retirement rule as `source_ring` (see `StagingBufferRing`).
    staging_buffers: RefCell<StagingBufferRing>,
    /// Present-quad GPU objects, each variant created on first demand in
    /// `ensure_present_quad`. Empty at construction: nothing here is built
    /// ahead of a real request.
    pipelines: PresentPipelines,
    post_processor: Option<Box<dyn PresentationPostProcessor>>,
    last_frame_instant: Option<Instant>,
    stats: PresentationStats,
    presented_timing: Arc<PresentedTiming>,
    /// The single `addPresentedHandler` block for this presenter, built
    /// once at construction and registered on every layer drawable at
    /// finish. Metal copies and retains the block per drawable until
    /// presentation is reported, so re-registering this one block is
    /// behaviour-identical to building a fresh block per frame — minus
    /// the per-frame heap allocation and `Arc` clone.
    presented_handler: RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLDrawable>>)>,
    /// Read once at construction from `XENORA_PRESENT_30HZ_PACING`
    /// (`"1"` enables timed presentation); never re-read per frame.
    present_30hz_pacing: bool,
    /// A `CAMetalDisplayLink` is currently driving this presenter. Set by
    /// the (future) window-loop integration via
    /// [`Self::set_display_link_active`] when the link is attached, cleared
    /// when it is invalidated. While set, the finish path must never use a
    /// timed present: `presentDrawable:afterMinimumDuration:` (and
    /// `presentDrawable:atTime:`) assert under an active display link, so
    /// the presentation is refused (logged once) and the plain
    /// `presentDrawable:` path is taken instead.
    display_link_active: bool,
    /// Whether the refusal of timed pacing under an active display link has
    /// already been logged for the current activation; reset when the flag
    /// is cleared so a later activation logs again.
    display_link_timed_pacing_refused: bool,
    /// MetalFX mode for this presenter, read once at construction from
    /// `XENORA_METALFX` (like `present_30hz_pacing`) and then replaced by
    /// [`Self::set_post_processor`] / [`Self::set_metalfx_mode`] when the
    /// caller passes an explicit CLI mode. `Off` (the default) leaves the
    /// present path byte-identical; `Spatial` enables the encode stage;
    /// `Temporal` engages only through an installed
    /// [`TemporalScalerStage`] with complete packet inputs.
    metalfx_mode: MetalFxMode,
    spatial_stage: MetalFxSpatialStage,
    lanczos_stage: MetalFxLanczosStage,
    /// Native by default. Callers can replace or disable it.
    temporal_stage: Option<Box<dyn TemporalScalerStage>>,
    interpolator: Option<crate::temporal::Interpolator>,
    /// Whether a temporal-stage fallback refusal has been logged for
    /// this presenter; reset never (one line per presenter lifetime is
    /// the bound, like the spatial stage's per-reason lines).
    temporal_fallback_logged: bool,
    /// Live window-resize suppression (mirrors the Swift plan's
    /// `liveResize`): while set, both encode paths take the
    /// conventional quad and never call `ensure` on either stage, so
    /// the existing scaler/intermediate survive the resize burst
    /// untouched and are recreated once, for the settled size, when
    /// the caller clears the flag. Set by the window integration via
    /// [`Self::set_live_resize`].
    live_resize: bool,
    /// Whether the live-resize conventional fallback has been logged
    /// for the current resize episode; reset when the flag clears.
    live_resize_fallback_logged: bool,
    /// The sRGB `CGColorSpace` installed on the layer at construction,
    /// retained by the presenter (`None` headless). Every acquire
    /// re-verifies the layer still carries exactly this colorspace
    /// (beside the device/format checks); divergence logs once per
    /// episode and refuses the acquire.
    installed_layer_colorspace: Option<Retained<CGColorSpace>>,
    layer_colorspace_divergence_logged: bool,
}

/// End the residency claim this presenter requested on drop, so the set
/// cannot keep pinning drawables after the presenter is gone. The set is
/// never queue-attached (see `adopt_present_residency_set`), so there is
/// nothing to detach. Headless mode has no set (`Unavailable`). The
/// layer-managed set's *contents* are never modified here (no
/// add/remove/commit): `endResidency` only makes its allocations
/// non-resident, relinquishing the pin this presenter asked for. The
/// layer may outlive the presenter (its retained clones are handed out
/// by [`MetalPresenter::layer`]); if a later presenter adopts the same
/// set it re-requests residency, and any use in between falls back to
/// on-demand residency.
impl Drop for MetalPresenter {
    fn drop(&mut self) {
        match &self.queue_residency_set {
            QueueResidencySet::Unavailable => {}
            QueueResidencySet::LayerManaged(set) => set.endResidency(),
        }
    }
}

/// Reusable shared staging buffers for `encode_upload_rgba8`, one per
/// frames-in-flight slot, mirroring the scaled path's `source_ring`
/// discipline: slot `(sequence - 1) % MAX_PRESENT_FRAMES_IN_FLIGHT` is
/// reused only for a sequence whose acquire retired the frame that last
/// used the slot (`acquire_frame` / `acquire_frame_with_drawable` wait
/// for sequence `n - MAX_PRESENT_FRAMES_IN_FLIGHT` before vending `n`),
/// so the GPU is finished reading the buffer before the CPU overwrites
/// it. A frame dropped without `finish` never commits its blit, so
/// overwriting its slot on the reused sequence is likewise safe. A slot
/// reallocates only when an upload outgrows its cached capacity, and
/// the old buffer is released before its replacement is allocated.
/// `allocations` counts those allocations for
/// [`PresentationStats::staging_buffer_allocations`]; it lives here
/// because `encode_upload_rgba8` takes `&self` and cannot increment the
/// plain stats field.
struct StagingBufferRing {
    slots: [Option<Retained<ProtocolObject<dyn MTLBuffer>>>; MAX_PRESENT_FRAMES_IN_FLIGHT],
    allocations: u64,
}

impl StagingBufferRing {
    fn new() -> Self {
        Self {
            slots: [None, None, None],
            allocations: 0,
        }
    }
}

/// Staging slot for a frame sequence (frames are numbered from one):
/// `(sequence - 1) % MAX_PRESENT_FRAMES_IN_FLIGHT`, the same rotation
/// `acquire_reusable_source_texture` uses for the source ring.
fn staging_slot_for_sequence(sequence: u64) -> usize {
    let slot = (sequence.saturating_sub(1)) % (MAX_PRESENT_FRAMES_IN_FLIGHT as u64);
    // The modulo bounds the value by MAX_PRESENT_FRAMES_IN_FLIGHT (3),
    // which fits every supported `usize`.
    usize::try_from(slot).expect("staging slot index fits usize")
}

/// Whether the cached staging buffer in a slot must be (re)allocated for
/// an upload of `needed` bytes: when the slot is empty or its capacity
/// is smaller than the upload.
fn staging_needs_allocation(cached_len: Option<usize>, needed: usize) -> bool {
    cached_len.is_none_or(|len| len < needed)
}

/// Copy tightly packed RGBA8 texels into `dst` as BGRA8: the exact
/// per-pixel permutation `[r, g, b, a] -> [b, g, r, a]`. Both slices
/// must have equal length, a multiple of 4 (the call site passes one
/// full frame). On macOS the permutation runs through vImage
/// (`vImagePermuteChannels_ARGB8888`, map `[2, 1, 0, 3]`:
/// `result[i] = src[map[i]]`) writing directly into `dst`; any
/// non-macOS target, any shape mismatch, or a vImage error falls back
/// to the scalar loop, which produces byte-identical output.
fn swizzle_rgba8_to_bgra(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len());
    debug_assert_eq!(src.len() % 4, 0);
    #[cfg(target_os = "macos")]
    {
        if vimage_permute_rgba_to_bgra(src, dst) {
            return;
        }
    }
    for (dst_px, src_px) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        // Direct byte stores: identical channel order to a temporary
        // `[b, g, r, a]` copy, with no per-pixel temporary array (and
        // no `memcpy` call in unoptimized builds).
        dst_px[0] = src_px[2];
        dst_px[1] = src_px[1];
        dst_px[2] = src_px[0];
        dst_px[3] = src_px[3];
    }
}

/// `vImage_Buffer` (vImage_Types.h): `vImagePixelCount` is
/// `unsigned long`, i.e. `usize` on LP64 macOS targets.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VImageBuffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[cfg(target_os = "macos")]
#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImagePermuteChannels_ARGB8888(
        src: *const VImageBuffer,
        dest: *const VImageBuffer,
        permute_map: *const u8,
        flags: u32,
    ) -> isize;
}

/// Swap the red and blue channels of tightly packed RGBA8 or BGRA8 pixels.
///
/// # Errors
/// Returns an error for a partial pixel or a vImage conversion failure.
pub fn swap_red_blue_in_place(pixels: &mut [u8]) -> Result<(), MetalError> {
    if !pixels.len().is_multiple_of(4) {
        return Err(MetalError::new("swap_red_blue_in_place", "partial pixel"));
    }
    if pixels.is_empty() {
        return Ok(());
    }
    let buffer = VImageBuffer {
        data: pixels.as_mut_ptr().cast(),
        height: 1,
        width: pixels.len() / 4,
        row_bytes: pixels.len(),
    };
    // SAFETY: Accelerate allows in-place permutation for identical data
    // pointers and row strides. The exclusive slice covers the whole row.
    let status =
        unsafe { vImagePermuteChannels_ARGB8888(&buffer, &buffer, [2, 1, 0, 3].as_ptr(), 0) };
    if status != 0 {
        return Err(MetalError::new(
            "vImagePermuteChannels_ARGB8888",
            format!("status {status}"),
        ));
    }
    Ok(())
}

/// vImage RGBA->BGRA permutation of one tightly packed row; `true` on
/// `kvImageNoError` (0), `false` for any shape vImage must not see or
/// any error, leaving the caller to run the scalar fallback.
#[cfg(target_os = "macos")]
fn vimage_permute_rgba_to_bgra(src: &[u8], dst: &mut [u8]) -> bool {
    if src.len() != dst.len() || src.len() % 4 != 0 || src.is_empty() {
        return false;
    }
    // Untiled single-row view: width is the pixel count, so the
    // permutation is exact per pixel with no row padding involved.
    let src_buffer = VImageBuffer {
        data: src.as_ptr().cast_mut().cast::<c_void>(),
        height: 1,
        width: src.len() / 4,
        row_bytes: src.len(),
    };
    let dst_buffer = VImageBuffer {
        data: dst.as_mut_ptr().cast::<c_void>(),
        height: 1,
        width: dst.len() / 4,
        row_bytes: dst.len(),
    };
    let permute_map: [u8; 4] = [2, 1, 0, 3];
    // SAFETY: both buffers are valid for their full byte lengths for
    // the call's duration, neither overlaps the other (the call site
    // swizzles guest bytes into a distinct staging buffer), the map
    // values are all <= 3, and flags 0 (`kvImageNoFlags`) needs no
    // temp buffer. On a non-zero `vImage_Error` the caller rewrites
    // `dst` with the scalar loop before anything reads it.
    let error = unsafe {
        vImagePermuteChannels_ARGB8888(&src_buffer, &dst_buffer, permute_map.as_ptr(), 0)
    };
    error == 0
}

struct CachedSourceTexture {
    width: usize,
    height: usize,
    usage: MTLTextureUsage,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// Present-quad GPU objects. Every variant is created on first request and
/// cached independently: asking for one format or filter never builds its
/// siblings, and a failed build leaves only its own slot empty so the next
/// request retries it.
fn is_srgb_pixel_format(format: MTLPixelFormat) -> bool {
    matches!(
        format,
        MTLPixelFormat::RGBA8Unorm_sRGB | MTLPixelFormat::BGRA8Unorm_sRGB
    )
}

#[derive(Default)]
struct PresentPipelines {
    pso_rgba8: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    pso_bgra8: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    pso_rgba8_srgb: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    pso_bgra8_srgb: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    sampler_nearest: Option<MetalSampler>,
    sampler_bilinear: Option<MetalSampler>,
    /// Cached quad render-pass descriptor, configured on first demand
    /// (clear to opaque black, store) so the per-frame quad in
    /// `encode_present_quad` only swaps the attachment texture instead of
    /// allocating a fresh descriptor (and attachments array) every frame.
    /// The attachment texture is cleared after each encode so the cache
    /// never pins a drawable between frames.
    quad_render_pass: Option<Retained<MTLRenderPassDescriptor>>,
}

impl PresentPipelines {
    fn pso(
        &self,
        format: MTLPixelFormat,
        encode_srgb: bool,
    ) -> Option<&Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
        match (format, encode_srgb) {
            (LAYER_PIXEL_FORMAT, false) => self.pso_bgra8.as_ref(),
            (LAYER_PIXEL_FORMAT, true) => self.pso_bgra8_srgb.as_ref(),
            (_, false) => self.pso_rgba8.as_ref(),
            (_, true) => self.pso_rgba8_srgb.as_ref(),
        }
    }

    fn pso_slot(
        &mut self,
        format: MTLPixelFormat,
        encode_srgb: bool,
    ) -> &mut Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
        match (format, encode_srgb) {
            (LAYER_PIXEL_FORMAT, false) => &mut self.pso_bgra8,
            (LAYER_PIXEL_FORMAT, true) => &mut self.pso_bgra8_srgb,
            (_, false) => &mut self.pso_rgba8,
            (_, true) => &mut self.pso_rgba8_srgb,
        }
    }

    fn sampler(&self, filter: UpscaleFilter) -> Option<&MetalSampler> {
        match filter {
            UpscaleFilter::Bilinear => self.sampler_bilinear.as_ref(),
            UpscaleFilter::Nearest => self.sampler_nearest.as_ref(),
        }
    }

    fn sampler_slot(&mut self, filter: UpscaleFilter) -> &mut Option<MetalSampler> {
        match filter {
            UpscaleFilter::Bilinear => &mut self.sampler_bilinear,
            UpscaleFilter::Nearest => &mut self.sampler_nearest,
        }
    }
}

/// Returns the cached value in `slot`, creating it with `build` on first
/// request only. A failed build returns its error with the slot still empty,
/// so nothing is cached as success and the next request retries; a slot that
/// already holds a value is returned without calling `build` at all.
fn get_or_try_init<T, E>(
    slot: &mut Option<T>,
    build: impl FnOnce() -> Result<T, E>,
) -> Result<&T, E> {
    if let Some(value) = slot {
        return Ok(value);
    }
    let value = build()?;
    Ok(slot.insert(value))
}

fn present_sampler_desc(filter: UpscaleFilter) -> SamplerDesc {
    match filter {
        UpscaleFilter::Bilinear => SamplerDesc {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            ..SamplerDesc::nearest_clamp()
        },
        UpscaleFilter::Nearest => SamplerDesc::nearest_clamp(),
    }
}

fn build_present_pso(
    device: &ProtocolObject<dyn MTLDevice>,
    vertex: &ProtocolObject<dyn MTLFunction>,
    fragment: &ProtocolObject<dyn MTLFunction>,
    format: MTLPixelFormat,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
    let desc = MTLRenderPipelineDescriptor::new();
    desc.setVertexFunction(Some(vertex));
    desc.setFragmentFunction(Some(fragment));
    // SAFETY: slot 0 is the single color attachment.
    unsafe {
        desc.colorAttachments()
            .objectAtIndexedSubscript(0)
            .setPixelFormat(format);
    }
    device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|error| {
            MetalError::new(
                "newRenderPipelineState",
                error.localizedDescription().to_string(),
            )
        })
}

fn new_quad_render_pass() -> Retained<MTLRenderPassDescriptor> {
    let pass = MTLRenderPassDescriptor::renderPassDescriptor();
    // SAFETY: slot 0 is the single color attachment.
    let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setLoadAction(MTLLoadAction::Clear);
    attachment.setStoreAction(MTLStoreAction::Store);
    attachment.setClearColor(MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    });
    pass
}

struct SubmittedFrame {
    sequence: u64,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

enum PresentTarget {
    Headless {
        ring: Vec<Retained<ProtocolObject<dyn MTLTexture>>>,
    },
    Layer {
        layer: Retained<CAMetalLayer>,
    },
}

/// One acquired frame. Call [`Self::finish`] exactly once. Dropping an
/// acquired frame without finishing it cancels that unsubmitted frame; its
/// sequence number is reused by the next acquire.
#[must_use]
pub struct PresentFrame<'a> {
    presenter: &'a mut MetalPresenter,
    spatial_requested: bool,
    spatial_encoded: bool,
    lanczos_requested: bool,
    lanczos_encoded: bool,
    temporal_requested: bool,
    temporal_encoded: bool,
    intermediate_encoded: bool,
    intermediate_warmup: bool,
    sequence: u64,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    drawable: Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>,
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

/// A committed presentation submission. `finish` returns before GPU
/// completion; `flush` or `finish_and_wait` establishes successful command
/// completion. A retained headless texture is reused after three frame
/// numbers, so read it before reuse. Layer mode returns the drawable
/// texture, which is framebuffer-only: usable only as a render attachment,
/// never for sampling, blit destinations or CPU readback.
pub struct PresentedFrame {
    pub sequence: u64,
    pub texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// A retained GPU texture handed to the present path as a frame source
/// (see [`PresentFrame::encode_present_texture`]). Alias so CLI-side
/// observer types can name the source without depending on
/// `objc2-metal` directly. The caller retains the texture until the
/// presenting command buffer completes; see the ordering obligations
/// on `encode_present_texture`.
pub struct TextureFrameSource(pub Retained<ProtocolObject<dyn MTLTexture>>);

impl Clone for TextureFrameSource {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

// SAFETY: MTLTexture objects are thread-safe for retain/release and for
// encoder use; the only cross-thread sharing of this wrapper is through
// the present-window mailbox lock, and the texture is retained until the
// presenting command buffer completes (see encode_present_texture).
unsafe impl Send for TextureFrameSource {}
unsafe impl Sync for TextureFrameSource {}

/// Optional temporal-upscaling inputs carried beside a frame's colour
/// texture (the presenter-side half of a temporal present packet).
///
/// The native stage consumes explicitly provided textures. Guest capture
/// does not yet populate this packet.
///
/// [`TemporalFrameInputs::default`] (and `None` where an `Option` is
/// taken) is the colour-only packet: no depth, no motion, zero jitter,
/// zero motion-vector scale, no exposure hint. That is exactly what
/// every current caller sends, and it routes to the spatial /
/// conventional paths unchanged. Motion vectors are never fabricated
/// presenter-side: a packet without both depth and motion is
/// incomplete ([`Self::is_complete`]) and never engages temporal.
///
/// Retention/ordering mirror [`TextureFrameSource`]: the caller
/// retains both textures until the presenting command buffer
/// completes, and the GPU work producing them is ordered before the
/// presenting command buffer (same queue, or an event/fence waited
/// on). `jitter` is in NDC-ish texel units as the producing upscaler
/// defines them (the caller owns that convention; the presenter only
/// forwards it verbatim). `motion_vector_scale` is forwarded
/// verbatim too — its correctness (units, sign, Y flip) is the
/// producer's, and validating it against a live guest is remaining
/// future work, not something this type can check. `exposure` is an
/// optional scalar hint for a stage that supports one; `None` leaves
/// any auto-exposure policy to the stage. `reset` asks the stage to
/// discard history for this frame (scene cut, resize, first frame);
/// `depth_reversed` records the producer's depth convention for the
/// stage (MetalX forwards the same flag on its guest path).
#[derive(Clone, Default)]
pub struct TemporalFrameInputs {
    /// Scene depth texture at the colour input extent, if captured.
    pub depth: Option<TextureFrameSource>,
    /// Per-pixel motion-vector texture at the colour input extent, if
    /// captured. Never synthesized from colour by the presenter.
    pub motion: Option<TextureFrameSource>,
    /// Projection jitter for this frame, forwarded verbatim.
    pub jitter: [f32; 2],
    /// Motion-vector scale, forwarded verbatim.
    pub motion_vector_scale: [f32; 2],
    /// Optional exposure hint; `None` means "stage policy decides".
    pub exposure: Option<f32>,
    /// Discard temporal history for this frame.
    pub reset: bool,
    /// Producer's depth convention is reversed (far plane near zero).
    pub depth_reversed: bool,
}

/// One producer submission. All planes must share the color texture's
/// queue ordering and reuse protection through presentation completion.
pub struct TextureFrame {
    pub color: TextureFrameSource,
    pub temporal: Option<TemporalFrameInputs>,
}

impl From<TextureFrameSource> for TextureFrame {
    fn from(color: TextureFrameSource) -> Self {
        Self {
            color,
            temporal: None,
        }
    }
}

impl TemporalFrameInputs {
    /// The colour-only packet: no depth, no motion, zero jitter/scale.
    /// Identical to [`TemporalFrameInputs::default`]; named so call
    /// sites can say they intentionally carry no temporal inputs.
    #[must_use]
    pub const fn color_only() -> Self {
        Self {
            depth: None,
            motion: None,
            jitter: [0.0, 0.0],
            motion_vector_scale: [0.0, 0.0],
            exposure: None,
            reset: false,
            depth_reversed: false,
        }
    }

    /// Whether the packet carries the textures temporal upscaling
    /// cannot run without. Scalar fields are judged separately by
    /// [`temporal_route`] (finite checks); this is only the texture
    /// completeness half.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.depth.is_some() && self.motion.is_some()
    }
}

/// Plain-data facts about one packet's temporal inputs, split from the
/// live textures (mirroring `TextureSourceFacts`) so [`temporal_route`]
/// is testable without a GPU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalInputFacts {
    pub has_depth: bool,
    pub has_motion: bool,
    /// Live depth texture extent, `(0, 0)` when absent.
    pub depth_extent: (usize, usize),
    /// Live motion texture extent, `(0, 0)` when absent.
    pub motion_extent: (usize, usize),
    pub jitter: [f32; 2],
    pub motion_vector_scale: [f32; 2],
    pub exposure: Option<f32>,
}

impl TemporalInputFacts {
    /// Read the facts from a packet's live textures. Absent textures
    /// report extent `(0, 0)`; scalar fields are copied verbatim
    /// (finiteness is the route's judgement, not this reader's).
    #[must_use]
    pub fn from_inputs(inputs: &TemporalFrameInputs) -> Self {
        let extent_of = |source: &Option<TextureFrameSource>| {
            source
                .as_ref()
                .map_or((0, 0), |source| (source.0.width(), source.0.height()))
        };
        Self {
            has_depth: inputs.depth.is_some(),
            has_motion: inputs.motion.is_some(),
            depth_extent: extent_of(&inputs.depth),
            motion_extent: extent_of(&inputs.motion),
            jitter: inputs.jitter,
            motion_vector_scale: inputs.motion_vector_scale,
            exposure: inputs.exposure,
        }
    }
}

/// Which scaler a texture present routes to, temporal-wise. Pure
/// decision — see [`temporal_route`]. (Spatial/Lanczos routing stays
/// with `metalfx_route`; the two never both engage on one frame
/// because temporal requires `MetalFxMode::Temporal` and spatial
/// requires `MetalFxMode::Spatial`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalRoute {
    /// Conventional quad/blit scaling — today's behaviour for every
    /// packet that is not provably temporal-ready.
    Conventional,
    /// Encode via installed [`TemporalScalerStage`].
    Temporal,
}

/// Route decision for one texture present, pure so the fallback logic
/// is testable without a GPU:
///
/// * engages only for `MetalFxMode::Temporal` with a stage installed
///   ([`TemporalScalerStage`]);
/// * a live window resize always takes the conventional quad, so no
///   stage is recreated mid-burst (mirrors `metalfx_route`);
/// * the packet must carry complete finite inputs: depth and motion
///   present, both at the colour input extent, jitter and
///   motion-vector scale finite, exposure finite when present;
/// * the geometry must be a strict upscale inside the bounded
///   present contract (nonzero, at most [`MAX_PRESENT_DIMENSION`],
///   output at least input on both axes and larger on one), the same
///   shape `metalfx_route` admits for spatial — equal extents stay
///   conventional because a same-size temporal pass buys nothing
///   over the quad here, and downscales stay conventional on this
///   path (Lanczos owns downscales in `Spatial` mode).
///
/// Any refusal is a fallback, never an error: the caller presents
/// conventionally, exactly as `Temporal` mode does today.
#[must_use]
pub fn temporal_route(
    mode: MetalFxMode,
    input: (usize, usize),
    output: (usize, usize),
    facts: Option<TemporalInputFacts>,
    stage_installed: bool,
    live_resize: bool,
) -> TemporalRoute {
    if mode != MetalFxMode::Temporal || !stage_installed || live_resize {
        return TemporalRoute::Conventional;
    }
    let Some(facts) = facts else {
        return TemporalRoute::Conventional;
    };
    if !facts.has_depth || !facts.has_motion {
        return TemporalRoute::Conventional;
    }
    if facts.depth_extent != input || facts.motion_extent != input {
        return TemporalRoute::Conventional;
    }
    if !facts.jitter.iter().all(|value| value.is_finite())
        || !facts
            .motion_vector_scale
            .iter()
            .all(|value| value.is_finite())
        || facts.motion_vector_scale.contains(&0.0)
        || facts
            .exposure
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
    {
        return TemporalRoute::Conventional;
    }
    for (width, height) in [input, output] {
        if width == 0
            || height == 0
            || width > MAX_PRESENT_DIMENSION
            || height > MAX_PRESENT_DIMENSION
        {
            return TemporalRoute::Conventional;
        }
    }
    if input == output || output.0 < input.0 || output.1 < input.1 {
        return TemporalRoute::Conventional;
    }
    TemporalRoute::Temporal
}

/// Log a temporal-stage fallback once per presenter lifetime (the
/// `temporal_fallback_logged` flag is the presenter's), mirroring the
/// spatial stage's one-line-per-reason refusal shape without a
/// per-reason registry.
fn log_temporal_fallback_once(logged: &mut bool, reason: &'static str) {
    if !*logged {
        *logged = true;
        eprintln!("[metalfx] temporal scaling falling back to conventional scaling ({reason})");
    }
}

/// Configuration key for one [`TemporalScalerStage`] instance: colour
/// input extent, destination extent (the viewport rectangle the quad
/// draws into, as in the spatial path), and the four pixel formats.
/// The output format is fixed `RGBA8Unorm`, the same private
/// intermediate contract as the spatial/Lanczos stages (the layer
/// drawable is BGRA8, so the quad pass samples the intermediate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TemporalScalerConfig {
    pub input: (usize, usize),
    pub output: (usize, usize),
    pub color_format: MTLPixelFormat,
    pub depth_format: MTLPixelFormat,
    pub motion_format: MTLPixelFormat,
    pub output_format: MTLPixelFormat,
}

impl TemporalScalerConfig {
    /// Configuration for one present from the live textures' formats.
    #[must_use]
    pub const fn new(
        input: (usize, usize),
        output: (usize, usize),
        color_format: MTLPixelFormat,
        depth_format: MTLPixelFormat,
        motion_format: MTLPixelFormat,
    ) -> Self {
        Self {
            input,
            output,
            color_format,
            depth_format,
            motion_format,
            output_format: MTLPixelFormat::RGBA8Unorm,
        }
    }
}

/// A prepared temporal stage ready to encode: the private output
/// texture the quad pass should sample, and the minimum usage bits
/// the colour/depth/motion textures must carry. Mirrors
/// `MetalFxSpatialPrepared`.
pub struct TemporalScalerPrepared {
    pub required_color_usage: MTLTextureUsage,
    pub required_depth_usage: MTLTextureUsage,
    pub required_motion_usage: MTLTextureUsage,
    pub output_texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// The encode contract a MetalFX temporal implementation must satisfy
/// to be installed on a presenter ([`MetalPresenter::set_temporal_stage`]).
///
/// The default implementation is backed by MetalFX.
///
/// Contract, mirroring `MetalFxSpatialStage::{ensure,encode}`:
///
/// * `ensure` creates or reuses the scaler and its private output
///   texture for exactly `config`, returning `None` (having made any
///   refusal observable to its owner) when the OS/device/config
///   cannot serve temporal; the presenter then presents
///   conventionally for that frame. It must not assume the caller's
///   textures, only the config.
/// * `encode` is called with no encoder open on `command`, after the
///   colour texture's producing work is ordered before it, and must
///   encode one temporal upscale of `color` + `inputs` into the
///   prepared output texture, returning `false` (presenter falls back
///   to sampling `color` directly) when the inputs do not match the
///   prepared configuration. It must never write in place into
///   `color`, `depth` or `motion`.
/// * Neither method may fabricate inputs: producing the scaler from
///   zero-filled depth/motion substitutes is a correctness violation
///   this seam exists to prevent — incomplete packets never reach
///   `encode` because `temporal_route` refuses them first.
pub trait TemporalScalerStage: Send {
    /// Invalidate history after a gap or abandoned frame.
    fn reset_history(&mut self) {}
    /// A submitted temporal pass is now part of the ordered frame history.
    fn submitted(&mut self) {}
    fn ensure(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        config: TemporalScalerConfig,
    ) -> Option<TemporalScalerPrepared>;
    fn encode(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        color: &ProtocolObject<dyn MTLTexture>,
        inputs: &TemporalFrameInputs,
    ) -> bool;
}

impl NativeCompute {
    /// Create a headless presenter with a bounded ring of shared RGBA8 textures.
    pub fn new_headless_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let ring = new_present_textures(self.device(), width, height)?;
            self.new_presenter(
                PresentTarget::Headless { ring },
                width,
                height,
                DEFAULT_PRESENT_FLIGHT_LIMIT,
                None,
            )
        })
    }

    /// Create a presenter and its configured `CAMetalLayer`.
    ///
    /// The caller owns attaching the layer to an AppKit view on the main
    /// thread. The layer uses three BGRA8Unorm drawables, explicit drawable
    /// sizing and timeout-enabled acquisition. Xenora does not create or own
    /// the windowing object here.
    pub fn new_layer_presenter(
        &self,
        width: usize,
        height: usize,
    ) -> Result<MetalPresenter, MetalError> {
        let limit = parse_flight_limit_env(std::env::var_os("XENORA_PRESENT_FRAMES_IN_FLIGHT"))?;
        validate_present_extent(width, height)?;
        autoreleasepool(|_| {
            let layer = CAMetalLayer::new();
            layer.setDevice(Some(self.device()));
            layer.setPixelFormat(LAYER_PIXEL_FORMAT);
            // Color contract rule 2 (see PRESENT_PIXEL_FORMAT): drawable
            // bytes are the guest's display-encoded image, moved
            // byte-exactly through non-sRGB formats. Declare them sRGB
            // explicitly; a nil colorspace would mean "no color
            // matching" and leave the interpretation to WindowServer.
            let installed_colorspace = set_layer_colorspace_srgb(&layer)?;
            // Framebuffer-only drawables: in layer mode the drawable texture
            // is only ever a render attachment (clear / scaled pass). Nothing
            // samples or reads back a layer texture — `read_texture_rgba8`
            // and every other readback caller use headless ring textures,
            // which `new_present_textures` leaves non-framebuffer-only (and
            // that helper rejects framebuffer-only textures), so the
            // headless path is unaffected.
            layer.setFramebufferOnly(true);
            // Always triple-buffer the drawable pool (Apple's maximum:
            // CAMetalLayer.h restricts maximumDrawableCount to [2, 3],
            // default 3), independent of the GPU frames-in-flight limit
            // above. The pool depth is display-recycling headroom, not
            // GPU pipeline depth: with flight_limit=2 coupled to a
            // 2-drawable pool, retiring frame n-2 leaves both drawables
            // still awaiting display recycling, so `nextDrawable` stalls
            // (up to its 1-second timeout, then nil) on the presenting
            // thread. Keeping 3 drawables while retiring at most
            // flight_limit frames guarantees a drawable outside the
            // GPU-in-flight set at every acquire.
            layer.setMaximumDrawableCount(MAX_PRESENT_FRAMES_IN_FLIGHT);
            layer.setAllowsNextDrawableTimeout(true);
            layer.setPresentsWithTransaction(false);
            // Explicit display sync (already the CAMetalLayer default):
            // keep presentation vsync-paced rather than relying on it.
            layer.setDisplaySyncEnabled(true);
            // Guest frames are opaque RGB content and nothing composites
            // this layer over transparency, so mark it opaque — one of the
            // conditions for direct-to-display scanout.
            layer.setOpaque(true);
            layer.setDrawableSize(CGSize::new(width as f64, height as f64));
            // Programmatic Metal HUD fallback, equivalent to MTL_HUD_ENABLED=1
            // (the launch-script env remains the primary path; default OFF here).
            // Mode "main" guarantees metrics for this (currently the only)
            // layer, unlike "default" which may track a different layer.
            if std::env::var_os("XENORA_METAL_HUD").is_some_and(|value| value != "0") {
                let mode_key = NSString::from_str("mode");
                let mode_value = NSString::from_str("main");
                let hud_properties =
                    NSDictionary::<NSString, NSString>::from_slices(&[&*mode_key], &[&*mode_value]);
                // SAFETY: `hud_properties` holds NSString keys/values, valid as the
                // `AnyObject` generics the binding expects; the property copies on set.
                unsafe { layer.setDeveloperHUDProperties(Some(hud_properties.cast_unchecked())) };
            }
            self.new_presenter(
                PresentTarget::Layer { layer },
                width,
                height,
                limit,
                Some(installed_colorspace),
            )
        })
    }

    fn new_presenter(
        &self,
        target: PresentTarget,
        width: usize,
        height: usize,
        flight_limit: usize,
        installed_layer_colorspace: Option<Retained<CGColorSpace>>,
    ) -> Result<MetalPresenter, MetalError> {
        let event = self
            .device()
            .newSharedEvent()
            .ok_or_else(|| MetalError::new("newSharedEvent", "presentation event unavailable"))?;
        event.setSignaledValue(0);
        let presented_timing = Arc::new(PresentedTiming::new());
        let presented_handler: RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLDrawable>>)> = {
            let timing = Arc::clone(&presented_timing);
            RcBlock::new(move |presented: NonNull<ProtocolObject<dyn MTLDrawable>>| {
                // SAFETY: Metal invokes the handler with a valid drawable pointer.
                timing.record(unsafe { presented.as_ref() }.presentedTime());
            })
        };
        let queue = Message::retain(self.queue());
        let queue_residency_set = adopt_present_residency_set(&target);
        let presenter = MetalPresenter {
            flight_limit,
            device: Message::retain(self.device()),
            queue,
            queue_residency_set,
            queue_residency_last_refresh: Instant::now(),
            event,
            target,
            width,
            height,
            next_sequence: 1,
            retired_sequence: 0,
            gpu_sampled_sequence: 0,
            submitted: VecDeque::with_capacity(flight_limit),
            source_ring: [None, None, None],
            staging_buffers: RefCell::new(StagingBufferRing::new()),
            pipelines: PresentPipelines::default(),
            post_processor: None,
            last_frame_instant: None,
            stats: PresentationStats::default(),
            presented_timing,
            presented_handler,
            present_30hz_pacing: std::env::var_os("XENORA_PRESENT_30HZ_PACING")
                .is_some_and(|value| value == "1"),
            display_link_active: false,
            display_link_timed_pacing_refused: false,
            metalfx_mode: metalfx_mode_from_env(),
            spatial_stage: MetalFxSpatialStage::new(),
            lanczos_stage: MetalFxLanczosStage::new(),
            temporal_stage: Some(Box::new(crate::temporal::Temporal::default())),
            interpolator: None,
            temporal_fallback_logged: false,
            live_resize: false,
            live_resize_fallback_logged: false,
            installed_layer_colorspace,
            layer_colorspace_divergence_logged: false,
        };
        // Present-quad pipelines, samplers and the quad render pass are
        // created on first demand in `ensure_present_quad`, never here:
        // construction performs no shader or PSO work. A runtime that
        // cannot build them surfaces the Metal error from that first
        // request (a named operation, never a silent fallback) instead of
        // refusing an otherwise usable presenter at startup.
        Ok(presenter)
    }
}

/// Prepared MetalFX stage for one frame (see `prepare_metalfx_stage`).
enum PreparedMetalFxStage {
    Conventional { lanczos_requested: bool },
    Spatial(MetalFxSpatialPrepared),
    Lanczos(MetalFxLanczosPrepared),
}

impl MetalPresenter {
    /// Return the configured layer for an AppKit integration, or `None` in
    /// headless mode. The layer must only be attached on the main thread.
    pub fn layer(&self) -> Option<Retained<CAMetalLayer>> {
        match &self.target {
            PresentTarget::Layer { layer } => Some(layer.clone()),
            PresentTarget::Headless { .. } => None,
        }
    }

    pub fn extent(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Whether a residency set is attached to the present queue for
    /// this presenter. Only layer mode on macOS 26+ attaches one (the
    /// layer's auto-tracking set); headless mode never does, and a
    /// failed platform gate in layer mode (logged at construction)
    /// also yields `false`. `false` means Metal manages residency on
    /// demand, as it did before queue residency existed here.
    #[must_use]
    pub fn queue_residency_set_active(&self) -> bool {
        self.queue_residency_set.is_active()
    }

    /// Owned snapshot of the presenter metrics, refreshed with the on-glass
    /// timing recorded asynchronously by drawable presented handlers.
    /// Returns an owned clone (not a reference) because that timing is
    /// updated from Metal's presented-handler queue, outside `&mut self`.
    pub fn stats(&self) -> PresentationStats {
        let mut snapshot = self.stats.clone();
        // Staging allocations are counted in the staging ring, not the
        // plain stats field: `encode_upload_rgba8` takes `&self`, so it
        // cannot increment `self.stats`. Fold the ring count in here so
        // the reported value is the real number of allocations (before
        // this ring it stayed 0 while every upload allocated afresh).
        snapshot.staging_buffer_allocations = snapshot
            .staging_buffer_allocations
            .saturating_add(self.staging_buffers.borrow().allocations);
        // The residency-removal fields need no folding: they stay zero
        // (no owned set, no deferred removals — see the field docs).
        // The `gpu_*` fields need no folding here: they live in the plain
        // stats (retirement is `&mut self`), so the clone above already
        // carries the accumulated samples.
        self.presented_timing.snapshot_into(&mut snapshot);
        snapshot
    }

    /// Attach an optional future spatial/temporal post-processor (such as a
    /// MetalFX scaler or frame-interpolation controller).
    ///
    /// The processor's [`PresentationPostProcessor::metalfx_mode`] also
    /// sets this presenter's MetalFX mode (`None` resets it to `Off`), so
    /// the existing `post_processor_for_mode(mode)` call site drives the
    /// spatial encode stage without a new wiring path: explicit CLI modes
    /// win over the construction-time environment value.
    pub fn set_post_processor(&mut self, processor: Option<Box<dyn PresentationPostProcessor>>) {
        self.metalfx_mode = processor
            .as_ref()
            .map_or(MetalFxMode::Off, |processor| processor.metalfx_mode());
        self.post_processor = processor;
    }

    /// Set the MetalFX mode directly (the encode-capable counterpart of
    /// [`Self::set_post_processor`]). `Spatial` enables the spatial stage;
    /// `Temporal` enables the temporal dispatch branch (which still
    /// needs complete packet inputs and an installed
    /// [`TemporalScalerStage`] to encode anything); `Interpolation` is
    /// refused-logged by `metalfx.rs` when a post-processor is attached
    /// and otherwise behaves as `Off` here.
    pub fn set_metalfx_mode(&mut self, mode: MetalFxMode) {
        self.metalfx_mode = mode;
    }

    /// The MetalFX mode currently driving this presenter.
    #[must_use]
    pub const fn metalfx_mode(&self) -> MetalFxMode {
        self.metalfx_mode
    }

    /// Replace the native stage or disable temporal scaling with `None`.
    pub fn set_temporal_stage(&mut self, stage: Option<Box<dyn TemporalScalerStage>>) {
        self.temporal_stage = stage;
    }

    /// Whether a temporal stage is currently installed. Pure
    /// observation of the slot above; `temporal_route` asks the same
    /// question per frame.
    #[must_use]
    pub const fn temporal_stage_installed(&self) -> bool {
        self.temporal_stage.is_some()
    }

    /// Mark whether a `CAMetalDisplayLink` is currently driving this
    /// presenter (default `false`).
    ///
    /// While active, [`PresentFrame::finish`] / `finish_and_wait` refuse the
    /// `XENORA_PRESENT_30HZ_PACING` timed present (`presentDrawable:
    /// afterMinimumDuration:` asserts under a display link), log the refusal
    /// once per activation, and fall back to plain `presentDrawable:`. With
    /// the flag clear, the construction-time pacing setting applies exactly
    /// as before. The caller must pair activation with actually attaching
    /// the link, and clear it when the link is invalidated.
    pub fn set_display_link_active(&mut self, active: bool) {
        self.display_link_active = active;
        if !active {
            self.display_link_timed_pacing_refused = false;
        }
    }

    /// Whether a `CAMetalDisplayLink` is currently driving this presenter.
    #[must_use]
    pub const fn display_link_active(&self) -> bool {
        self.display_link_active
    }

    /// Mark whether the window hosting this presenter is in a live
    /// resize (default `false`). While set, both MetalFX encode paths
    /// bypass their stages entirely and present conventionally —
    /// mirroring the Swift plan's `liveResize` rule — so no scaler or
    /// intermediate is recreated for intermediate sizes. The existing
    /// stage state is kept untouched and reused once the caller clears
    /// the flag at the settled size. The caller (window integration)
    /// owns driving this from the view's live-resize state.
    pub fn set_live_resize(&mut self, active: bool) {
        self.live_resize = active;
        if !active {
            self.live_resize_fallback_logged = false;
        }
    }

    /// Whether a live window resize is currently suppressing the
    /// MetalFX stages.
    #[must_use]
    pub const fn live_resize(&self) -> bool {
        self.live_resize
    }

    /// Re-verify the layer still carries the sRGB colorspace installed
    /// at construction. Headless presenters have none and pass. On
    /// divergence this logs once per episode and refuses the acquire,
    /// beside the device/format/pacing checks (the layer is handed
    /// out by [`Self::layer`], so an external mutation would otherwise
    /// silently change how presented bytes are color-matched).
    fn verify_installed_layer_colorspace(&mut self) -> Result<(), MetalError> {
        let installed = self
            .installed_layer_colorspace
            .as_ref()
            .map(|space| Retained::as_ptr(space) as usize);
        let Some(installed) = installed else {
            return Ok(());
        };
        let current = match &self.target {
            PresentTarget::Layer { layer } => layer_colorspace(layer) as usize,
            PresentTarget::Headless { .. } => return Ok(()),
        };
        if layer_colorspace_matches(Some(installed), current) {
            self.layer_colorspace_divergence_logged = false;
            return Ok(());
        }
        if !self.layer_colorspace_divergence_logged {
            self.layer_colorspace_divergence_logged = true;
            eprintln!(
                "[presentation] CAMetalLayer colorspace no longer matches the sRGB \
                 colorspace installed at construction (installed {installed:#x}, \
                 current {current:#x}); refusing to present until it is restored"
            );
        }
        Err(MetalError::new(
            "colorspace",
            "layer colorspace diverged from the sRGB colorspace installed at construction",
        ))
    }

    /// Route and prepare the MetalFX stage for one frame: spatial for
    /// strict upscales, Lanczos for downscales and for upscales the
    /// spatial scaler cannot serve, conventional otherwise (including
    /// the whole live-resize episode, during which neither stage's
    /// `ensure` is called). Shared by the bytes and texture encode
    /// paths; encoding itself still happens at each path's existing
    /// encode point.
    fn prepare_metalfx_stage(
        &mut self,
        input: (usize, usize),
        output: (usize, usize),
        input_format: MTLPixelFormat,
    ) -> PreparedMetalFxStage {
        // Prewarm the scaler for the ACTUAL source format (texture path:
        // BGRA8 retained targets) instead of the RGBA8 guess, so encode
        // never needs format adaptation. Unsupported formats keep the
        // guess and fall back conventionally at encode, as before.
        let spatial_config = |input: (usize, usize), output: (usize, usize)| {
            let mut config = MetalFxSpatialConfig::new(input, output);
            if spatial_supported_input_format(input_format) {
                config.input_format = input_format;
            }
            config
        };
        if self.metalfx_mode != MetalFxMode::Spatial {
            return PreparedMetalFxStage::Conventional {
                lanczos_requested: false,
            };
        }
        if self.live_resize {
            if !self.live_resize_fallback_logged {
                self.live_resize_fallback_logged = true;
                eprintln!(
                    "[metalfx] live window resize: presenting conventionally until \
                     resizing settles (existing scaler/intermediate kept)"
                );
            }
            return PreparedMetalFxStage::Conventional {
                lanczos_requested: false,
            };
        }
        match metalfx_route(self.metalfx_mode, input, output, true, false) {
            MetalFxRoute::Conventional => {
                if input == output {
                    // Equal extents: let the spatial stage's
                    // `not-an-upscale` refusal log once (it creates no
                    // scaler); the frame takes the conventional quad.
                    let _ = self
                        .spatial_stage
                        .ensure(&self.device, spatial_config(input, output));
                }
                PreparedMetalFxStage::Conventional {
                    lanczos_requested: false,
                }
            }
            MetalFxRoute::Lanczos => self.prepare_lanczos_stage(input, output),
            MetalFxRoute::Spatial => match self
                .spatial_stage
                .ensure(&self.device, spatial_config(input, output))
            {
                Some(prepared) => PreparedMetalFxStage::Spatial(prepared),
                // Spatial unavailable (OS/device) or creation failed:
                // Lanczos carries the upscale instead.
                None => self.prepare_lanczos_stage(input, output),
            },
        }
    }

    /// Prepare the Lanczos stage, reusing the spatial stage's
    /// intermediate when it already matches the output shape safely.
    fn prepare_lanczos_stage(
        &mut self,
        input: (usize, usize),
        output: (usize, usize),
    ) -> PreparedMetalFxStage {
        let config = MetalFxLanczosConfig::new(input, output);
        let reusable =
            self.spatial_stage
                .intermediate_for(output.0, output.1, config.output_format);
        match self
            .lanczos_stage
            .ensure(&self.device, config, reusable.as_ref())
        {
            Some(prepared) => PreparedMetalFxStage::Lanczos(prepared),
            None => PreparedMetalFxStage::Conventional {
                lanczos_requested: true,
            },
        }
    }

    /// Try to encode one temporal upscale for a texture present and
    /// return the stage's private output texture, or `None` to fall
    /// back to sampling `color` conventionally (the caller keeps its
    /// sampled texture untouched, so the frame presents exactly as a
    /// `Temporal`-mode frame does today). Every refusal logs once per
    /// presenter lifetime via `temporal_fallback_logged`.
    ///
    /// Caller (the texture encode path) has already established via
    /// [`temporal_route`] that the packet is complete and the geometry
    /// is a strict upscale; this helper still re-checks texture
    /// completeness and same-device/2D/single-sample/non-framebuffer
    /// shape for depth and motion before handing anything to the
    /// stage, because those are presenter-side invariants, not
    /// stage-side ones. Format support (which depth/motion formats
    /// the scaler accepts) stays the stage's judgement in `ensure`.
    fn encode_temporal_stage(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        color: &ProtocolObject<dyn MTLTexture>,
        inputs: &TemporalFrameInputs,
        output: (usize, usize),
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let stage = self.temporal_stage.as_mut()?;
        let (Some(depth_source), Some(motion_source)) = (&inputs.depth, &inputs.motion) else {
            log_temporal_fallback_once(&mut self.temporal_fallback_logged, "incomplete-inputs");
            return None;
        };
        let depth = &depth_source.0;
        let motion = &motion_source.0;
        for texture in [depth, motion] {
            let same_device = std::ptr::eq(Retained::as_ptr(&texture.device()), &*self.device);
            if !same_device
                || texture.textureType() != MTLTextureType::Type2D
                || texture.sampleCount() != 1
                || texture.isFramebufferOnly()
                || texture.storageMode() == MTLStorageMode::Memoryless
            {
                log_temporal_fallback_once(&mut self.temporal_fallback_logged, "input-shape");
                return None;
            }
        }
        let config = TemporalScalerConfig::new(
            (color.width(), color.height()),
            output,
            color.pixelFormat(),
            depth.pixelFormat(),
            motion.pixelFormat(),
        );
        let Some(prepared) = stage.ensure(&self.device, config) else {
            log_temporal_fallback_once(
                &mut self.temporal_fallback_logged,
                "unsupported scaler configuration",
            );
            return None;
        };
        if !color.usage().contains(prepared.required_color_usage)
            || !depth.usage().contains(prepared.required_depth_usage)
            || !motion.usage().contains(prepared.required_motion_usage)
        {
            log_temporal_fallback_once(&mut self.temporal_fallback_logged, "input-usage");
            return None;
        }
        if stage.encode(command, color, inputs) {
            Some(prepared.output_texture.clone())
        } else {
            log_temporal_fallback_once(&mut self.temporal_fallback_logged, "encode-refused");
            None
        }
    }

    /// Ensure the reusable cached source texture in slot `(sequence - 1) % 3`
    /// matches `width x height` RGBA8Unorm in Apple unified shared memory
    /// with at least `required_usage` usage bits. The conventional path
    /// requires only `ShaderRead`; the spatial stage passes its scaler's
    /// `colorTextureUsage` on top, which widens the allocation (a cache
    /// entry allocated before spatial was enabled misses and reallocates).
    fn acquire_reusable_source_texture(
        &mut self,
        sequence: u64,
        width: usize,
        height: usize,
        required_usage: MTLTextureUsage,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        validate_present_extent(width, height)?;
        let slot = usize::try_from(sequence.saturating_sub(1))
            .map_err(|_| MetalError::new("presentation sequence", "sequence does not fit usize"))?
            % MAX_PRESENT_FRAMES_IN_FLIGHT;
        if let Some(cached) = &self.source_ring[slot]
            && cached.width == width
            && cached.height == height
            && cached.usage.contains(required_usage)
        {
            self.stats.source_texture_reuses += 1;
            return Ok(cached.texture.clone());
        }
        // SAFETY: Dimensions were validated above and RGBA8Unorm is valid on all Apple GPUs.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                PRESENT_PIXEL_FORMAT,
                width,
                height,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(required_usage);
        let texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "reusable source presentation texture allocation failed",
                )
            })?;
        self.stats.source_texture_allocations += 1;
        self.source_ring[slot] = Some(CachedSourceTexture {
            width,
            height,
            usage: required_usage,
            texture: texture.clone(),
        });
        Ok(texture)
    }

    /// Creates exactly the present-quad variant this call will use: the PSO
    /// for `format` and the sampler for `filter`. Each variant is cached
    /// independently, a cached variant is never rebuilt, and a failed build
    /// leaves only its own slot empty so the next request retries it without
    /// disturbing the others. Nothing is created before a real request.
    fn ensure_present_quad(
        &mut self,
        format: MTLPixelFormat,
        filter: UpscaleFilter,
        encode_srgb: bool,
    ) -> Result<&PresentPipelines, MetalError> {
        if self.pipelines.pso(format, encode_srgb).is_none() {
            let device = &self.device;
            get_or_try_init(self.pipelines.pso_slot(format, encode_srgb), || {
                let options = compile_options()?;
                let library = compile_static_library(device, PRESENT_SHADER_SOURCE, &options)?;
                let vertex = find_function(&library, "xenora_present_vertex")?;
                let fragment_name = if encode_srgb {
                    "xenora_present_fragment_srgb"
                } else {
                    "xenora_present_fragment"
                };
                let fragment = find_function(&library, fragment_name)?;
                build_present_pso(device, &vertex, &fragment, format)
            })?;
        }
        if self.pipelines.sampler(filter).is_none() {
            let device = &self.device;
            get_or_try_init(self.pipelines.sampler_slot(filter), || {
                MetalSampler::new(device, present_sampler_desc(filter))
            })?;
        }
        if self.pipelines.quad_render_pass.is_none() {
            self.pipelines.quad_render_pass = Some(new_quad_render_pass());
        }
        Ok(&self.pipelines)
    }

    /// Resize the surface after every submitted frame has completed. Headless
    /// textures are recreated as a bounded ring; a layer receives a new explicit
    /// drawable size. Waiting here preserves the three-frame bound across the
    /// exchange rather than adding a new ring beside the old in-flight ring.
    ///
    /// A layer may be resized to a zero width or height to represent a minimized
    /// or invisible native view. Acquisition then exercises the bounded drawable
    /// loss path instead of treating minimization as a fatal backend error.
    /// Headless rings do not have a meaningful zero-sized target and reject it.
    pub fn resize(&mut self, width: usize, height: usize) -> Result<(), MetalError> {
        validate_resize_extent(
            matches!(self.target, PresentTarget::Headless { .. }),
            width,
            height,
        )?;
        self.retire_through(self.next_sequence.saturating_sub(1))?;
        // No residency-set update follows the swap, and none is needed
        // before it: `retire_through` above has waited for every
        // submitted frame, so the GPU is finished with the outgoing
        // ring (and no `PresentFrame` can be alive across this `&mut
        // self` call to hold a clone of it). The assignment below
        // therefore releases the replaced ring synchronously, inside
        // this resize commit — all of it, immediately — instead of
        // deferring its removal from a queue residency set over later
        // acquires. There is no pending-removal queue any more.
        autoreleasepool(|_| {
            match &mut self.target {
                PresentTarget::Headless { ring } => {
                    *ring = new_present_textures(&self.device, width, height)?;
                }
                PresentTarget::Layer { layer } => {
                    layer.setDrawableSize(CGSize::new(width as f64, height as f64));
                }
            }
            self.width = width;
            self.height = height;
            self.stats.resizes += 1;
            Ok(())
        })?;
        // Layer mode needs nothing here either: its set is
        // layer-managed, tracks the drawables itself across a drawable
        // size change, and its contents must not be modified. Headless
        // mode has no set (see `adopt_present_residency_set`),
        // and its replaced ring already dropped in the assignment
        // above — nothing is deferred to later acquires.
        Ok(())
    }

    /// Acquire the next frame after enforcing the bounded frames-in-flight
    /// timeline. A layer whose drawable is temporarily unavailable returns an
    /// explicit error instead of blocking forever.
    ///
    /// Callers on a latency-sensitive thread (e.g. the window/main thread)
    /// should call this as late as possible in the frame: `nextDrawable`
    /// can block that thread until the layer's drawable timeout
    /// (`allowsNextDrawableTimeout`, up to ~1 s on a starved pool) while it
    /// waits for a recycled drawable. Display-link callers avoid the call
    /// entirely via [`Self::acquire_frame_with_drawable`].
    ///
    /// Every wait on this path is bounded — retirement
    /// ([`PRESENT_WAIT_TIMEOUT`]), the previous-frame CPU hold
    /// ([`PREVIOUS_FRAME_HOLD_TIMEOUT`]) and `nextDrawable` (~1 s) — and
    /// each failure leaves the sequence unconsumed, so a caller may
    /// retry the acquire on a later tick instead of losing the thread
    /// to an unbounded block.
    pub fn acquire_frame(&mut self) -> Result<PresentFrame<'_>, MetalError> {
        autoreleasepool(|_| {
            let sequence = self.next_sequence;
            if sequence > self.flight_limit as u64 {
                let required = sequence - self.flight_limit as u64;
                self.retire_through(required)?;
            }
            if self.width == 0 || self.height == 0 {
                return Err(MetalError::new(
                    "nextDrawable",
                    "zero-sized layer has no drawable",
                ));
            }
            // Hold the previous frame's event on the CPU before any
            // command buffer exists: an encoded GPU event wait left
            // unsatisfied past Metal's ~5 s window fails this frame's
            // buffer and loses its signal, stalling every frame behind
            // it. Already-signaled frames take the previous path with
            // no wait at all.
            if sequence > 1 {
                self.hold_previous_frame_on_cpu(sequence - 1)?;
            }

            // Acquire and validate the drawable (or ring texture) BEFORE
            // allocating a command buffer: every failure below this point
            // — pacing-contract mutation, `nextDrawable` timeout, extent
            // mismatch — then returns without discarding an encoded
            // command buffer, and the sequence stays unconsumed for a
            // later retry. On the success path the command buffer is
            // still created and its event wait encoded before the frame
            // is vended, exactly as before.
            let (texture, drawable) = match &mut self.target {
                PresentTarget::Headless { ring } => {
                    let index = (usize::try_from(sequence - 1).map_err(|_| {
                        MetalError::new("presentation sequence", "sequence does not fit usize")
                    })?) % ring.len();
                    (ring[index].clone(), None)
                }
                PresentTarget::Layer { layer } => {
                    // Re-validate the whole pacing contract, not just the
                    // acquisition timeout: `displaySyncEnabled` is the sole
                    // vsync control and `maximumDrawableCount` is the pool
                    // depth the flight limit is paired with (see layer
                    // construction). The layer is handed out by
                    // [`Self::layer`], so an external mutation that
                    // disabled sync or shrank the pool would otherwise
                    // silently turn paced presents into uncapped ones, or
                    // starve the pool into full-timeout `nextDrawable`
                    // stalls, with no error anywhere.
                    if !layer.allowsNextDrawableTimeout()
                        || !layer.displaySyncEnabled()
                        || !layer.framebufferOnly()
                        || layer.maximumDrawableCount() != MAX_PRESENT_FRAMES_IN_FLIGHT
                        || layer.device().is_none_or(|device| {
                            !std::ptr::eq(Retained::as_ptr(&device), &*self.device)
                        })
                        || layer.pixelFormat() != LAYER_PIXEL_FORMAT
                    {
                        return Err(MetalError::new(
                            "nextDrawable",
                            "layer no longer has the configured device, format, \
                             display sync, drawable count, framebuffer-only or timeout",
                        ));
                    }
                    let drawable = layer.nextDrawable().ok_or_else(|| {
                        MetalError::new(
                            "nextDrawable",
                            "CAMetalLayer returned no drawable before its timeout",
                        )
                    })?;
                    let texture = drawable.texture();
                    if !std::ptr::eq(Retained::as_ptr(&texture.device()), &*self.device)
                        || texture.pixelFormat() != LAYER_PIXEL_FORMAT
                        || texture.width() != self.width
                        || texture.height() != self.height
                    {
                        return Err(MetalError::new(
                            "nextDrawable",
                            "drawable does not match configured device, format or extent",
                        ));
                    }
                    (texture, Some(drawable))
                }
            };

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "presentation command buffer creation failed",
                )
            })?;
            // Commands on a queue may overlap: each presentation depends on
            // the prior event signal so a later sequence cannot bypass it.
            // The CPU hold above has already observed that signal, and
            // signaled values are monotonic, so this encoded wait is
            // satisfied and cannot age into the event-wait timeout.
            if sequence > 1 {
                command.encodeWaitForEvent_value((*self.event).as_ref(), sequence - 1);
            }

            Ok(PresentFrame {
                spatial_requested: false,
                spatial_encoded: false,
                lanczos_requested: false,
                lanczos_encoded: false,
                temporal_requested: false,
                temporal_encoded: false,
                intermediate_encoded: false,
                intermediate_warmup: false,
                presenter: self,
                sequence,
                texture,
                drawable,
                command,
            })
        })
    }

    /// Acquire the next frame from a caller-supplied drawable instead of
    /// calling `nextDrawable` on the layer.
    ///
    /// This is the `CAMetalDisplayLink` companion to [`Self::acquire_frame`]:
    /// a display-link callback must draw into `update.drawable()` and never
    /// call `nextDrawable` there (the link already vends the drawable for
    /// that tick). Command-buffer creation and the sequence-event wait
    /// mirror `acquire_frame`, but the frames-in-flight retirement is
    /// non-blocking here: it retires only frames already complete and
    /// defers the tick with a retryable error otherwise, so the callback
    /// never waits on the shared presentation event. The previous
    /// frame's signal is likewise not held on the CPU here
    /// (see `previous_frame_cpu_hold_required`): blocking the link
    /// callback would collapse the flight limit to depth 1 and overrun
    /// the tick's target presentation time. The
    /// layer/device validation is mirrored too — including the
    /// `displaySyncEnabled` / `maximumDrawableCount` pacing contract,
    /// which still governs the finish-path present and the pool the
    /// display link vends from — except `allowsNextDrawableTimeout`,
    /// which only governs the `nextDrawable` call this method skips. The
    /// supplied drawable must belong to this presenter's layer and its
    /// texture must match the configured device,
    /// `LAYER_PIXEL_FORMAT` and extent, or acquisition fails without
    /// consuming the sequence number. Headless presenters have no layer to
    /// supply a drawable, so they refuse it rather than silently falling
    /// back to the ring.
    ///
    /// The drawable is `CAMetalDrawable`, not plain `MTLDrawable`:
    /// `CAMetalDisplayLinkUpdate::drawable()` returns that type, `MTLDrawable`
    /// exposes no `texture()` to validate against, and it is the type
    /// [`PresentFrame`] stores. `&mut self` (not `&self`) matches
    /// `acquire_frame`, because the returned frame borrows the presenter
    /// mutably. Callers driving a real display link must also call
    /// [`Self::set_display_link_active`] so the finish path refuses timed
    /// presents; this method deliberately does not set that flag itself.
    pub fn acquire_frame_with_drawable(
        &mut self,
        drawable: &ProtocolObject<dyn CAMetalDrawable>,
    ) -> Result<PresentFrame<'_>, MetalError> {
        autoreleasepool(|_| {
            let sequence = self.next_sequence;
            if sequence > self.flight_limit as u64 {
                let required = sequence - self.flight_limit as u64;
                // Never wait here: this runs in the display-link callback
                // (the main run-loop thread), and blocking it on the
                // shared presentation event overruns the tick's target
                // presentation time. Retire only frames already complete;
                // otherwise defer this tick (no sequence consumed), which
                // the caller retries on the next tick.
                if !self.try_retire_through(required)? {
                    return Err(MetalError::new(
                        "presentation wait",
                        format!(
                            "frame {required} has not completed; display-link acquire \
                             is non-blocking and defers this tick"
                        ),
                    ));
                }
            }
            if self.width == 0 || self.height == 0 {
                return Err(MetalError::new(
                    "acquire_frame_with_drawable",
                    "zero-sized layer has no drawable",
                ));
            }
            // Display-link path: do NOT hold the previous frame's
            // signal on the CPU (see `previous_frame_cpu_hold_required`).
            // Blocking this callback until frame `sequence - 1` signals
            // serializes encode behind the previous frame's GPU
            // completion, collapsing the `flight_limit` pipeline to
            // depth 1: a previous frame still queued behind guest work
            // makes the callback overrun its target presentation time,
            // so the system drops/coalesces ticks (67 ms gaps at the
            // pinned 30 Hz guest rate). Ordering is preserved by the
            // encoded event wait below, and a terminally failed
            // previous frame still fails fast here. The ~5 s
            // event-wait aging the CPU hold guards against cannot
            // accumulate on this path: the next acquire's
            // `retire_through(sequence - flight_limit)` bounds an
            // unsignaled wait to the 1 s `PRESENT_WAIT_TIMEOUT` before
            // it errors without consuming a sequence number.
            if sequence > 1 {
                if previous_frame_cpu_hold_required(true) {
                    self.hold_previous_frame_on_cpu(sequence - 1)?;
                } else {
                    self.check_previous_frame_blocker(sequence - 1)?;
                }
            }

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "presentation command buffer creation failed",
                )
            })?;
            // Commands on a queue may overlap: each presentation depends on
            // the prior event signal so a later sequence cannot bypass it.
            // On this display-link path the CPU has not held that signal
            // (see the blocker check above); the encoded wait itself
            // provides the ordering, and the next acquire's bounded
            // retirement caps how long an unsatisfied wait can age.
            if sequence > 1 {
                command.encodeWaitForEvent_value((*self.event).as_ref(), sequence - 1);
            }
            let (texture, retained_drawable) = match &mut self.target {
                PresentTarget::Headless { .. } => {
                    return Err(MetalError::new(
                        "acquire_frame_with_drawable",
                        "headless presenter has no CAMetalLayer drawable; \
                         use acquire_frame for the texture ring",
                    ));
                }
                PresentTarget::Layer { layer } => {
                    if !layer.displaySyncEnabled()
                        || !layer.framebufferOnly()
                        || layer.maximumDrawableCount() != MAX_PRESENT_FRAMES_IN_FLIGHT
                        || layer.device().is_none_or(|device| {
                            !std::ptr::eq(Retained::as_ptr(&device), &*self.device)
                        })
                        || layer.pixelFormat() != LAYER_PIXEL_FORMAT
                    {
                        return Err(MetalError::new(
                            "acquire_frame_with_drawable",
                            "layer no longer has the configured device, format, \
                             display sync, drawable count or framebuffer-only",
                        ));
                    }
                    let drawable_layer = drawable.layer();
                    if !std::ptr::eq(&*drawable_layer, &**layer) {
                        return Err(MetalError::new(
                            "acquire_frame_with_drawable",
                            "drawable does not belong to this presenter's layer",
                        ));
                    }
                    let texture = drawable.texture();
                    if !std::ptr::eq(Retained::as_ptr(&texture.device()), &*self.device)
                        || texture.pixelFormat() != LAYER_PIXEL_FORMAT
                        || texture.width() != self.width
                        || texture.height() != self.height
                    {
                        return Err(MetalError::new(
                            "acquire_frame_with_drawable",
                            "drawable does not match configured device, format or extent",
                        ));
                    }
                    (texture, Message::retain(drawable))
                }
            };

            Ok(PresentFrame {
                spatial_requested: false,
                spatial_encoded: false,
                lanczos_requested: false,
                lanczos_encoded: false,
                temporal_requested: false,
                temporal_encoded: false,
                intermediate_encoded: false,
                intermediate_warmup: false,
                presenter: self,
                sequence,
                texture,
                drawable: Some(retained_drawable),
                command,
            })
        })
    }

    /// Present one caller-supplied GPU texture with zero CPU frame
    /// copies: acquire a frame, encode it from `source` via
    /// [`PresentFrame::encode_present_texture`], and finish it. The
    /// acquisition/retirement and present semantics are exactly
    /// [`Self::acquire_frame`]'s plus `finish`'s; callers that need to
    /// count a failed drawable acquisition themselves (the window
    /// mailbox loop) should use those two steps directly instead.
    ///
    /// See `encode_present_texture` for the source validation rules and
    /// the caller's retention/ordering obligations.
    pub fn present_texture(
        &mut self,
        source: &ProtocolObject<dyn MTLTexture>,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentedFrame, MetalError> {
        let mut frame = self.acquire_frame()?;
        frame.encode_present_texture(source, filter, aspect_fit)?;
        frame.finish()
    }

    /// Present one CPU pixel buffer into a caller-supplied (display-link)
    /// drawable: acquire via [`Self::acquire_frame_with_drawable`], encode
    /// via [`PresentFrame::encode_present_rgba8_scaled`], and finish.
    /// `finish` takes the plain `presentDrawable:` path whenever
    /// [`Self::set_display_link_active`] has been called, which timed
    /// presents require (they assert under an active `CAMetalDisplayLink`).
    pub fn present_rgba8_with_drawable(
        &mut self,
        drawable: &ProtocolObject<dyn CAMetalDrawable>,
        rgba8: &[u8],
        src_width: usize,
        src_height: usize,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentedFrame, MetalError> {
        let mut frame = self.acquire_frame_with_drawable(drawable)?;
        frame.encode_present_rgba8_scaled(rgba8, src_width, src_height, filter, aspect_fit)?;
        frame.finish()
    }

    /// Present one caller-supplied GPU texture into a caller-supplied
    /// (display-link) drawable, with no CPU frame copies. The
    /// display-link companion to [`Self::present_texture`]; see
    /// [`Self::present_rgba8_with_drawable`] for the plain-present rule.
    pub fn present_texture_with_drawable(
        &mut self,
        drawable: &ProtocolObject<dyn CAMetalDrawable>,
        source: &ProtocolObject<dyn MTLTexture>,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentedFrame, MetalError> {
        let mut frame = self.acquire_frame_with_drawable(drawable)?;
        frame.encode_present_texture(source, filter, aspect_fit)?;
        frame.finish()
    }

    /// Present one caller-supplied GPU texture with optional temporal
    /// inputs, with no CPU frame copies: acquire a frame, encode it
    /// via [`PresentFrame::encode_present_texture_with_temporal`], and
    /// finish it. The display-link companion for callers that carry
    /// temporal inputs is the `acquire_frame_with_drawable` +
    /// `encode_present_texture_with_temporal` pair directly. See that
    /// method for when temporal engages versus the conventional
    /// fallback; with `temporal: None` this is [`Self::present_texture`].
    pub fn present_texture_with_temporal(
        &mut self,
        source: &ProtocolObject<dyn MTLTexture>,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
        temporal: Option<&TemporalFrameInputs>,
    ) -> Result<PresentedFrame, MetalError> {
        let mut frame = self.acquire_frame()?;
        frame.encode_present_texture_with_temporal(source, filter, aspect_fit, temporal)?;
        frame.finish()
    }

    /// Highest contiguous frame number with both a signaled event and a
    /// successful terminal command status. A later signal alone cannot advance
    /// this value past a failed or unfinished command.
    pub fn completed_sequence(&self) -> u64 {
        let signaled = self.event.signaledValue();
        let mut completed = self.retired_sequence;
        for frame in &self.submitted {
            if frame.sequence != completed + 1
                || frame.sequence > signaled
                || frame.command.status() != MTLCommandBufferStatus::Completed
            {
                break;
            }
            completed = frame.sequence;
        }
        completed
    }

    /// Wait until every submitted frame has completed successfully on the GPU.
    /// A frame dropped before submission does not leave a sequence hole. A
    /// timeout leaves the tracked commands intact for a later retry; a command
    /// error remains visible on later waits and prevents unsafe ring reuse.
    pub fn flush(&self) -> Result<(), MetalError> {
        let submitted = self.next_sequence.saturating_sub(1);
        self.wait_for_frame(submitted)
    }

    fn retire_through(&mut self, sequence: u64) -> Result<(), MetalError> {
        self.wait_for_frame(sequence)?;
        self.retire_completed_through(sequence);
        Ok(())
    }

    /// Retire already-complete frames up to `sequence` without waiting.
    /// Returns whether `sequence` is retired afterwards.
    ///
    /// The pop target is capped by [`nonblocking_retire_target`] at the
    /// contiguous completed sequence, so an in-flight frame is never
    /// popped and its ring/staging slot is never reused while the GPU may
    /// still read it. A terminal command error or an untracked frame that
    /// can never signal fails fast through
    /// [`Self::check_previous_frame_blocker`]; a merely running frame
    /// defers the tick instead of blocking the caller.
    fn try_retire_through(&mut self, sequence: u64) -> Result<bool, MetalError> {
        if sequence <= self.retired_sequence {
            return Ok(true);
        }
        self.check_previous_frame_blocker(sequence)?;
        let completed = self.completed_sequence();
        self.retire_completed_through(nonblocking_retire_target(sequence, completed));
        Ok(self.retired_sequence >= sequence)
    }

    /// Pop every submitted frame up to `sequence` and fold its GPU
    /// timestamps into the stats. The caller must already have
    /// established that each such frame is complete (a successful
    /// `wait_for_frame`, or a target capped by `completed_sequence`).
    fn retire_completed_through(&mut self, sequence: u64) {
        while self
            .submitted
            .front()
            .is_some_and(|frame| frame.sequence <= sequence)
        {
            // The caller established completion: `wait_for_frame` only
            // returns once every queued frame up to `sequence` was
            // observed `Completed` (a terminal status) with its shared
            // event signaled, and the non-blocking caller caps
            // `sequence` at `completed_sequence()`. Each such command
            // buffer's GPU timestamps are therefore final. Sample them
            // here, before the frame is popped. The watermark advances
            // on the first attempt
            // whether or not the timestamps pass the guard, so each
            // sequence is sampled at most once across repeated calls.
            let (frame_sequence, duration_ns) = {
                let frame = self.submitted.front().expect("front checked above");
                let duration_ns = if frame.sequence > self.gpu_sampled_sequence {
                    gpu_duration_ns(frame.command.GPUStartTime(), frame.command.GPUEndTime())
                } else {
                    None
                };
                (frame.sequence, duration_ns)
            };
            if frame_sequence > self.gpu_sampled_sequence {
                self.gpu_sampled_sequence = frame_sequence;
                if let Some(duration_ns) = duration_ns {
                    record_gpu_sample(&mut self.stats, duration_ns);
                }
            }
            let frame = self.submitted.pop_front().expect("front checked above");
            self.retired_sequence = frame.sequence;
        }
    }

    fn wait_for_frame(&self, sequence: u64) -> Result<(), MetalError> {
        if sequence <= self.retired_sequence {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            let signaled = self.event.signaledValue();
            let mut completed = self.retired_sequence;
            // Check every relevant command, even if a later shared-event value
            // already signaled. The signal can precede terminal command status.
            for frame in self
                .submitted
                .iter()
                .take_while(|frame| frame.sequence <= sequence)
            {
                let status = frame.command.status();
                if status == MTLCommandBufferStatus::Error {
                    check_command_status(&frame.command, status)?;
                }
                if frame.sequence == completed + 1
                    && frame.sequence <= signaled
                    && status == MTLCommandBufferStatus::Completed
                {
                    completed = frame.sequence;
                }
            }
            if completed == sequence {
                return Ok(());
            }
            let elapsed = started.elapsed();
            if elapsed >= PRESENT_WAIT_TIMEOUT {
                return Err(MetalError::new(
                    "presentation wait",
                    format!(
                        "frame {sequence} did not complete within {PRESENT_WAIT_TIMEOUT:?} (waited {elapsed:?})"
                    ),
                ));
            }
            let remaining = PRESENT_WAIT_TIMEOUT.saturating_sub(elapsed);
            // Block on the shared event itself for the remaining budget
            // (the same timed wait `hold_previous_frame_on_cpu` uses)
            // instead of waking every millisecond to re-poll command
            // statuses: the wait returns early the moment the frame
            // signals. Statuses are still re-checked at the top of every
            // iteration, so a terminal `Error` surfaces immediately and
            // completion still requires signaled + `Completed`. Only the
            // signaled-but-not-yet-`Completed` tail keeps the short
            // sleep: the event has already fired there, so a timed wait
            // on it would return instantly and busy-spin. The total
            // budget is unchanged — `elapsed` is measured from entry and
            // expiry returns the same error as before.
            if signaled >= sequence {
                sleep(remaining.min(Duration::from_millis(1)));
            } else {
                let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
                if remaining_ms == 0 {
                    sleep(remaining);
                } else {
                    self.event
                        .waitUntilSignaledValue_timeoutMS(sequence, remaining_ms);
                }
            }
        }
    }

    /// Hold frame `target`'s shared-event signal on the CPU until it is
    /// signaled, in short slices, for at most
    /// [`PREVIOUS_FRAME_HOLD_TIMEOUT`]. No command buffer exists yet when
    /// this runs, so no GPU event wait ages during a long producer
    /// delay, and expiring the budget fails only this (retryable)
    /// acquire — it consumes no sequence number and encodes no event
    /// wait, so a previous frame that legitimately takes longer than
    /// Metal's ~5 s event-wait window no longer fails the next frame's
    /// buffer, it merely defers acquisition to a later retry. The
    /// bound is what keeps a hung producer from freezing the acquiring
    /// thread (window / display-link / submit) forever:
    /// `check_previous_frame_blocker` only fires once a producer has
    /// terminally failed, which a merely hung GPU command never does.
    /// Already-signaled frames return immediately. The previous
    /// frame's command buffer is already committed by
    /// `PresentFrame::finish`, so its GPU progress needs nothing from
    /// this presenter while the caller waits.
    fn hold_previous_frame_on_cpu(&self, target: u64) -> Result<(), MetalError> {
        hold_event_value_on_cpu(
            target,
            PREVIOUS_FRAME_MAX_SLICES,
            || self.event.signaledValue(),
            || {
                self.event
                    .waitUntilSignaledValue_timeoutMS(target, PREVIOUS_FRAME_POLL_MS);
            },
            || self.check_previous_frame_blocker(target),
        )
    }

    /// Fail a CPU-held acquisition whose previous frame can never
    /// signal: a frame up to `target` completed with an error (its
    /// signal is lost with its command buffer), or `target` is neither
    /// retired nor tracked. The signaled value is re-checked first
    /// because the producer may signal between the caller's check and
    /// this one. A still-running frame is not a blocker.
    fn check_previous_frame_blocker(&self, target: u64) -> Result<(), MetalError> {
        if self.event.signaledValue() >= target {
            return Ok(());
        }
        for frame in self
            .submitted
            .iter()
            .take_while(|frame| frame.sequence <= target)
        {
            let status = frame.command.status();
            if status == MTLCommandBufferStatus::Error {
                let error = check_command_status(&frame.command, status)
                    .expect_err("error status must fail the status check");
                return Err(MetalError::new(
                    "presentation previous frame",
                    format!(
                        "frame {} failed before signaling {target}: {}: {}",
                        frame.sequence, error.operation, error.detail
                    ),
                ));
            }
        }
        if self.retired_sequence < target
            && !self.submitted.iter().any(|frame| frame.sequence == target)
        {
            return Err(MetalError::new(
                "presentation previous frame",
                format!(
                    "frame {target} is no longer tracked and its value was never signaled; \
                     the acquisition can never proceed"
                ),
            ));
        }
        Ok(())
    }

    /// Test support: read tightly packed RGBA8 bytes from a completed headless
    /// texture. A resized presenter does not reinterpret older rings.
    ///
    /// # Safety
    /// The caller must ensure that every GPU write to the texture has completed
    /// and that no CPU or GPU access can modify it during the readback. In
    /// particular, a later acquire may reuse a retained ring texture.
    #[doc(hidden)]
    pub unsafe fn read_texture_rgba8(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>, MetalError> {
        validate_present_extent(width, height)?;
        if texture.width() != width
            || texture.height() != height
            || texture.pixelFormat() != PRESENT_PIXEL_FORMAT
            || texture.storageMode() != MTLStorageMode::Shared
            || texture.textureType() != MTLTextureType::Type2D
            || texture.sampleCount() != 1
            || texture.arrayLength() != 1
            || texture.depth() != 1
            || texture.mipmapLevelCount() != 1
            || texture.isFramebufferOnly()
        {
            return Err(MetalError::new(
                "presentation readback",
                "expected a shared, single-sample RGBA8 2D texture of the exact extent",
            ));
        }
        // Read into uninitialized capacity: `getBytes` below writes every
        // byte of the `width*height` region at `bytesPerRow == width*4`,
        // so the buffer never needs the zero-fill `vec![0u8; ..]` would
        // pay for first (8.3 MiB of memset per 1080p readback). The
        // extent is bounded by `validate_present_extent` above
        // (<= 4096 x 4096), so the byte count cannot overflow.
        let byte_len = width * height * 4;
        let mut output = Vec::with_capacity(byte_len);
        let spare = &mut output.spare_capacity_mut()[..byte_len];
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: objc2_metal::MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: Shared-texture GPU writes must already be complete because the
        // frame was retired through the presentation event. The output allocation
        // is exactly width*height*4 bytes and rows are tightly packed, so
        // `getBytes` initializes every byte of the spare capacity.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(spare.as_mut_ptr().cast()).expect("non-null readback buffer"),
                width * 4,
                region,
                0,
            );
        }
        // SAFETY: `getBytes` initialized all byte_len bytes above.
        unsafe { output.set_len(byte_len) };
        Ok(output)
    }
}

impl PresentFrame<'_> {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The render target for inspection. A retained texture may be reused
    /// by later acquisitions; the presenter supplies a validated clear.
    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.texture
    }

    /// Encode a full-frame clear in the frame's command buffer. `color` is
    /// RGBA8 and is converted to normalized floating-point channels.
    pub fn encode_clear(&self, color: [u8; 4]) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: The pass has one color attachment at slot zero.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&self.texture));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = color.map(|component| f64::from(component) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let encoder = self
                .command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "presentation clear encoder creation failed",
                    )
                })?;
            encoder.endEncoding();
            Ok(())
        })
    }

    /// Encode an upload of tightly packed RGBA8 texels into the frame's target
    /// texture over a Metal blit encoder, converting pixel channel order if the
    /// underlying layer drawable uses BGRA8Unorm.
    ///
    /// Headless only: a layer drawable texture is framebuffer-only and
    /// cannot be a blit destination, so layer frames use
    /// [`Self::encode_present_rgba8_scaled`] or [`Self::encode_clear`].
    ///
    /// The texels are copied into one of the presenter's reusable
    /// staging buffers (`StagingBufferRing`, one per frames-in-flight
    /// slot) instead of a fresh `newBufferWithBytes` allocation per
    /// frame; the slot's previous frame is retired before this frame's
    /// sequence was vended, so the GPU is done reading it. Encoding a
    /// second upload into the same frame overwrites the staging buffer
    /// before the command buffer commits, so both encoded blits read
    /// the second upload's bytes — the same final pixels the previous
    /// allocate-per-call behaviour produced for a full-frame upload.
    pub fn encode_upload_rgba8(&self, rgba8: &[u8]) -> Result<(), MetalError> {
        if self.drawable.is_some() {
            return Err(MetalError::new(
                "encode_upload_rgba8",
                "layer drawable textures are framebuffer-only and cannot be \
                 blit destinations; use encode_present_rgba8_scaled or encode_clear",
            ));
        }
        let width = self.texture.width();
        let height = self.texture.height();
        let expected = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| MetalError::new("encode_upload_rgba8", "extent overflow"))?;
        if rgba8.len() != expected || expected == 0 {
            return Err(MetalError::new(
                "encode_upload_rgba8",
                "pixel buffer byte length does not match frame extent",
            ));
        }
        autoreleasepool(|_| {
            // Acquire this sequence's staging slot (allocating only when
            // it is empty or too small). The ring borrow is held across
            // the copy and the blit encode instead of cloning the
            // retained buffer per frame: encoding is a plain ObjC call
            // that never re-enters this presenter, `PresentFrame` holds
            // `&mut MetalPresenter` so no second encode can race the
            // slot, and the slot itself (plus the command buffer's own
            // retention of encoded resources) keeps the buffer alive
            // until the GPU is done reading it. Texels are written
            // straight into the staging buffer (swizzling RGBA->BGRA in
            // place when the target needs it) instead of building a
            // converted `Vec` copy first — one allocation and one
            // full-frame copy fewer per upload on the swizzle path,
            // identical bytes either way.
            let slot = staging_slot_for_sequence(self.sequence);
            let mut ring = self.presenter.staging_buffers.borrow_mut();
            let cached_len = ring.slots[slot].as_ref().map(|buffer| buffer.length());
            // Shrink-on-downscale: a slot retained at 4x the current
            // frame size (after a window/extent reduction) is released
            // and reallocated exact, instead of pinning the peak size
            // for the presenter's lifetime.
            let oversized = cached_len.is_some_and(|len| len > expected.saturating_mul(4));
            if staging_needs_allocation(cached_len, expected) || oversized {
                // Release the undersized buffer before allocating its
                // replacement, so growth never holds both.
                ring.slots[slot] = None;
                let buffer = self
                    .presenter
                    .device
                    .newBufferWithLength_options(expected, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithLength", "staging buffer creation failed")
                    })?;
                ring.allocations = ring.allocations.saturating_add(1);
                ring.slots[slot] = Some(buffer);
            }
            let staging = ring
                .slots
                .get(slot)
                .and_then(Option::as_ref)
                .expect("staging buffer present after allocation check");
            // SAFETY: the buffer's length is at least `expected` (fresh
            // allocations are exact-length; cached buffers passed
            // `staging_needs_allocation` above), it uses shared storage,
            // and `rgba8` holds exactly `expected` initialized bytes.
            // Writes to this slot are GPU-complete by the acquisition
            // retirement rule (see `StagingBufferRing`), and the held
            // `RefMut` keeps any concurrent Rust-side overwrite of the
            // slot from racing this write.
            let staging_bytes = unsafe {
                std::slice::from_raw_parts_mut(staging.contents().cast::<u8>().as_ptr(), expected)
            };
            if self.texture.pixelFormat() == LAYER_PIXEL_FORMAT {
                swizzle_rgba8_to_bgra(rgba8, staging_bytes);
            } else {
                staging_bytes.copy_from_slice(rgba8);
            }
            let blit = self.command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "blitCommandEncoder",
                    "presentation blit encoder creation failed",
                )
            })?;
            let row_bytes = width * 4;
            // SAFETY: Staging buffer is `row_bytes * height` tightly packed bytes matching
            // the target texture's extent and slice 0 level 0. `expected`
            // is exactly `row_bytes * height` (checked above).
            unsafe {
                blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    staging,
                    0,
                    row_bytes,
                    expected,
                    MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                    &self.texture,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            blit.endEncoding();
            Ok(())
        })
    }

    /// Upload an independent guest RGBA8 frame of `src_width x src_height` into
    /// a triple-buffered unified-memory Metal texture and composite/scale it on
    /// the GPU into the presentation target (`BGRA8Unorm` drawable or `RGBA8Unorm`
    /// headless texture), avoiding CPU-side scaling, CPU RGBA->BGRA swizzles,
    /// and per-frame staging buffer allocations.
    pub fn encode_present_rgba8_scaled(
        &mut self,
        rgba8: &[u8],
        src_width: usize,
        src_height: usize,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentationStageDesc, MetalError> {
        let started = Instant::now();
        validate_present_extent(src_width, src_height)?;
        let expected = src_width
            .checked_mul(src_height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| {
                MetalError::new("encode_present_rgba8_scaled", "source extent overflow")
            })?;
        if rgba8.len() != expected {
            return Err(MetalError::new(
                "encode_present_rgba8_scaled",
                "pixel buffer byte length does not match source extent",
            ));
        }
        let dst_width = self.texture.width();
        let dst_height = self.texture.height();
        let viewport_rect = match aspect_fit {
            Some((num, den)) => fit_aspect_rect(dst_width, dst_height, num, den),
            None => (0, 0, dst_width, dst_height),
        };
        let sequence = self.sequence;
        let now = Instant::now();
        let delta_time_ns = self
            .presenter
            .last_frame_instant
            .and_then(|prev| now.checked_duration_since(prev))
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.presenter.last_frame_instant = Some(now);

        let stage = PresentationStageDesc {
            source_extent: (src_width, src_height),
            target_extent: (dst_width, dst_height),
            viewport: viewport_rect,
            filter,
            sequence,
            temporal_jitter: [0.0, 0.0],
            delta_time_ns,
        };
        if let Some(processor) = self.presenter.post_processor.as_mut() {
            processor.prepare(&stage)?;
        }

        // Spatial stage (default OFF): ensure the scaler for this
        // (source, destination-rectangle) configuration before acquiring
        // the source texture, solely so its required colour usage can
        // widen the source allocation. The scaler itself encodes after
        // the upload below. The destination extent is the viewport
        // rectangle the quad draws into (the full target for the 16:9
        // presets), matching the Swift stage's aspect-fitted output.
        let metalfx_prepared = if self.presenter.metalfx_mode == MetalFxMode::Spatial {
            self.spatial_requested = true;
            Some(self.presenter.prepare_metalfx_stage(
                (src_width, src_height),
                (viewport_rect.2, viewport_rect.3),
                PRESENT_PIXEL_FORMAT,
            ))
        } else {
            None
        };
        let required_usage = match &metalfx_prepared {
            Some(PreparedMetalFxStage::Spatial(prepared)) => {
                MTLTextureUsage::ShaderRead | prepared.required_color_usage
            }
            Some(PreparedMetalFxStage::Lanczos(prepared)) => {
                MTLTextureUsage::ShaderRead | prepared.required_usage
            }
            _ => MTLTextureUsage::ShaderRead,
        };
        if let Some(PreparedMetalFxStage::Conventional { lanczos_requested }) = &metalfx_prepared {
            self.lanczos_requested = *lanczos_requested;
        }

        let src_texture = self.presenter.acquire_reusable_source_texture(
            sequence,
            src_width,
            src_height,
            required_usage,
        )?;

        let row_bytes = src_width * 4;
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: src_width,
                height: src_height,
                depth: 1,
            },
        };
        let ptr = NonNull::new(rgba8.as_ptr().cast_mut().cast::<c_void>())
            .ok_or_else(|| MetalError::new("encode_present_rgba8_scaled", "null source slice"))?;
        // SAFETY: `acquire_frame()` retired `sequence - MAX_PRESENT_FRAMES_IN_FLIGHT`,
        // so this ring slot texture is idle on the GPU, and `rgba8` is `row_bytes * src_height`.
        unsafe {
            src_texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, row_bytes);
        }

        // Encode the spatial upscale into this frame's command buffer
        // (no encoder is open yet), then let the quad pass below sample
        // the scaler's private RGBA8 intermediate instead of the source —
        // the layer drawable is BGRA8Unorm, so the scaler cannot write it
        // directly. Any stage failure keeps `sampled_texture` as the
        // source, leaving the conventional path byte-identical. This also
        // covers the headless ring: the quad still writes the ring
        // texture, it just samples the intermediate first.
        let mut sampled_texture = &*src_texture;
        match &metalfx_prepared {
            Some(PreparedMetalFxStage::Spatial(prepared))
                if self
                    .presenter
                    .spatial_stage
                    .encode(&self.command, &src_texture) =>
            {
                self.spatial_encoded = true;
                sampled_texture = &prepared.output_texture;
            }
            Some(PreparedMetalFxStage::Lanczos(prepared)) => {
                self.lanczos_requested = true;
                if self
                    .presenter
                    .lanczos_stage
                    .encode(&self.command, &src_texture)
                {
                    self.lanczos_encoded = true;
                    sampled_texture = &prepared.output_texture;
                }
            }
            _ => {}
        }

        self.encode_present_quad(
            sampled_texture,
            viewport_rect,
            filter,
            stage,
            started,
            (src_width, src_height),
            (dst_width, dst_height),
        )
    }

    /// Encode the full-screen sampling quad shared by the bytes path
    /// ([`Self::encode_present_rgba8_scaled`]) and the texture path
    /// ([`Self::encode_present_texture`]). The fragment stage samples
    /// `sampled_texture` and writes the target format, so channel-order
    /// conversion (RGBA8 source to BGRA8 drawable) happens on the GPU
    /// with no CPU swizzle. Updates encode timing/extent stats.
    fn encode_present_quad(
        &mut self,
        sampled_texture: &ProtocolObject<dyn MTLTexture>,
        viewport_rect: (usize, usize, usize, usize),
        filter: UpscaleFilter,
        stage: PresentationStageDesc,
        started: Instant,
        source_extent: (usize, usize),
        target_extent: (usize, usize),
    ) -> Result<PresentationStageDesc, MetalError> {
        let target_format = self.texture.pixelFormat();
        let encode_srgb = is_srgb_pixel_format(sampled_texture.pixelFormat())
            && !is_srgb_pixel_format(target_format);
        let pipelines = self
            .presenter
            .ensure_present_quad(target_format, filter, encode_srgb)?;
        let pso = pipelines
            .pso(target_format, encode_srgb)
            .expect("ensured above");
        let sampler = pipelines.sampler(filter).expect("ensured above").raw();

        autoreleasepool(|_| {
            // Reuse the cached pass descriptor (store/clear colour
            // configured on first demand in `ensure_present_quad`); per frame the
            // attachment texture and the load action change. A full-target
            // viewport lets the quad overwrite every pixel, so the load
            // action becomes `DontCare` and the clear write is skipped;
            // letterbox/pillarbox bars still need the clear. The texture
            // is cleared again after encoding so the cached descriptor
            // never pins a drawable between frames — the ended
            // encoder/command buffer retains what the GPU still needs.
            let pass = pipelines.quad_render_pass.as_ref().expect("ensured above");
            // SAFETY: slot 0 is the target attachment.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&self.texture));
            attachment.setLoadAction(load_action_for(viewport_rect, target_extent));
            let encoder = match self.command.renderCommandEncoderWithDescriptor(pass) {
                Some(encoder) => encoder,
                None => {
                    attachment.setTexture(None);
                    return Err(MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "presentation scale pass creation failed",
                    ));
                }
            };
            encoder.setRenderPipelineState(pso);
            let (vx, vy, vw, vh) = viewport_rect;
            // A fresh encoder's viewport already covers the full first
            // colour attachment, so the common full-frame case needs no
            // viewport set at all. No scissor rect is set in either
            // case: the scissor previously used here was exactly the
            // viewport rectangle, and rasterization is already clipped
            // to the viewport, so it never changed a single fragment.
            if viewport_rect != (0, 0, target_extent.0, target_extent.1) {
                encoder.setViewport(MTLViewport {
                    originX: vx as f64,
                    originY: vy as f64,
                    width: vw as f64,
                    height: vh as f64,
                    znear: 0.0,
                    zfar: 1.0,
                });
            }
            // SAFETY: fragment texture 0 and sampler 0 match `xenora_present_fragment`.
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(sampled_texture), 0);
                encoder.setFragmentSamplerState_atIndex(Some(sampler), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
            }
            encoder.endEncoding();
            attachment.setTexture(None);
            Ok::<_, MetalError>(())
        })?;

        let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        record_encode_sample(&mut self.presenter.stats, elapsed_ns);
        self.presenter.stats.last_source_extent = source_extent;
        self.presenter.stats.last_target_extent = target_extent;
        Ok(stage)
    }

    /// Encode a present directly from a caller-supplied GPU texture,
    /// with no CPU frame copy at any point: no `getBytes` readback, no
    /// byte-queue/mailbox clone, and no `replaceRegion` upload into a
    /// reusable source texture (the three full-frame CPU copies the
    /// bytes path pays in `encode_present_rgba8_scaled`). The source is
    /// sampled by the same quad the bytes path uses, so format
    /// conversion (e.g. RGBA8 source into the BGRA8 layer drawable),
    /// scaling and letterboxing behave identically; when source and
    /// target formats/extents already match, the viewport is the full
    /// target, and the target is not framebuffer-only (headless ring
    /// only — layer drawables are framebuffer-only and cannot be blit
    /// destinations), a `MTLBlitCommandEncoder::copyFromTexture` blit
    /// replaces the quad.
    ///
    /// The caller retains `source` and must not rewrite it until this
    /// frame's command buffer has completed (the presenter's bounded
    /// frames-in-flight retirement, `flush`, or `finish_and_wait` on
    /// the returned [`PresentedFrame`] establishes that), and must
    /// have ensured the GPU work producing `source` is ordered before
    /// this command buffer — same command queue, or an event/fence
    /// the caller waits on. This method cannot wait on a producer it
    /// does not own.
    pub fn encode_present_texture(
        &mut self,
        source: &ProtocolObject<dyn MTLTexture>,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentationStageDesc, MetalError> {
        self.encode_present_texture_with_temporal(source, filter, aspect_fit, None)
    }

    /// Encode one intermediate frame between two real, ordered color
    /// textures. Submit this frame before presenting the current real frame.
    /// The caller must keep inputs alive through completion, supply matching
    /// camera and motion data, and reset history after any discontinuity
    /// (`TemporalFrameInputs::reset`).
    ///
    /// This is the explicit opt-in for frame interpolation: the automatic
    /// present path never generates frames, and the display-link switch is
    /// independent of it. For the first
    /// [`crate::temporal::WARMUP_SUBMISSIONS`] submissions after creation or
    /// a reset, MetalFX has too little history and the encoded texture
    /// repeats the current frame; [`Self::intermediate_is_warmup`] reports
    /// that window so a caller can skip presenting the duplicate. Those
    /// warm-up submissions still have to run to build history.
    ///
    /// This method encodes only. It does not schedule an additional drawable.
    pub fn encode_intermediate_frame(
        &mut self,
        previous: &ProtocolObject<dyn MTLTexture>,
        current: &ProtocolObject<dyn MTLTexture>,
        inputs: &TemporalFrameInputs,
        camera: crate::temporal::Camera,
    ) -> Result<PresentationStageDesc, MetalError> {
        if self.presenter.live_resize {
            return Err(MetalError::new("MetalFX interpolation", "live resize"));
        }
        let intermediate = crate::temporal::Interpolator::encode(
            &mut self.presenter.interpolator,
            &self.command,
            previous,
            current,
            inputs,
            camera,
        )
        .map_err(|reason| MetalError::new("MetalFX interpolation", reason))?;
        self.intermediate_warmup = self
            .presenter
            .interpolator
            .as_ref()
            .is_some_and(|interpolator| interpolator.is_warming_up());
        let stage = self.encode_present_texture(&intermediate, UpscaleFilter::Bilinear, None)?;
        self.intermediate_encoded = true;
        Ok(stage)
    }

    /// Forward the producer's complete submission through the usual route gates.
    pub fn encode_texture_frame(
        &mut self,
        frame: &TextureFrame,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
    ) -> Result<PresentationStageDesc, MetalError> {
        self.encode_present_texture_with_temporal(
            &frame.color.0,
            filter,
            aspect_fit,
            frame.temporal.as_ref(),
        )
    }

    /// Whether the intermediate frame just encoded is warm-up output that
    /// repeats the current frame instead of an in-between. It was still
    /// submitted to build MetalFX history; a caller may skip presenting it.
    #[must_use]
    pub const fn intermediate_is_warmup(&self) -> bool {
        self.intermediate_warmup
    }

    /// [`Self::encode_present_texture`] with optional temporal inputs:
    /// when `temporal` carries complete depth+motion inputs, the
    /// presenter is in `MetalFxMode::Temporal`, a
    /// [`TemporalScalerStage`] is installed, and the geometry is a
    /// strict upscale (all decided by [`temporal_route`]), the frame
    /// encodes through that stage and the quad samples its output.
    /// Every other case — including `temporal: None`, incomplete
    /// inputs, no installed stage, live
    /// resize, or a stage refusal — presents exactly as
    /// `encode_present_texture` does. The stage descriptor's
    /// `temporal_jitter` carries the packet jitter verbatim when
    /// inputs are present.
    pub fn encode_present_texture_with_temporal(
        &mut self,
        source: &ProtocolObject<dyn MTLTexture>,
        filter: UpscaleFilter,
        aspect_fit: Option<(usize, usize)>,
        temporal: Option<&TemporalFrameInputs>,
    ) -> Result<PresentationStageDesc, MetalError> {
        let started = Instant::now();
        let facts = TextureSourceFacts {
            same_device: std::ptr::eq(Retained::as_ptr(&source.device()), &*self.presenter.device),
            is_target_itself: std::ptr::eq(source, &*self.texture),
            is_framebuffer_only: source.isFramebufferOnly(),
            is_memoryless: source.storageMode() == MTLStorageMode::Memoryless,
            has_shader_read: source.usage().contains(MTLTextureUsage::ShaderRead),
            is_2d: source.textureType() == MTLTextureType::Type2D,
            sample_count: source.sampleCount(),
            array_length: source.arrayLength(),
            depth: source.depth(),
            mip_levels: source.mipmapLevelCount(),
            width: source.width(),
            height: source.height(),
            format: source.pixelFormat(),
        };
        validate_texture_source(&facts)?;
        let (src_width, src_height) = (facts.width, facts.height);
        let dst_width = self.texture.width();
        let dst_height = self.texture.height();
        let viewport_rect = match aspect_fit {
            Some((num, den)) => fit_aspect_rect(dst_width, dst_height, num, den),
            None => (0, 0, dst_width, dst_height),
        };
        let sequence = self.sequence;
        let now = Instant::now();
        let delta_time_ns = self
            .presenter
            .last_frame_instant
            .and_then(|prev| now.checked_duration_since(prev))
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.presenter.last_frame_instant = Some(now);
        let stage = PresentationStageDesc {
            source_extent: (src_width, src_height),
            target_extent: (dst_width, dst_height),
            viewport: viewport_rect,
            filter,
            sequence,
            temporal_jitter: temporal.map_or([0.0, 0.0], |inputs| inputs.jitter),
            delta_time_ns,
        };
        if let Some(processor) = self.presenter.post_processor.as_mut() {
            processor.prepare(&stage)?;
        }

        // Optional MetalFX spatial stage, mirroring the bytes path: the
        // scaler samples the caller's texture directly (no upload into
        // a reusable source first). Its `colorTextureUsage` must already
        // be in the source usage; otherwise the conventional quad
        // samples the source, exactly like a spatial encode failure in
        // the bytes path.
        let mut scaled_texture = None;
        if self.presenter.metalfx_mode == MetalFxMode::Spatial {
            self.spatial_requested = true;
            match self.presenter.prepare_metalfx_stage(
                (src_width, src_height),
                (viewport_rect.2, viewport_rect.3),
                source.pixelFormat(),
            ) {
                PreparedMetalFxStage::Spatial(prepared)
                    if source.usage().contains(prepared.required_color_usage)
                        && self.presenter.spatial_stage.encode(&self.command, source) =>
                {
                    self.spatial_encoded = true;
                    scaled_texture = Some(prepared.output_texture);
                }
                PreparedMetalFxStage::Lanczos(prepared) => {
                    self.lanczos_requested = true;
                    if self.presenter.lanczos_stage.encode(&self.command, source) {
                        self.lanczos_encoded = true;
                        scaled_texture = Some(prepared.output_texture);
                    }
                }
                PreparedMetalFxStage::Conventional { lanczos_requested } => {
                    self.lanczos_requested = lanczos_requested;
                }
                // Spatial prepared but the usage guard or the encode
                // refused: the source texture is sampled directly.
                PreparedMetalFxStage::Spatial(_) => {}
            }
        }

        // Do not reconstruct a frame from colour alone.
        if self.presenter.metalfx_mode == MetalFxMode::Temporal && temporal.is_none() {
            log_temporal_fallback_once(
                &mut self.presenter.temporal_fallback_logged,
                "colour-only texture",
            );
        }
        if self.presenter.metalfx_mode == MetalFxMode::Temporal && temporal.is_some() {
            self.temporal_requested = true;
        }
        if temporal_route(
            self.presenter.metalfx_mode,
            (src_width, src_height),
            (viewport_rect.2, viewport_rect.3),
            temporal
                .filter(|_| self.presenter.metalfx_mode == MetalFxMode::Temporal)
                .map(TemporalInputFacts::from_inputs),
            self.presenter.temporal_stage.is_some(),
            self.presenter.live_resize,
        ) == TemporalRoute::Temporal
            && let Some(inputs) = temporal
            && let Some(output_texture) = self.presenter.encode_temporal_stage(
                &self.command,
                source,
                inputs,
                (viewport_rect.2, viewport_rect.3),
            )
        {
            self.temporal_encoded = true;
            scaled_texture = Some(output_texture);
        } else if self.temporal_requested {
            log_temporal_fallback_once(
                &mut self.presenter.temporal_fallback_logged,
                "temporal stage unavailable, live resize or incompatible frame inputs",
            );
        }

        let sampled_texture = scaled_texture.as_deref().unwrap_or(source);
        let route = present_texture_route(
            facts.format,
            self.texture.pixelFormat(),
            (src_width, src_height),
            (dst_width, dst_height),
            viewport_rect == (0, 0, dst_width, dst_height),
            self.texture.isFramebufferOnly(),
            std::ptr::eq(sampled_texture, source),
        );
        if route == PresentTextureRoute::Blit {
            self.encode_present_blit(source)?;
            self.presenter.stats.texture_frames_presented = self
                .presenter
                .stats
                .texture_frames_presented
                .saturating_add(1);
            self.presenter.stats.texture_blit_frames_presented = self
                .presenter
                .stats
                .texture_blit_frames_presented
                .saturating_add(1);
            let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            record_encode_sample(&mut self.presenter.stats, elapsed_ns);
            self.presenter.stats.last_source_extent = (src_width, src_height);
            self.presenter.stats.last_target_extent = (dst_width, dst_height);
            return Ok(stage);
        }

        let stage = self.encode_present_quad(
            sampled_texture,
            viewport_rect,
            filter,
            stage,
            started,
            (src_width, src_height),
            (dst_width, dst_height),
        )?;
        self.presenter.stats.texture_frames_presented = self
            .presenter
            .stats
            .texture_frames_presented
            .saturating_add(1);
        Ok(stage)
    }

    /// Encode a whole-surface GPU blit from `source` into this frame's
    /// target. Only called when [`present_texture_route`] proved the
    /// formats and extents identical and the target is not
    /// framebuffer-only, which are exactly the documented
    /// prerequisites for `copyFromTexture` (identical pixel format and
    /// sample count; a framebuffer-only destination may only be a
    /// render attachment, never a blit destination).
    fn encode_present_blit(
        &self,
        source: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<(), MetalError> {
        autoreleasepool(|_| {
            let blit = self.command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "blitCommandEncoder",
                    "presentation texture blit encoder creation failed",
                )
            })?;
            let size = MTLSize {
                width: source.width(),
                height: source.height(),
                depth: 1,
            };
            // SAFETY: `encode_present_texture` validated same device,
            // 2D/single-sample/single-slice level 0, identical format
            // and extent, non-framebuffer-only source and target, and
            // the caller retains `source` until completion. The command
            // buffer additionally retains both textures until it
            // finishes executing the blit.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    source,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    size,
                    &self.texture,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            blit.endEncoding();
            Ok(())
        })
    }

    /// Finish the frame, present it when layer-backed, signal the frame
    /// sequence and commit the command buffer. This method does not wait for
    /// GPU completion; the next acquire enforces the three-frame bound.
    pub fn finish(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(false)
    }

    /// Finish the frame and wait for its GPU completion, surfacing Metal
    /// command errors before exact readback.
    pub fn finish_and_wait(self) -> Result<PresentedFrame, MetalError> {
        self.finish_inner(true)
    }

    fn finish_inner(self, wait: bool) -> Result<PresentedFrame, MetalError> {
        autoreleasepool(|_| {
            if let Some(drawable) = &self.drawable {
                // Record the on-glass `presentedTime` for this drawable
                // (the handler fires asynchronously on Metal's queue and
                // folds into `PresentationStats` via `PresentedTiming`).
                register_presented_handler(drawable.as_ref(), &self.presenter.presented_handler);
                // CAMetalDrawable implements MTLDrawable. Presenting through the
                // command buffer orders presentation after the encoded render pass
                // on Metal's submission timeline.
                // Timed pacing is mutually exclusive with a CAMetalDisplayLink
                // path: `presentDrawable:afterMinimumDuration:` (like
                // `presentDrawable:atTime:`) asserts while a display link is
                // active, so under an active link it is refused — logged once
                // per activation — and the plain present is taken instead of
                // ever reaching the timed selector. With no link active the
                // construction-time `XENORA_PRESENT_30HZ_PACING` setting
                // applies unchanged; `afterMinimumDuration:` needs
                // macOS 10.15.4+, below Xenora's deployment target.
                if self.presenter.present_30hz_pacing && self.presenter.display_link_active {
                    if !self.presenter.display_link_timed_pacing_refused {
                        self.presenter.display_link_timed_pacing_refused = true;
                        eprintln!(
                            "[presentation] refusing XENORA_PRESENT_30HZ_PACING timed \
                             present while a CAMetalDisplayLink is active (timed \
                             presents assert under a display link); falling back to \
                             plain presentDrawable:"
                        );
                    }
                }
                if timed_pacing_allowed(
                    self.presenter.present_30hz_pacing,
                    self.presenter.display_link_active,
                ) {
                    self.command.presentDrawable_afterMinimumDuration(
                        drawable.as_ref(),
                        TIMED_PACING_30HZ_MIN_PRESENT_DURATION_SECS,
                    );
                } else {
                    self.command.presentDrawable(drawable.as_ref());
                }
            }
            self.command
                .encodeSignalEvent_value((*self.presenter.event).as_ref(), self.sequence);
            let next_sequence =
                self.presenter.next_sequence.checked_add(1).ok_or_else(|| {
                    MetalError::new("presentation sequence", "sequence overflowed")
                })?;
            debug_assert!(self.presenter.submitted.len() < self.presenter.flight_limit);
            self.presenter.submitted.push_back(SubmittedFrame {
                sequence: self.sequence,
                command: self.command.clone(),
            });
            // Detached-residency keepalive, before commit so the
            // executing commands see a renewed lease: heap-arena sets
            // (`resources.rs`, used per command buffer and never
            // queue-attached) lapse after ~2 s without refresh and
            // later reads can silently drop. The sweep is gated to
            // one caller per 250 ms (an atomic claim check, no
            // allocation, on every other present) and shares its
            // per-arena timestamps with the use-site refreshes, so
            // they coalesce. The layer-managed queue set gets the
            // same cadence check here: an idempotent re-request, no
            // contents touched. No timer thread: the next present
            // after any stall renews every lease before its commit.
            refresh_detached_residency_keepalive();
            // Lazy clock and request: with no adopted set the helper
            // returns before either runs, so a headless present pays
            // neither a clock read nor an enum re-match per frame.
            refresh_queue_residency_keepalive(
                self.presenter.queue_residency_set.is_active(),
                &mut self.presenter.queue_residency_last_refresh,
                Instant::now,
                || self.presenter.queue_residency_set.request_residency(),
            );
            self.command.commit();
            if self.intermediate_encoded {
                if let Some(effect) = &mut self.presenter.interpolator {
                    effect.submitted();
                }
            }
            self.presenter.next_sequence = next_sequence;
            self.presenter.stats.frames_submitted += 1;
            if self.spatial_encoded {
                self.presenter.stats.spatial_encoded_frames += 1;
            } else if self.spatial_requested {
                self.presenter.stats.spatial_bypassed_frames += 1;
            }
            if self.lanczos_encoded {
                self.presenter.stats.lanczos_encoded_frames += 1;
            } else if self.lanczos_requested {
                self.presenter.stats.lanczos_bypassed_frames += 1;
            }
            if let Some(stage) = &mut self.presenter.temporal_stage {
                if self.temporal_encoded {
                    stage.submitted();
                } else {
                    stage.reset_history();
                }
            }
            if self.temporal_encoded {
                self.presenter.stats.temporal_encoded_frames += 1;
            } else if self.temporal_requested {
                self.presenter.stats.temporal_bypassed_frames += 1;
            }
            if wait {
                self.presenter.retire_through(self.sequence)?;
            }
            Ok(PresentedFrame {
                sequence: self.sequence,
                texture: self.texture.clone(),
            })
        })
    }
}

/// Hold one shared-event value on the CPU until it is signaled, for at
/// most `max_slices` wait slices. Each round checks the blocker for the
/// still-unsatisfied value, then waits one slice on the event (which
/// returns early when it signals). A producer that can never signal
/// fails via `check_blocker`; a producer that merely has not signaled
/// within the slice budget fails with a `presentation previous frame`
/// timeout instead of holding the acquiring thread without bound —
/// callers retry the acquire, which is safe precisely because this
/// hold runs before any command buffer or GPU event wait exists.
/// Already-signaled values return without waiting, even with a zero
/// budget.
fn hold_event_value_on_cpu<F, W, B>(
    wait_value: u64,
    max_slices: u64,
    signaled_of: F,
    wait_slice: W,
    check_blocker: B,
) -> Result<(), MetalError>
where
    F: Fn() -> u64,
    W: Fn(),
    B: Fn() -> Result<(), MetalError>,
{
    let mut slices_taken: u64 = 0;
    while signaled_of() < wait_value {
        if slices_taken >= max_slices {
            return Err(MetalError::new(
                "presentation previous frame",
                format!(
                    "frame {wait_value} did not signal within the previous-frame \
                     hold budget ({max_slices} slices); acquisition did not \
                     consume a sequence number and may be retried"
                ),
            ));
        }
        check_blocker()?;
        wait_slice();
        slices_taken = slices_taken.saturating_add(1);
    }
    Ok(())
}

/// Highest sequence a non-blocking retirement may pop, given the sequence
/// the flight limit requires retired and the presenter's contiguous
/// completed sequence. Capped at both: never past `required` (that would
/// retire more than the caller asked for) and never past `completed`
/// (that would pop an in-flight frame whose ring/staging slot the GPU may
/// still be reading). Pure so the display-link acquire's no-wait boundary
/// is testable without a GPU.
fn nonblocking_retire_target(required: u64, completed: u64) -> u64 {
    required.min(completed)
}

/// Whether the timed (`presentDrawable:afterMinimumDuration:`) present path
/// may be used for a frame: only when construction-time 30 Hz pacing was
/// requested *and* no `CAMetalDisplayLink` is active, because timed presents
/// assert under an active display link. Pure so the guard's truth table is
/// testable without a GPU.
fn timed_pacing_allowed(present_30hz_pacing: bool, display_link_active: bool) -> bool {
    present_30hz_pacing && !display_link_active
}

/// Whether an acquire must hold the previous frame's shared-event
/// signal on the CPU before encoding this frame's GPU event wait.
/// Required on the `nextDrawable` path (`acquire_frame`), whose caller
/// thread may block and retry; refused on the caller-supplied-drawable
/// (display-link) path, where blocking the link callback behind the
/// previous frame's GPU completion collapses the frames-in-flight
/// pipeline to depth 1 and overruns the tick's target presentation
/// time. There the encoded event wait orders the frames and only a
/// terminal previous-frame failure is checked on the CPU. Pure so the
/// pacing decision is testable without a GPU.
fn previous_frame_cpu_hold_required(supplied_drawable: bool) -> bool {
    !supplied_drawable
}

/// Encode budget for one `CAMetalDisplayLink` tick, in seconds:
/// `target_timestamp - now`, clamped at zero, where both timestamps are
/// on the `CACurrentMediaTime` timebase (`CAMetalDisplayLinkUpdate::
/// targetTimestamp` is the display-refresh time the tick targets, and
/// `now` is `CACurrentMediaTime()` sampled in the callback). A
/// non-positive result means the tick is already at/past its target;
/// callers typically count that as a missed budget and still present
/// (a plain `presentDrawable:` lands on a later refresh rather than
/// asserting or dropping the frame).
pub fn display_link_encode_budget_seconds(target_timestamp: f64, now: f64) -> f64 {
    (target_timestamp - now).max(0.0)
}

/// Primitive facts about a candidate texture source, gathered from the
/// live `MTLTexture` by `PresentFrame::encode_present_texture` and
/// judged by [`validate_texture_source`]. Splitting collection from
/// judgement keeps every refusal testable without a GPU.
struct TextureSourceFacts {
    same_device: bool,
    is_target_itself: bool,
    is_framebuffer_only: bool,
    is_memoryless: bool,
    has_shader_read: bool,
    is_2d: bool,
    sample_count: usize,
    array_length: usize,
    depth: usize,
    mip_levels: usize,
    width: usize,
    height: usize,
    format: MTLPixelFormat,
}

/// Refuse a texture source the present quad/blit cannot legally sample.
/// Rules mirror the documented `MTLTexture` contracts: textures from a
/// `CAMetalLayer` drawable may be framebuffer-only, and such a texture
/// "can only be used with a MTLAttachmentDescriptor, and cannot be used
/// as a texture argument for MTLRenderCommandEncoder,
/// MTLBlitCommandEncoder, or MTLComputeCommandEncoder" (MTLTexture.h);
/// memoryless textures have no backing storage and blits against them
/// are disallowed (MTLResource.h); sampling requires the
/// `MTLTextureUsageShaderRead` usage bit (MTLTexture.h). Depth/stencil
/// formats are refused because the present fragment declares
/// `texture2d<float>`, which cannot sample them; the extent rule is the
/// same bounded contract as the bytes path.
fn validate_texture_source(facts: &TextureSourceFacts) -> Result<(), MetalError> {
    let refusal = |detail: &str| {
        MetalError::new(
            "encode_present_texture",
            format!("texture source refused: {detail}"),
        )
    };
    if !facts.same_device {
        return Err(refusal("source device is not the presenter device"));
    }
    if facts.is_target_itself {
        return Err(refusal("source is this frame's own render target"));
    }
    if facts.is_framebuffer_only {
        return Err(refusal(
            "source is framebuffer-only (layer drawable textures cannot be sampled or blitted)",
        ));
    }
    if facts.is_memoryless {
        return Err(refusal(
            "source uses memoryless storage (no backing, blits disallowed)",
        ));
    }
    if !facts.has_shader_read {
        return Err(refusal(
            "source usage lacks MTLTextureUsageShaderRead (the present quad samples it)",
        ));
    }
    if !facts.is_2d
        || facts.sample_count != 1
        || facts.array_length != 1
        || facts.depth != 1
        || facts.mip_levels == 0
    {
        return Err(refusal(
            "source must be a single-sample, single-slice 2D texture with a level 0",
        ));
    }
    if matches!(
        facts.format,
        MTLPixelFormat::Depth32Float
            | MTLPixelFormat::Depth32Float_Stencil8
            | MTLPixelFormat::Depth24Unorm_Stencil8
            | MTLPixelFormat::X32_Stencil8
    ) {
        return Err(refusal(
            "source pixel format is depth/stencil; the present quad samples texture2d<float>",
        ));
    }
    validate_present_extent(facts.width, facts.height)
        .map_err(|_| refusal("source extent is outside the bounded presentation contract"))
}

/// How a validated texture source reaches the target: a GPU blit when
/// the documented whole-surface prerequisites hold, otherwise the
/// sampling quad (which also performs format conversion).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentTextureRoute {
    Blit,
    Quad,
}

/// Pure route decision for [`PresentFrame::encode_present_texture`]:
/// blit only on identical format and extent, a full-target viewport
/// (no letterbox/crop), a non-framebuffer-only target (layer drawables
/// are framebuffer-only render attachments, never blit destinations),
/// and when the sampled texture is still the caller's source (not a
/// MetalFX spatial intermediate, which the quad must sample instead).
fn present_texture_route(
    source_format: MTLPixelFormat,
    target_format: MTLPixelFormat,
    source_extent: (usize, usize),
    target_extent: (usize, usize),
    viewport_is_full_target: bool,
    target_is_framebuffer_only: bool,
    sampled_is_source: bool,
) -> PresentTextureRoute {
    if source_format == target_format
        && source_extent == target_extent
        && viewport_is_full_target
        && !target_is_framebuffer_only
        && sampled_is_source
    {
        PresentTextureRoute::Blit
    } else {
        PresentTextureRoute::Quad
    }
}

/// Pure load-action choice for the presentation quad pass. When the
/// viewport covers the whole target the quad overwrites every pixel, so
/// the previous contents are dead and `DontCare` avoids a full-target
/// clear write. Letterbox/pillarbox bars (or any smaller viewport) are
/// not covered by the quad and must still be cleared to the configured
/// colour.
///
/// Apple documents the semantics of the actions on
/// <https://developer.apple.com/documentation/metal/mtlloadaction>:
/// `Clear` discards the existing contents and fills the attachment with
/// the clear colour, while `DontCare` leaves the contents undefined and
/// lets the implementation skip the load (and, for a render target that
/// is fully overwritten, the fill).
fn load_action_for(
    viewport: (usize, usize, usize, usize),
    target: (usize, usize),
) -> MTLLoadAction {
    if viewport == (0, 0, target.0, target.1) {
        MTLLoadAction::DontCare
    } else {
        MTLLoadAction::Clear
    }
}

/// Frames-in-flight limit from `XENORA_PRESENT_FRAMES_IN_FLIGHT`:
/// unset defaults to [`DEFAULT_PRESENT_FLIGHT_LIMIT`] (2); an explicit
/// `"2"` or `"3"` is honored; anything else is an error. The drawable
/// pool is unaffected and always holds
/// [`MAX_PRESENT_FRAMES_IN_FLIGHT`] (3) drawables. Pure (the env read
/// stays at the single call site) so the default and the accepted set
/// are testable without mutating process env.
fn parse_flight_limit_env(value: Option<std::ffi::OsString>) -> Result<usize, MetalError> {
    match value {
        None => Ok(DEFAULT_PRESENT_FLIGHT_LIMIT),
        Some(value) if value == "2" => Ok(2),
        Some(value) if value == "3" => Ok(3),
        Some(_) => Err(MetalError::new(
            "XENORA_PRESENT_FRAMES_IN_FLIGHT",
            "expected 2 or 3",
        )),
    }
}

/// Presenter MetalFX mode from `XENORA_METALFX`, read once at construction
/// (mirroring `XENORA_PRESENT_30HZ_PACING`). Unset/empty means `Off`; an
/// invalid value logs once here and means `Off` (the CLI rejects it at
/// argument parsing before a presenter exists).
fn metalfx_mode_from_env() -> MetalFxMode {
    match MetalFxMode::from_env() {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("[metalfx] ignoring invalid $XENORA_METALFX value: {error}");
            MetalFxMode::Off
        }
    }
}

fn validate_present_extent(width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(false, width, height)
}

fn validate_resize_extent(headless: bool, width: usize, height: usize) -> Result<(), MetalError> {
    validate_extent(!headless, width, height)
}

fn validate_extent(allow_zero: bool, width: usize, height: usize) -> Result<(), MetalError> {
    let zero_invalid = !allow_zero && (width == 0 || height == 0);
    if !zero_invalid && width <= MAX_PRESENT_DIMENSION && height <= MAX_PRESENT_DIMENSION {
        return Ok(());
    }
    Err(MetalError::new(
        "presentation bounds",
        format!(
            "expected dimensions in {}..={MAX_PRESENT_DIMENSION}, got {width}x{height}",
            if allow_zero { "0" } else { "1" }
        ),
    ))
}

// The typed `CAMetalLayer::setColorspace:` binding is gated behind
// objc2-quartz-core's `objc2-core-graphics` feature, which this crate
// does not enable. Declare the two CoreGraphics/CoreFoundation entry
// points directly (same pattern as the `msg_send!` use in `uma.rs`)
// and guard the selector at runtime; failure is an error, never a
// silent nil-colorspace fallback. The opaque type below mirrors the
// generated CoreGraphics binding so `msg_send!` sees the correct
// `^{CGColorSpace=}` argument encoding instead of `^v`; it is only
// ever handled through pointers produced by the functions below.
#[allow(dead_code)]
#[repr(C)]
struct CGColorSpace {
    _inner: [u8; 0],
}

objc2_core_foundation::cf_type!(unsafe impl CGColorSpace {});
objc2::cf_objc2_type!(
    unsafe impl RefEncode<"CGColorSpace"> for CGColorSpace {}
);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateWithName(name: *const c_void) -> *mut CGColorSpace;
    static kCGColorSpaceSRGB: *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(colorspace: *const CGColorSpace);
}

/// Create the sRGB `CGColorSpace`, install it as `layer`'s colorspace,
/// and verify by reading it back. The layer retains the colorspace, so
/// the creation reference is released after the set.
fn layer_colorspace_matches(installed: Option<usize>, current: usize) -> bool {
    installed == Some(current)
}

fn set_layer_colorspace_srgb(layer: &CAMetalLayer) -> Result<Retained<CGColorSpace>, MetalError> {
    if !layer.respondsToSelector(sel!(setColorspace:)) {
        return Err(MetalError::new(
            "setColorspace",
            "CAMetalLayer does not respond to setColorspace:",
        ));
    }
    // SAFETY: `kCGColorSpaceSRGB` is the CoreGraphics sRGB name constant;
    // `CGColorSpaceCreateWithName` returns a +1 retained colorspace or null.
    let colorspace = unsafe { CGColorSpaceCreateWithName(kCGColorSpaceSRGB) };
    if colorspace.is_null() {
        return Err(MetalError::new(
            "CGColorSpaceCreateWithName",
            "failed to create the sRGB color space",
        ));
    }
    // SAFETY: `colorspace` is a valid retained CGColorSpace and the
    // selector was verified above. The layer retains it on set; our
    // +1 creation reference transfers to the returned Retained.
    let _: () = unsafe { msg_send![layer, setColorspace: colorspace] };
    if layer_colorspace(layer).is_null() {
        // SAFETY: balanced with the +1 creation reference above.
        unsafe { CFRelease(colorspace.cast_const()) };
        return Err(MetalError::new(
            "colorspace",
            "CAMetalLayer did not retain the sRGB color space",
        ));
    }
    // SAFETY: non-null checked above; +1 creation reference transfers.
    Ok(unsafe { Retained::from_raw(colorspace) }.expect("non-null colorspace checked above"))
}

/// The layer's installed `CGColorSpace` as a borrowed pointer (null when
/// unset). Borrowed: the layer owns the reference, callers must not
/// release it.
fn layer_colorspace(layer: &CAMetalLayer) -> *const CGColorSpace {
    if !layer.respondsToSelector(sel!(colorspace)) {
        return std::ptr::null();
    }
    // SAFETY: `colorspace` is the CAMetalLayer getter returning the
    // installed CGColorSpace (borrowed, +0) or null.
    unsafe { msg_send![layer, colorspace] }
}

fn new_present_textures(
    device: &ProtocolObject<dyn MTLDevice>,
    width: usize,
    height: usize,
) -> Result<Vec<Retained<ProtocolObject<dyn MTLTexture>>>, MetalError> {
    // SAFETY: Dimensions are validated and RGBA8Unorm is renderable on Apple
    // family devices. The descriptor is temporary and fully initialized.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            PRESENT_PIXEL_FORMAT,
            width,
            height,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    (0..MAX_PRESENT_FRAMES_IN_FLIGHT)
        .map(|_| {
            device.newTextureWithDescriptor(&descriptor).ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "presentation texture allocation failed",
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_presets_maintain_16_by_9_and_default_to_720p() {
        assert_eq!(PresentationResolution::default().extent(), (1280, 720));
        assert_eq!(
            PresentationPreset::parse("720p"),
            Some(PresentationPreset::P720)
        );
        assert_eq!(PresentationPreset::P720.name(), "720p");
        assert!(is_16_by_9(1280, 720));
        assert_eq!(PresentationPreset::P1080.extent(), (1920, 1080));
        assert_eq!(PresentationPreset::P1440.extent(), (2560, 1440));
        assert!(is_16_by_9(1920, 1080));
        assert!(is_16_by_9(2560, 1440));
        assert!(!is_16_by_9(64, 64));
        assert_eq!(fit_aspect_rect(1920, 1080, 16, 9), (0, 0, 1920, 1080));
        assert_eq!(fit_aspect_rect(2560, 1440, 16, 9), (0, 0, 2560, 1440));
        // 16:10 display (2560x1600) letterboxes cleanly to 2560x1440 centered at y=80.
        assert_eq!(fit_aspect_rect(2560, 1600, 16, 9), (0, 80, 2560, 1440));
        // Ultrawide display (3440x1440) pillarboxes cleanly to 2560x1440 centered at x=440.
        assert_eq!(fit_aspect_rect(3440, 1440, 16, 9), (440, 0, 2560, 1440));
        assert_eq!(retina_drawable_extent(960.0, 540.0, 2.0), (1920, 1080));
        assert_eq!(retina_drawable_extent(1280.0, 720.0, 2.0), (2560, 1440));
        assert_eq!(retina_drawable_extent(2560.0, 1440.0, 2.0), (4096, 2304));
    }

    #[test]
    fn sixteen_by_nine_test_agrees_with_the_ratio_and_never_overflows() {
        // Independent oracle over small extents: the exact rational test,
        // computed in u128 so the oracle itself cannot overflow.
        for width in 0usize..=512 {
            for height in 0usize..=512 {
                let expected =
                    width > 0 && height > 0 && (width as u128) * 9 == (height as u128) * 16;
                assert_eq!(
                    is_16_by_9(width, height),
                    expected,
                    "is_16_by_9({width}, {height})"
                );
            }
        }
        // Values whose product overflows usize: the old form panicked in a
        // debug build (and could wrap into a false positive in release).
        assert!(!is_16_by_9(usize::MAX, 1));
        assert!(!is_16_by_9(usize::MAX, usize::MAX));
        assert!(!is_16_by_9(usize::MAX / 16, 1));
    }

    #[test]
    fn recent_present_percentiles_expire_old_intervals() {
        let timing = PresentedTiming::new();
        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.recent_present_percentiles_ns, [0; 3]);
        let mut time = 1.0;
        timing.record(time);
        for i in 1..=100 {
            time += f64::from(i) / 1000.0;
            timing.record(time);
        }
        timing.record(0.0);
        timing.snapshot_into(&mut stats);
        assert_eq!(
            stats.recent_present_percentiles_ns,
            [50_000_000, 95_000_000, 99_000_000]
        );
        for _ in 0..512 {
            time += 1.0 / 120.0;
            timing.record(time);
        }
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.recent_present_percentiles_ns, [8_333_333; 3]);
    }

    #[test]
    fn presented_history_snapshot_reads_only_recorded_intervals() {
        // The live history length is the recorded count capped at the ring
        // size, so the empty and short histories take a short path instead
        // of copying and sorting the whole 512-entry ring.
        assert_eq!(presented_history_sample_count(0), 0);
        assert_eq!(presented_history_sample_count(1), 1);
        assert_eq!(
            presented_history_sample_count(RECENT_PRESENT_DELTAS as u64 - 1),
            RECENT_PRESENT_DELTAS - 1
        );
        assert_eq!(
            presented_history_sample_count(RECENT_PRESENT_DELTAS as u64),
            RECENT_PRESENT_DELTAS
        );
        assert_eq!(
            presented_history_sample_count(RECENT_PRESENT_DELTAS as u64 + 1),
            RECENT_PRESENT_DELTAS
        );
        assert_eq!(
            presented_history_sample_count(u64::MAX),
            RECENT_PRESENT_DELTAS
        );

        // The early return performs no history read at all: the load
        // counter stays at zero and nothing is stored. A recorded history
        // loads exactly its live entries, in ring order.
        let loads = std::cell::Cell::new(0usize);
        let mut copied = Vec::new();
        let count = copy_present_history(
            0,
            |_| {
                loads.set(loads.get() + 1);
                0
            },
            |index, value| copied.push((index, value)),
        );
        assert_eq!(count, 0);
        assert_eq!(loads.get(), 0, "empty history must not be read");
        assert!(copied.is_empty());
        let count = copy_present_history(
            3,
            |index| {
                loads.set(loads.get() + 1);
                index as u64 * 10
            },
            |index, value| copied.push((index, value)),
        );
        assert_eq!(count, 3);
        assert_eq!(loads.get(), 3);
        assert_eq!(copied, [(0, 0), (1, 10), (2, 20)]);

        // No interval recorded yet: the snapshot returns with zero
        // percentiles without reading any history entry.
        let timing = PresentedTiming::new();
        let mut stats = PresentationStats::default();
        assert_eq!(
            presented_history_sample_count(timing.delta_count.load(Ordering::Relaxed)),
            0
        );
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.recent_present_percentiles_ns, [0; 3]);

        // One recorded interval: exactly one entry is live, and the
        // percentile is that interval (the normal path is unchanged).
        timing.record(1.0);
        timing.record(1.01);
        assert_eq!(
            presented_history_sample_count(timing.delta_count.load(Ordering::Relaxed)),
            1
        );
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.recent_present_percentiles_ns, [10_000_000; 3]);
    }

    #[test]
    fn presented_timing_counts_dropped_frames_and_measures_deltas() {
        // Binary-exact timestamps keep the ns expectations free of float noise.
        let timing = PresentedTiming::new();
        timing.record(0.0);
        timing.record(100.0);
        timing.record(100.25);
        timing.record(0.0);
        timing.record(101.0);

        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.frames_never_presented, 2);
        assert_eq!(stats.frames_presented_on_glass, 3);
        assert_eq!(stats.last_presented_time_secs, 101.0);
        assert_eq!(stats.last_present_delta_ns, 750_000_000);
        assert_eq!(stats.min_present_delta_ns, 250_000_000);
        assert_eq!(stats.max_present_delta_ns, 750_000_000);
        // Both deltas (250 ms and 750 ms) land in the > 50 ms bucket; the
        // mean is their average.
        assert_eq!(stats.mean_present_delta_ns, 500_000_000);
        assert_eq!(stats.present_delta_buckets, [0, 0, 0, 0, 2]);
    }

    #[test]
    fn presented_timing_starts_empty_and_ignores_backwards_deltas() {
        let timing = PresentedTiming::new();
        timing.record(0.0);
        timing.record(5.0);
        timing.record(4.0);

        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.frames_never_presented, 1);
        assert_eq!(stats.frames_presented_on_glass, 2);
        // The backwards callback does not become the watermark: the
        // latest on-glass time stays the maximum (5.0), so a later
        // callback measures its delta from 5.0 rather than from the
        // stale 4.0 callback.
        assert_eq!(stats.last_presented_time_secs, 5.0);
        assert_eq!(stats.last_present_delta_ns, 0);
        assert_eq!(stats.min_present_delta_ns, 0);
        assert_eq!(stats.max_present_delta_ns, 0);
        // No valid delta was recorded (never-presented and backwards
        // timestamps are excluded), so the mean and buckets stay at zero.
        assert_eq!(stats.mean_present_delta_ns, 0);
        assert_eq!(stats.present_delta_buckets, [0, 0, 0, 0, 0]);

        let fresh = PresentationStats::default();
        assert_eq!(fresh.last_presented_time_secs, 0.0);
        assert_eq!(fresh.frames_presented_on_glass, 0);
        assert_eq!(fresh.frames_never_presented, 0);
        assert_eq!(fresh.mean_present_delta_ns, 0);
        assert_eq!(fresh.present_delta_buckets, [0, 0, 0, 0, 0]);
    }

    #[test]
    fn presented_timing_never_rewinds_its_watermark_on_out_of_order_callbacks() {
        // Presented handlers are asynchronous: a callback for an
        // earlier drawable can land after a later one. The watermark
        // must stay at the maximum on-glass time, so the following
        // callback measures one real display interval (5.0 -> 6.0),
        // not a double interval measured from the stale 4.0 callback.
        let timing = PresentedTiming::new();
        timing.record(5.0);
        timing.record(4.0);
        timing.record(6.0);

        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.last_presented_time_secs, 6.0);
        assert_eq!(stats.last_present_delta_ns, 1_000_000_000);
        assert_eq!(stats.mean_present_delta_ns, 1_000_000_000);
        assert_eq!(stats.max_present_delta_ns, 1_000_000_000);
        assert_eq!(stats.present_delta_buckets, [0, 0, 0, 0, 1]);
    }

    #[test]
    fn hitch_counters_use_strict_thresholds_and_accumulate() {
        const MS: u64 = 1_000_000;
        let timing = PresentedTiming::new();
        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!((stats.frames_over_100ms, stats.frames_over_150ms), (0, 0));
        // Exactly at a cut does not count (strictly-over convention);
        // the 150 ms gap still counts toward the 100 ms cut.
        timing.record_delta_ns(100 * MS);
        timing.record_delta_ns(150 * MS);
        timing.snapshot_into(&mut stats);
        assert_eq!((stats.frames_over_100ms, stats.frames_over_150ms), (1, 0));
        // One nanosecond past each cut counts, and the 150 ms counter is
        // a subset of the 100 ms one.
        timing.record_delta_ns(100 * MS + 1);
        timing.record_delta_ns(150 * MS + 1);
        timing.record_delta_ns(1_000 * MS);
        timing.snapshot_into(&mut stats);
        assert_eq!((stats.frames_over_100ms, stats.frames_over_150ms), (4, 2));
        // The worst frame is the existing max, not a separate counter.
        assert_eq!(stats.max_present_delta_ns, 1_000 * MS);
    }

    #[test]
    fn present_delta_bucket_boundaries() {
        const MS: u64 = 1_000_000;
        // < 20 ms bucket, including just below the boundary.
        assert_eq!(present_delta_bucket(0), 0);
        assert_eq!(present_delta_bucket(19 * MS + 900_000), 0); // 19.9 ms
        assert_eq!(present_delta_bucket(20 * MS - 1), 0);
        // Lower bounds are inclusive.
        assert_eq!(present_delta_bucket(20 * MS), 1);
        assert_eq!(present_delta_bucket(28 * MS - 1), 1);
        assert_eq!(present_delta_bucket(28 * MS), 2);
        // The 30 Hz cadence (33⅓ ms) sits in the 28–38 ms bucket.
        assert_eq!(present_delta_bucket(33_333_333), 2); // 33.3 ms
        assert_eq!(present_delta_bucket(38 * MS - 1), 2);
        assert_eq!(present_delta_bucket(38 * MS), 3);
        // Exactly 50 ms stays in the 38–50 ms bucket; only strictly
        // greater gaps land in the > 50 ms bucket.
        assert_eq!(present_delta_bucket(50 * MS), 3);
        assert_eq!(present_delta_bucket(50 * MS + 100_000), 4); // 50.1 ms
        assert_eq!(present_delta_bucket(u64::MAX), 4);
    }

    #[test]
    fn gpu_duration_ns_accepts_only_started_finite_ordered_intervals() {
        // Binary-exact intervals keep the ns expectations free of float noise.
        assert_eq!(gpu_duration_ns(100.0, 100.25), Some(250_000_000));
        assert_eq!(gpu_duration_ns(100.0, 100.015625), Some(15_625_000));
        // `end == start` is accepted (zero-length execution), unlike the
        // strictly-positive guard in `render.rs`.
        assert_eq!(gpu_duration_ns(100.0, 100.0), Some(0));
        // A zero or negative start means the GPU never started the buffer.
        assert_eq!(gpu_duration_ns(0.0, 1.0), None);
        assert_eq!(gpu_duration_ns(-1.0, 1.0), None);
        // The end must not precede the start.
        assert_eq!(gpu_duration_ns(100.0, 99.0), None);
        // Non-finite timestamps are rejected on either side.
        assert_eq!(gpu_duration_ns(f64::NAN, 100.0), None);
        assert_eq!(gpu_duration_ns(100.0, f64::NAN), None);
        assert_eq!(gpu_duration_ns(f64::INFINITY, f64::INFINITY), None);
        assert_eq!(gpu_duration_ns(100.0, f64::INFINITY), None);
        assert_eq!(gpu_duration_ns(100.0, f64::NEG_INFINITY), None);
        // An absurd-but-finite interval saturates instead of wrapping.
        assert_eq!(gpu_duration_ns(1.0, f64::MAX), Some(u64::MAX));
    }

    #[test]
    fn gpu_sample_accumulation_tracks_total_max_last_and_over_33ms() {
        let mut stats = PresentationStats::default();
        assert_eq!(stats.gpu_sampled_frames, 0);
        assert_eq!(stats.gpu_ns_total, 0);
        assert_eq!(stats.gpu_ns_max, 0);
        assert_eq!(stats.gpu_ns_last, 0);
        assert_eq!(stats.gpu_ns_over_33ms, 0);
        assert_eq!(stats.average_gpu_ns(), 0);

        record_gpu_sample(&mut stats, 16_000_000);
        // Exactly 33 ms is not *over* 33 ms.
        record_gpu_sample(&mut stats, 33_000_000);
        record_gpu_sample(&mut stats, 33_333_333);
        record_gpu_sample(&mut stats, 5_000_000);
        assert_eq!(stats.gpu_sampled_frames, 4);
        assert_eq!(stats.gpu_ns_total, 87_333_333);
        assert_eq!(stats.gpu_ns_max, 33_333_333);
        assert_eq!(stats.gpu_ns_last, 5_000_000);
        assert_eq!(stats.gpu_ns_over_33ms, 1);
        assert_eq!(stats.average_gpu_ns(), 21_833_333);

        // Counters saturate rather than wrapping on absurd durations.
        let mut stats = PresentationStats::default();
        record_gpu_sample(&mut stats, u64::MAX);
        record_gpu_sample(&mut stats, u64::MAX);
        assert_eq!(stats.gpu_sampled_frames, 2);
        assert_eq!(stats.gpu_ns_total, u64::MAX);
        assert_eq!(stats.gpu_ns_max, u64::MAX);
        assert_eq!(stats.gpu_ns_last, u64::MAX);
        assert_eq!(stats.gpu_ns_over_33ms, 2);
        assert_eq!(stats.average_gpu_ns(), u64::MAX / 2);
    }

    #[test]
    fn encode_sample_accumulation_tracks_total_max_and_at_least_1ms_count() {
        let mut stats = PresentationStats::default();
        assert_eq!(stats.encode_ns_at_least_1ms_frames, 0);

        record_encode_sample(&mut stats, 500_000);
        // Exactly 1 ms counts: the cut is at-or-above, not strictly over.
        record_encode_sample(&mut stats, 1_000_000);
        record_encode_sample(&mut stats, 2_500_000);
        assert_eq!(stats.total_encode_ns, 4_000_000);
        assert_eq!(stats.max_encode_ns, 2_500_000);
        assert_eq!(stats.encode_ns_at_least_1ms_frames, 2);

        // Counters saturate rather than wrapping on absurd durations.
        let mut stats = PresentationStats::default();
        record_encode_sample(&mut stats, u64::MAX);
        record_encode_sample(&mut stats, u64::MAX);
        assert_eq!(stats.total_encode_ns, u64::MAX);
        assert_eq!(stats.max_encode_ns, u64::MAX);
        assert_eq!(stats.encode_ns_at_least_1ms_frames, 2);
    }

    #[test]
    fn presented_timing_mean_and_buckets_track_recorded_deltas() {
        let timing = PresentedTiming::new();
        // A fresh sink has a zero count: the derived mean is 0, not a
        // division by zero, and every bucket is empty.
        let mut stats = PresentationStats::default();
        timing.snapshot_into(&mut stats);
        assert_eq!(stats.mean_present_delta_ns, 0);
        assert_eq!(stats.present_delta_buckets, [0, 0, 0, 0, 0]);

        // Deltas of 10 ms, 30 ms and 60 ms: one frame establishes the
        // baseline (no delta), the next three each record one delta.
        timing.record(100.0);
        timing.record(100.01);
        timing.record(100.04);
        timing.record(100.10);
        // A never-presented timestamp must not enter the cadence aggregates.
        timing.record(0.0);

        timing.snapshot_into(&mut stats);
        assert_eq!(stats.last_present_delta_ns, 60_000_000);
        assert_eq!(stats.min_present_delta_ns, 10_000_000);
        assert_eq!(stats.max_present_delta_ns, 60_000_000);
        // (10 + 30 + 60) ms / 3, integer-divided.
        assert_eq!(stats.mean_present_delta_ns, 33_333_333);
        assert_eq!(stats.present_delta_buckets, [1, 0, 1, 0, 1]);
    }

    #[test]
    fn staging_slot_rotates_with_frames_in_flight_and_needs_allocation_only_when_short() {
        // Frames are numbered from one; the slot rotation matches the
        // source-texture ring so a slot is only reused after its frame
        // retired at acquisition.
        assert_eq!(staging_slot_for_sequence(1), 0);
        assert_eq!(staging_slot_for_sequence(2), 1);
        assert_eq!(staging_slot_for_sequence(3), 2);
        assert_eq!(staging_slot_for_sequence(4), 0);
        assert_eq!(staging_slot_for_sequence(5), 1);
        assert_eq!(staging_slot_for_sequence(10), 0);
        // Sequence 0 is never vended (frames start at one); saturation
        // keeps the helper total instead of wrapping to a huge index.
        assert_eq!(staging_slot_for_sequence(0), 0);

        // An empty slot always allocates; a cached buffer allocates
        // again only when the upload outgrows its capacity.
        assert!(staging_needs_allocation(None, 0));
        assert!(staging_needs_allocation(None, 64));
        assert!(!staging_needs_allocation(Some(64), 64));
        assert!(!staging_needs_allocation(Some(128), 64));
        assert!(staging_needs_allocation(Some(64), 65));
    }

    #[test]
    fn previous_frame_cpu_hold_is_skipped_only_on_display_link_path() {
        // nextDrawable acquires keep the CPU hold; caller-supplied
        // (display-link) acquires must not block the link callback on
        // the previous frame's GPU signal.
        assert!(previous_frame_cpu_hold_required(false));
        assert!(!previous_frame_cpu_hold_required(true));
    }

    #[test]
    fn nonblocking_retire_target_never_pops_an_incomplete_frame() {
        // Nothing completed: the target stays at the retired watermark,
        // so the display-link acquire pops nothing and returns a
        // retryable defer instead of waiting.
        assert_eq!(nonblocking_retire_target(1, 0), 0);
        assert_eq!(nonblocking_retire_target(5, 0), 0);
        // Partial completion pops exactly the completed prefix.
        assert_eq!(nonblocking_retire_target(5, 3), 3);
        // Coverage is inclusive and never retires past the request.
        assert_eq!(nonblocking_retire_target(5, 5), 5);
        assert_eq!(nonblocking_retire_target(5, 9), 5);
        // Boundary values do not wrap.
        assert_eq!(nonblocking_retire_target(0, 0), 0);
        assert_eq!(nonblocking_retire_target(u64::MAX, 7), 7);
        assert_eq!(nonblocking_retire_target(7, u64::MAX), 7);
    }

    #[test]
    fn flight_limit_defaults_to_two_and_env_accepts_only_two_or_three() {
        // Default is 2 (pool stays 3); env still honors exactly {2, 3}
        // and refuses everything else, as before.
        assert_eq!(DEFAULT_PRESENT_FLIGHT_LIMIT, 2);
        assert_eq!(MAX_PRESENT_FRAMES_IN_FLIGHT, 3);
        assert_eq!(parse_flight_limit_env(None).unwrap(), 2);
        assert_eq!(parse_flight_limit_env(Some("2".into())).unwrap(), 2);
        assert_eq!(parse_flight_limit_env(Some("3".into())).unwrap(), 3);
        let error = parse_flight_limit_env(Some("4".into())).unwrap_err();
        assert_eq!(error.operation, "XENORA_PRESENT_FRAMES_IN_FLIGHT");

        // A headless presenter carries the default flight limit.
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let presenter = gpu.new_headless_presenter(4, 4).unwrap();
        assert_eq!(presenter.flight_limit, DEFAULT_PRESENT_FLIGHT_LIMIT);
    }

    #[test]
    fn rgba_to_bgra_swizzle_is_exact_per_pixel() {
        // On macOS this exercises the vImage path; elsewhere (or on
        // any vImage error) the scalar fallback. Either way the bytes
        // must be the exact [r,g,b,a] -> [b,g,r,a] permutation.
        let src = [10u8, 20, 30, 40, 200, 150, 100, 50, 0, 0, 0, 255];
        let mut dst = [0u8; 12];
        swizzle_rgba8_to_bgra(&src, &mut dst);
        assert_eq!(dst, [30, 20, 10, 40, 100, 150, 200, 50, 0, 0, 0, 255]);
        // Empty inputs are a no-op on both paths.
        swizzle_rgba8_to_bgra(&[], &mut []);
        swap_red_blue_in_place(&mut dst).unwrap();
        assert_eq!(dst, src);
        swap_red_blue_in_place(&mut []).unwrap();
        assert!(swap_red_blue_in_place(&mut dst[..3]).is_err());
        assert_eq!(dst, src);
    }

    #[test]
    fn encode_upload_rgba8_reuses_staging_buffers_across_frames() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        // Four same-size uploads: one staging allocation per
        // frames-in-flight slot (sequences 1-3), then sequence 4 reuses
        // slot 0 instead of allocating a fourth buffer. Every frame's
        // pixels must still land intact, which also proves the reused
        // slot was not overwritten while the GPU was reading it.
        for seq in 1..=4u8 {
            let pixels = [seq * 40, 90, 160, 255].repeat(16);
            let frame = presenter.acquire_frame().unwrap();
            frame.encode_upload_rgba8(&pixels).unwrap();
            let presented = frame.finish_and_wait().unwrap();
            assert_eq!(presented.sequence, u64::from(seq));
            let read =
                unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 4, 4) }.unwrap();
            assert_eq!(read, pixels);
        }
        let stats = presenter.stats();
        assert_eq!(stats.staging_buffer_allocations, 3);
        // The scaled/texture paths allocate no staging buffers; the
        // count above is the ring's, folded into this snapshot.
        assert_eq!(stats.source_texture_allocations, 0);
    }

    #[test]
    fn encode_upload_rgba8_rejects_mismatched_byte_count() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        let frame = presenter.acquire_frame().unwrap();
        let err = frame.encode_upload_rgba8(&[0u8; 16]).unwrap_err();
        assert!(
            err.to_string()
                .contains("pixel buffer byte length does not match frame extent")
        );
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn headless_presenter_uploads_and_reads_back_sequential_frames() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(2, 2).unwrap();
        let frame1_pixels = [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ];
        let frame1 = presenter.acquire_frame().unwrap();
        frame1.encode_upload_rgba8(&frame1_pixels).unwrap();
        let p1 = frame1.finish_and_wait().unwrap();
        assert_eq!(p1.sequence, 1);
        let read1 = unsafe { MetalPresenter::read_texture_rgba8(&p1.texture, 2, 2) }.unwrap();
        assert_eq!(read1, frame1_pixels);

        presenter.resize(4, 1).unwrap();
        let frame2_pixels = [
            12, 34, 56, 255, 78, 90, 123, 255, 200, 100, 50, 255, 1, 2, 3, 255,
        ];
        let frame2 = presenter.acquire_frame().unwrap();
        frame2.encode_upload_rgba8(&frame2_pixels).unwrap();
        let p2 = frame2.finish_and_wait().unwrap();
        assert_eq!(p2.sequence, 2);
        let read2 = unsafe { MetalPresenter::read_texture_rgba8(&p2.texture, 4, 1) }.unwrap();
        assert_eq!(read2, frame2_pixels);
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn headless_presenter_spatial_upscale_writes_ring_texture() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(8, 4).unwrap();
        presenter.set_metalfx_mode(MetalFxMode::Spatial);
        assert_eq!(presenter.metalfx_mode(), MetalFxMode::Spatial);
        // 4x2 source, opaque gradient; the 2x spatial upscale (or the
        // logged bilinear fallback on unsupported hardware) must still
        // land in the headless ring via quad pass.
        let mut pixels = vec![0u8; 4 * 2 * 4];
        for (index, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[(index * 32) as u8, 128, 255 - (index * 16) as u8, 255]);
        }
        let mut frame = presenter.acquire_frame().unwrap();
        frame
            .encode_present_rgba8_scaled(&pixels, 4, 2, UpscaleFilter::Bilinear, None)
            .unwrap();
        let presented = frame.finish_and_wait().unwrap();
        let read = unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 8, 4) }.unwrap();
        assert_eq!(read.len(), 8 * 4 * 4);
        assert!(read.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        assert!(read.iter().any(|&byte| byte != 0));
    }

    #[test]
    fn presenter_metalfx_mode_defaults_follow_post_processor() {
        // Construction reads $XENORA_METALFX once; attaching no processor
        // resets to Off, mirroring post_processor_for_mode(Off) == None.
        let gpu = NativeCompute::new();
        let Ok(gpu) = gpu else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        presenter.set_post_processor(None);
        assert_eq!(presenter.metalfx_mode(), MetalFxMode::Off);
        presenter.set_metalfx_mode(MetalFxMode::Spatial);
        assert_eq!(presenter.metalfx_mode(), MetalFxMode::Spatial);
        presenter.set_post_processor(None);
        assert_eq!(presenter.metalfx_mode(), MetalFxMode::Off);
    }

    #[test]
    fn display_link_guard_refuses_timed_pacing_only_when_link_active() {
        // No pacing requested: plain present either way.
        assert!(!timed_pacing_allowed(false, false));
        assert!(!timed_pacing_allowed(false, true));
        // Pacing requested: timed present only with no display link; an
        // active link must refuse it (timed presents assert there).
        assert!(timed_pacing_allowed(true, false));
        assert!(!timed_pacing_allowed(true, true));
    }

    #[test]
    fn display_link_encode_budget_is_target_minus_now_clamped_at_zero() {
        assert_eq!(display_link_encode_budget_seconds(10.0, 9.75), 0.25);
        assert_eq!(display_link_encode_budget_seconds(10.0, 10.0), 0.0);
        assert_eq!(display_link_encode_budget_seconds(10.0, 10.5), 0.0);
    }

    #[test]
    fn display_link_active_defaults_false_and_setter_toggles() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        assert!(!presenter.display_link_active());
        presenter.set_display_link_active(true);
        assert!(presenter.display_link_active());
        presenter.set_display_link_active(false);
        assert!(!presenter.display_link_active());
    }

    #[test]
    fn acquire_frame_with_drawable_validates_and_finishes() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_layer_presenter(4, 4).unwrap();
        let layer = presenter.layer().expect("layer-backed presenter");
        // A detached layer may report bounded drawable loss instead of
        // vending one; there is then nothing to hand to the new path.
        let Some(drawable) = layer.nextDrawable() else {
            return;
        };
        // A headless presenter cannot supply a layer drawable: it must
        // refuse rather than silently use its ring, and the refusal must
        // not consume the sequence (the layer acquire below is sequence 1).
        let mut headless = gpu.new_headless_presenter(4, 4).unwrap();
        let Err(error) = headless.acquire_frame_with_drawable(drawable.as_ref()) else {
            panic!("headless presenter accepted a layer drawable");
        };
        assert_eq!(error.operation, "acquire_frame_with_drawable");

        let frame = presenter
            .acquire_frame_with_drawable(drawable.as_ref())
            .unwrap();
        assert_eq!(frame.sequence(), 1);
        frame.encode_clear([9, 8, 7, 255]).unwrap();
        let presented = frame.finish_and_wait().unwrap();
        assert_eq!(presented.sequence, 1);

        // A drawable vended at the old extent must be refused after a
        // resize, with the same extent message `acquire_frame` uses.
        let Some(stale) = layer.nextDrawable() else {
            return;
        };
        presenter.resize(8, 4).unwrap();
        let Err(error) = presenter.acquire_frame_with_drawable(stale.as_ref()) else {
            panic!("stale-extent drawable was accepted after resize");
        };
        assert_eq!(error.operation, "acquire_frame_with_drawable");
        assert!(
            error
                .to_string()
                .contains("drawable does not match configured device, format or extent")
        );
    }

    #[test]
    fn layer_pacing_contract_is_revalidated_on_acquire() {
        // `layer()` hands out a retained clone, so external code can
        // mutate the layer behind the presenter's back. Disabling
        // vsync (`displaySyncEnabled`) or shrinking the drawable pool
        // under the flight limit must fail acquisition loudly rather
        // than silently uncapping presents or starving the pool into
        // full-timeout `nextDrawable` stalls. Validation runs before
        // `nextDrawable`, so these refusals are deterministic even on
        // a detached layer.
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_layer_presenter(4, 4).unwrap();
        let layer = presenter.layer().expect("layer-backed presenter");

        layer.setDisplaySyncEnabled(false);
        let Err(error) = presenter.acquire_frame() else {
            panic!("acquire_frame accepted a layer with display sync disabled");
        };
        assert_eq!(error.operation, "nextDrawable");
        assert!(
            error.to_string().contains("display sync"),
            "expected display-sync refusal, got {error}"
        );
        layer.setDisplaySyncEnabled(true);

        layer.setMaximumDrawableCount(2);
        let Err(error) = presenter.acquire_frame() else {
            panic!("acquire_frame accepted a shrunken drawable pool");
        };
        assert_eq!(error.operation, "nextDrawable");
        assert!(
            error.to_string().contains("drawable count"),
            "expected drawable-count refusal, got {error}"
        );
        layer.setMaximumDrawableCount(MAX_PRESENT_FRAMES_IN_FLIGHT);

        // The display-link path mirrors the same contract (its skipped
        // call is only `nextDrawable`, not the pacing properties).
        // A detached layer may vend no drawable to test with.
        let Some(drawable) = layer.nextDrawable() else {
            return;
        };
        layer.setDisplaySyncEnabled(false);
        let Err(error) = presenter.acquire_frame_with_drawable(drawable.as_ref()) else {
            panic!("acquire_frame_with_drawable accepted display sync disabled");
        };
        assert_eq!(error.operation, "acquire_frame_with_drawable");
        layer.setDisplaySyncEnabled(true);

        // Both refusals left the sequence unconsumed: the restored
        // contract acquires sequence 1.
        let frame = presenter
            .acquire_frame_with_drawable(drawable.as_ref())
            .unwrap();
        assert_eq!(frame.sequence(), 1);
        frame.encode_clear([0, 0, 0, 255]).unwrap();
        frame.finish_and_wait().unwrap();
    }

    fn valid_texture_source_facts() -> TextureSourceFacts {
        TextureSourceFacts {
            same_device: true,
            is_target_itself: false,
            is_framebuffer_only: false,
            is_memoryless: false,
            has_shader_read: true,
            is_2d: true,
            sample_count: 1,
            array_length: 1,
            depth: 1,
            mip_levels: 1,
            width: 64,
            height: 64,
            format: MTLPixelFormat::RGBA8Unorm,
        }
    }

    #[test]
    fn texture_source_validation_accepts_sampleable_source_and_refuses_each_contract_break() {
        // The happy shape (a shared ShaderRead RGBA8 2D texture on the
        // presenter's device) passes.
        assert!(validate_texture_source(&valid_texture_source_facts()).is_ok());

        let refusals: &[(&str, fn(&mut TextureSourceFacts))] = &[
            ("source device is not the presenter device", |f| {
                f.same_device = false
            }),
            ("source is this frame's own render target", |f| {
                f.is_target_itself = true
            }),
            ("framebuffer-only", |f| f.is_framebuffer_only = true),
            ("memoryless", |f| f.is_memoryless = true),
            ("lacks MTLTextureUsageShaderRead", |f| {
                f.has_shader_read = false
            }),
            ("single-sample", |f| f.is_2d = false),
            ("single-sample", |f| f.sample_count = 4),
            ("single-sample", |f| f.array_length = 2),
            ("single-sample", |f| f.depth = 2),
            ("single-sample", |f| f.mip_levels = 0),
            ("depth/stencil", |f| {
                f.format = MTLPixelFormat::Depth32Float_Stencil8
            }),
            ("outside the bounded presentation contract", |f| f.width = 0),
            ("outside the bounded presentation contract", |f| {
                f.height = MAX_PRESENT_DIMENSION + 1
            }),
        ];
        for (expected, mutate) in refusals {
            let mut facts = valid_texture_source_facts();
            mutate(&mut facts);
            let error = validate_texture_source(&facts).unwrap_err();
            assert_eq!(error.operation, "encode_present_texture");
            assert!(
                error.to_string().contains(expected),
                "expected refusal containing {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn texture_present_route_blits_only_on_identical_format_extent_full_viewport() {
        let rgba = MTLPixelFormat::RGBA8Unorm;
        let bgra = MTLPixelFormat::BGRA8Unorm;
        // Identical format/extent, full viewport, blit-able target,
        // sampled texture is the caller's source: the GPU blit route.
        assert_eq!(
            present_texture_route(rgba, rgba, (64, 64), (64, 64), true, false, true),
            PresentTextureRoute::Blit
        );
        // Layer drawable targets are framebuffer-only: quad (which is
        // also a render attachment and therefore legal there).
        assert_eq!(
            present_texture_route(bgra, bgra, (64, 64), (64, 64), true, true, true),
            PresentTextureRoute::Quad
        );
        // Format conversion (RGBA8 source into BGRA8 drawable) is the
        // quad's job.
        assert_eq!(
            present_texture_route(rgba, bgra, (64, 64), (64, 64), true, false, true),
            PresentTextureRoute::Quad
        );
        // Scaling and letterboxing need the quad's viewport/scissor.
        assert_eq!(
            present_texture_route(rgba, rgba, (32, 32), (64, 64), true, false, true),
            PresentTextureRoute::Quad
        );
        assert_eq!(
            present_texture_route(rgba, rgba, (64, 64), (128, 64), false, false, true),
            PresentTextureRoute::Quad
        );
        // A MetalFX spatial intermediate must be sampled, not blitted.
        assert_eq!(
            present_texture_route(rgba, rgba, (64, 64), (64, 64), true, false, false),
            PresentTextureRoute::Quad
        );
    }

    #[test]
    fn presentation_quad_load_action_skips_the_clear_only_on_full_coverage() {
        let target = (1920, 1080);
        // Full-target viewport: the quad covers every pixel, so the clear
        // write would be dead and `DontCare` lets Metal skip it.
        assert_eq!(
            load_action_for((0, 0, 1920, 1080), target),
            MTLLoadAction::DontCare
        );
        // Letterbox bars (reduced height) and pillarbox bars (reduced
        // width) are outside the quad and must still be cleared.
        assert_eq!(
            load_action_for((0, 0, 1920, 800), target),
            MTLLoadAction::Clear
        );
        assert_eq!(
            load_action_for((0, 0, 1500, 1080), target),
            MTLLoadAction::Clear
        );
        // A viewport smaller in both axes is likewise not full coverage.
        assert_eq!(
            load_action_for((0, 0, 960, 540), target),
            MTLLoadAction::Clear
        );
        // Matching extent at a non-zero origin does not cover the target.
        assert_eq!(
            load_action_for((10, 10, 1920, 1080), target),
            MTLLoadAction::Clear
        );
    }

    #[test]
    fn mid_grey_is_byte_exact_through_the_present_copy_chain() {
        // Color contract rule 2 (see PRESENT_PIXEL_FORMAT): the present
        // chain is a byte-exact passthrough for display-encoded bytes.
        // Mid-grey 128 is the discriminating value: an erroneous
        // sRGB-decode without re-encode would turn it into 55, and an
        // erroneous encode would turn it into 188. Nearest filtering
        // and a 1:1 extent keep every output texel a pure copy.
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        let pixels = [128u8, 128, 128, 255].repeat(16);
        let mut frame = presenter.acquire_frame().unwrap();
        frame
            .encode_present_rgba8_scaled(&pixels, 4, 4, UpscaleFilter::Nearest, None)
            .unwrap();
        let presented = frame.finish_and_wait().unwrap();
        let read = unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 4, 4) }.unwrap();
        assert_eq!(read, pixels);
    }

    #[test]
    fn layer_presenter_declares_srgb_colorspace_over_bgra8_drawables() {
        // Color contract rule 2: the layer format stays non-sRGB
        // BGRA8Unorm (byte passthrough) and the sRGB tagging is carried
        // by an explicit colorspace instead of nil ("no color matching").
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let presenter = gpu.new_layer_presenter(4, 4).unwrap();
        let layer = presenter.layer().expect("layer-backed presenter");
        assert_eq!(layer.pixelFormat(), LAYER_PIXEL_FORMAT);
        assert_eq!(LAYER_PIXEL_FORMAT, MTLPixelFormat::BGRA8Unorm);
        assert!(
            !layer_colorspace(&layer).is_null(),
            "CAMetalLayer.colorspace must be the explicitly installed sRGB space"
        );
    }

    fn shared_rgba8_source(
        gpu: &NativeCompute,
        width: usize,
        height: usize,
        usage: MTLTextureUsage,
        pixels: &[u8],
    ) -> Retained<ProtocolObject<dyn MTLTexture>> {
        // SAFETY: dimensions are small literals at the call sites and
        // RGBA8Unorm is valid on all Apple GPUs.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                PRESENT_PIXEL_FORMAT,
                width,
                height,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(usage);
        let texture = gpu
            .device()
            .newTextureWithDescriptor(&descriptor)
            .expect("source texture allocation");
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        let ptr = NonNull::new(pixels.as_ptr().cast_mut().cast::<c_void>()).unwrap();
        // SAFETY: `pixels` is exactly width*height*4 tightly packed bytes.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, width * 4);
        }
        texture
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn texture_present_scales_source_without_uploading_through_source_ring() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(8, 4).unwrap();
        let mut source_pixels = vec![0u8; 4 * 2 * 4];
        for (index, px) in source_pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[(index * 32) as u8, 128, 255 - (index * 16) as u8, 255]);
        }
        let source = shared_rgba8_source(
            &gpu,
            4,
            2,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
            &source_pixels,
        );
        let presented = presenter
            .present_texture(&source, UpscaleFilter::Bilinear, Some((16, 9)))
            .unwrap();
        presenter.flush().unwrap();
        let stats = presenter.stats();
        assert_eq!(stats.texture_frames_presented, 1);
        assert_eq!(stats.texture_blit_frames_presented, 0);
        // No reusable source texture was allocated or reused: the
        // caller's texture was sampled in place.
        assert_eq!(stats.source_texture_allocations, 0);
        assert_eq!(stats.source_texture_reuses, 0);
        // SAFETY: `flush` completed every submitted frame writing the
        // retained ring texture, and no later acquire can reuse it yet.
        let read = unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 8, 4) }.unwrap();
        assert_eq!(read.len(), 8 * 4 * 4);
        assert!(read.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        assert!(read.iter().any(|&byte| byte != 0));
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn texture_present_blits_identical_extent_headless_target() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(8, 4).unwrap();
        let mut source_pixels = vec![0u8; 8 * 4 * 4];
        for (index, px) in source_pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[(index * 7) as u8, (index * 13) as u8, 200, 255]);
        }
        let source = shared_rgba8_source(
            &gpu,
            8,
            4,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
            &source_pixels,
        );
        let presented = presenter
            .present_texture(&source, UpscaleFilter::Bilinear, None)
            .unwrap();
        presenter.flush().unwrap();
        let stats = presenter.stats();
        assert_eq!(stats.texture_frames_presented, 1);
        assert_eq!(stats.texture_blit_frames_presented, 1);
        assert_eq!(stats.source_texture_allocations, 0);
        // SAFETY: `flush` completed the blit into the retained ring
        // texture, and no later acquire can reuse it yet.
        let read = unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 8, 4) }.unwrap();
        assert_eq!(read, source_pixels);
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn texture_present_refuses_sources_the_quad_cannot_sample() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(4, 4).unwrap();
        // A render-target-only texture (the usage `render_rgba8`
        // allocates its readback targets with) lacks ShaderRead: the
        // present quad must refuse it, not feed it to the sampler.
        let unreadable = shared_rgba8_source(&gpu, 4, 4, MTLTextureUsage::RenderTarget, &[0u8; 64]);
        let Err(error) = presenter.present_texture(&unreadable, UpscaleFilter::Bilinear, None)
        else {
            panic!("unreadable source must be refused");
        };
        assert!(
            error
                .to_string()
                .contains("lacks MTLTextureUsageShaderRead"),
            "{error}"
        );

        // The frame's own target can never be its sample source.
        let mut frame = presenter.acquire_frame().unwrap();
        let own_target: Retained<ProtocolObject<dyn MTLTexture>> = Message::retain(frame.texture());
        let Err(error) = frame.encode_present_texture(&own_target, UpscaleFilter::Bilinear, None)
        else {
            panic!("own-target source must be refused");
        };
        assert!(
            error
                .to_string()
                .contains("source is this frame's own render target"),
            "{error}"
        );
    }

    #[test]
    fn queue_residency_os_gate_matches_sdk_availability() {
        // Only the layer-managed set (CAMetalLayer.residencySet) is
        // attached now: macOS 26+. Headless mode attaches no set at
        // any version, so there is no macOS 15 owned-set gate left.
        assert!(!queue_residency_os_supported(15));
        assert!(!queue_residency_os_supported(25));
        assert!(queue_residency_os_supported(26));
    }

    #[test]
    fn queue_residency_keepalive_only_for_layer_set_at_cadence() {
        // Headless (`Unavailable`) never refreshes, however old the
        // stamp; a layer-managed set refreshes exactly at the shared
        // 250 ms cadence and not before, and a backwards `now` is
        // never due.
        let last = Instant::now();
        let due_at = last + Duration::from_millis(250);
        let just_before = last + Duration::from_millis(249);
        assert!(!queue_residency_refresh_due(false, last, due_at));
        assert!(!queue_residency_refresh_due(true, last, just_before));
        assert!(queue_residency_refresh_due(true, last, due_at));
        if let Some(earlier) = last.checked_sub(Duration::from_millis(1)) {
            assert!(!queue_residency_refresh_due(true, last, earlier));
        }
    }

    #[test]
    fn queue_residency_keepalive_reads_no_clock_without_a_set() {
        // The present path's improvement: with no adopted set the
        // helper must return before consulting the clock or the set.
        // Both are panic closures, so any work at all fails the test.
        let last = Instant::now();
        let mut stamp = last;
        let refreshed = refresh_queue_residency_keepalive(
            false,
            &mut stamp,
            || panic!("clock must not be read when no residency set is adopted"),
            || panic!("requestResidency must not run when no residency set is adopted"),
        );
        assert!(!refreshed);
        assert_eq!(stamp, last);
    }

    #[test]
    fn queue_residency_keepalive_requests_at_cadence_and_stamps_only_on_request() {
        let last = Instant::now();
        let mut stamp = last;
        let mut requests = 0u32;
        // One millisecond short of the cadence: no request, no stamp.
        assert!(!refresh_queue_residency_keepalive(
            true,
            &mut stamp,
            || last + Duration::from_millis(249),
            || requests += 1,
        ));
        assert_eq!(requests, 0);
        assert_eq!(stamp, last);
        // Due: exactly one request, and the stamp advances to `now`.
        let now = last + Duration::from_millis(250);
        assert!(refresh_queue_residency_keepalive(
            true,
            &mut stamp,
            || now,
            || requests += 1,
        ));
        assert_eq!(requests, 1);
        assert_eq!(stamp, now);
        // A backwards clock is never due and never re-stamps.
        assert!(!refresh_queue_residency_keepalive(
            true,
            &mut stamp,
            || last,
            || requests += 1,
        ));
        assert_eq!(requests, 1);
        assert_eq!(stamp, now);
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn headless_presenter_has_no_queue_residency_set_and_resize_defers_nothing() {
        let gpu = NativeCompute::new().unwrap();
        let mut presenter = gpu.new_headless_presenter(8, 4).unwrap();
        // Headless attaches no queue residency set at any OS version:
        // the ring is made resident on demand and nothing is pinned
        // for the presenter's lifetime.
        assert!(!presenter.queue_residency_set_active());
        assert!(matches!(
            presenter.queue_residency_set,
            QueueResidencySet::Unavailable
        ));
        // Presents work on the on-demand fallback, exactly as the
        // pre-residency presenter did.
        presenter.acquire_frame().unwrap().finish().unwrap();
        // Resize releases the replaced ring synchronously in its own
        // commit: no removal is deferred, pending, or drained later,
        // so a resize burst cannot transiently retain a second ring.
        presenter.resize(16, 8).unwrap();
        assert!(!presenter.queue_residency_set_active());
        let stats = presenter.stats();
        assert_eq!(stats.pending_residency_removals, 0);
        assert_eq!(stats.residency_removals_deferred, 0);
        assert_eq!(stats.residency_removals_drained, 0);
        assert_eq!(stats.resizes, 1);
        // The new ring presents on demand too, across a full rotation.
        for _ in 0..MAX_PRESENT_FRAMES_IN_FLIGHT {
            presenter.acquire_frame().unwrap().finish().unwrap();
        }
        assert_eq!(presenter.stats().pending_residency_removals, 0);
        // Drop with no set attached is a no-op (asserts the path does
        // not crash; there is nothing to detach or end).
        drop(presenter);
    }

    #[test]
    fn demand_cache_builds_only_the_requested_slot_and_retries_after_failure() {
        let mut first: Option<u32> = None;
        let mut second: Option<u32> = None;
        let mut builds = 0_u32;

        // The first request builds exactly one value.
        assert_eq!(
            get_or_try_init(&mut first, || {
                builds += 1;
                Ok::<_, ()>(10)
            }),
            Ok(&10)
        );
        assert_eq!(builds, 1);
        // An identical repeat builds nothing.
        assert_eq!(
            get_or_try_init(&mut first, || {
                builds += 1;
                Ok::<_, ()>(10)
            }),
            Ok(&10)
        );
        assert_eq!(builds, 1);
        // The sibling slot was never touched.
        assert!(second.is_none());

        // A failing build is not cached: the error is returned unchanged and
        // the slot stays empty.
        assert_eq!(
            get_or_try_init(&mut second, || {
                builds += 1;
                Err::<u32, _>("transient")
            }),
            Err("transient")
        );
        assert!(second.is_none(), "a failed creation must not be cached");
        // The failure did not poison the unrelated cached variant.
        assert_eq!(first, Some(10));
        // The next request retries and succeeds.
        assert_eq!(
            get_or_try_init(&mut second, || {
                builds += 1;
                Ok::<_, &str>(20)
            }),
            Ok(&20)
        );
        assert_eq!(builds, 3);
        assert_eq!(second, Some(20));
    }

    #[test]
    fn present_variants_are_created_only_on_demand() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let mut presenter = gpu.new_headless_presenter(8, 4).unwrap();
        let allocated_before = gpu.device().currentAllocatedSize();
        // Construction creates no PSO, sampler or quad pass at all.
        assert!(presenter.pipelines.pso_rgba8.is_none());
        assert!(presenter.pipelines.pso_bgra8.is_none());
        assert!(presenter.pipelines.sampler_nearest.is_none());
        assert!(presenter.pipelines.sampler_bilinear.is_none());
        assert!(presenter.pipelines.quad_render_pass.is_none());

        let cold = Instant::now();
        presenter
            .ensure_present_quad(PRESENT_PIXEL_FORMAT, UpscaleFilter::Nearest, false)
            .unwrap();
        let cold = cold.elapsed();
        // Exactly the requested format and filter exist; no sibling variant.
        assert!(presenter.pipelines.pso_rgba8.is_some());
        assert!(
            presenter.pipelines.pso_bgra8.is_none(),
            "unused PSO variant must not be created"
        );
        assert!(presenter.pipelines.sampler_nearest.is_some());
        assert!(
            presenter.pipelines.sampler_bilinear.is_none(),
            "unused sampler variant must not be created"
        );

        let rgba = Retained::as_ptr(presenter.pipelines.pso_rgba8.as_ref().unwrap());
        let nearest = presenter.pipelines.sampler_nearest.as_ref().unwrap() as *const MetalSampler;
        let warm = Instant::now();
        presenter
            .ensure_present_quad(PRESENT_PIXEL_FORMAT, UpscaleFilter::Nearest, false)
            .unwrap();
        let warm = warm.elapsed();
        assert_eq!(
            Retained::as_ptr(presenter.pipelines.pso_rgba8.as_ref().unwrap()),
            rgba,
            "repeated request must reuse the cached PSO"
        );
        assert_eq!(
            presenter.pipelines.sampler_nearest.as_ref().unwrap() as *const MetalSampler,
            nearest,
            "repeated request must reuse the cached sampler"
        );

        // A different format creates only that missing PSO.
        presenter
            .ensure_present_quad(LAYER_PIXEL_FORMAT, UpscaleFilter::Nearest, false)
            .unwrap();
        assert!(presenter.pipelines.pso_bgra8.is_some());
        assert!(
            presenter.pipelines.sampler_bilinear.is_none(),
            "format switch must not create the other sampler"
        );

        // A different filter creates only that missing sampler.
        presenter
            .ensure_present_quad(LAYER_PIXEL_FORMAT, UpscaleFilter::Bilinear, false)
            .unwrap();
        assert!(presenter.pipelines.sampler_bilinear.is_some());
        let allocated_after = gpu.device().currentAllocatedSize();
        eprintln!(
            "present variant creation: cold={cold:?} warm={warm:?} pso=2 sampler=2 pass=1 \
             device_alloc_delta={} bytes (device-wide, parallel tests included)",
            allocated_after as i64 - allocated_before as i64
        );
    }

    #[test]
    fn unrelated_present_variant_does_not_change_rendered_bytes() {
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        // 4x2 source pixels, scaled to the 8x4 headless target with nearest
        // sampling so the expected output is exact.
        let source: Vec<u8> = (0..8u16)
            .flat_map(|i| {
                let v = (i * 20) as u8;
                [v, 255 - v, v / 2, 255]
            })
            .collect();
        let render = |presenter: &mut MetalPresenter| {
            let mut frame = presenter.acquire_frame().unwrap();
            frame
                .encode_present_rgba8_scaled(&source, 4, 2, UpscaleFilter::Nearest, None)
                .unwrap();
            let presented = frame.finish_and_wait().unwrap();
            unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 8, 4) }.unwrap()
        };

        let mut plain = gpu.new_headless_presenter(8, 4).unwrap();
        let plain_pixels = render(&mut plain);

        let mut prebuilt = gpu.new_headless_presenter(8, 4).unwrap();
        // Build the unrelated bilinear sampler before the nearest present.
        prebuilt
            .ensure_present_quad(PRESENT_PIXEL_FORMAT, UpscaleFilter::Bilinear, false)
            .unwrap();
        let prebuilt_pixels = render(&mut prebuilt);

        assert_eq!(
            plain_pixels, prebuilt_pixels,
            "creating an unrelated variant must not change the rendered bytes"
        );
    }

    #[test]
    fn present_library_reuses_the_hashed_cache() {
        use objc2_metal::MTLLibrary;
        let Ok(gpu) = NativeCompute::new() else {
            return;
        };
        let device = gpu.device();
        let options = compile_options().unwrap();
        // A source unique to this test keeps its cache entry out of every
        // other test's key space: no parallel test can compile, store or
        // replace it, so pointer identity below is not racy.
        let source = format!("{PRESENT_SHADER_SOURCE}\n// present-library cache identity probe");
        let cold_started = Instant::now();
        let first = compile_static_library(device, &source, &options).unwrap();
        let cold = cold_started.elapsed();
        let before = crate::archive::library_cache_stats();
        let warm_started = Instant::now();
        let second = compile_static_library(device, &source, &options).unwrap();
        let warm = warm_started.elapsed();
        let after = crate::archive::library_cache_stats();
        assert!(
            after.memory_hits > before.memory_hits,
            "the second creation must be a hashed in-memory cache hit"
        );
        assert_eq!(
            Retained::as_ptr(&first),
            Retained::as_ptr(&second),
            "the cache must hand back the same compiled library"
        );
        let names = first.functionNames();
        for entry in [
            "xenora_present_vertex",
            "xenora_present_fragment",
            "xenora_present_fragment_srgb",
        ] {
            assert!(
                names.iter().any(|name| name.to_string() == entry),
                "{entry} must exist in the shared library"
            );
            find_function(&first, entry).unwrap();
            find_function(&second, entry).unwrap();
        }
        eprintln!(
            "present library: cold={cold:?} warm={warm:?} shared_functions={}",
            names.len()
        );
    }

    #[test]
    fn is_srgb_pixel_format_matches_only_srgb_variants() {
        assert!(is_srgb_pixel_format(MTLPixelFormat::RGBA8Unorm_sRGB));
        assert!(is_srgb_pixel_format(MTLPixelFormat::BGRA8Unorm_sRGB));
        assert!(!is_srgb_pixel_format(MTLPixelFormat::RGBA8Unorm));
        assert!(!is_srgb_pixel_format(MTLPixelFormat::BGRA8Unorm));
        assert!(!is_srgb_pixel_format(MTLPixelFormat::RGBA16Float));
    }

    #[test]
    #[ignore = "requires native Metal on Apple Silicon"]
    fn layer_presenter_adopts_layer_managed_queue_residency_set_on_macos_26() {
        let gpu = NativeCompute::new().unwrap();
        let presenter = gpu.new_layer_presenter(8, 4).unwrap();
        let (major_version, ..) = macos_version();
        assert_eq!(
            presenter.queue_residency_set_active(),
            major_version >= LAYER_RESIDENCY_SET_MIN_MACOS_MAJOR,
            "layer-managed set attaches exactly on macOS 26+"
        );
        if major_version >= LAYER_RESIDENCY_SET_MIN_MACOS_MAJOR {
            assert!(
                matches!(
                    presenter.queue_residency_set,
                    QueueResidencySet::LayerManaged(_)
                ),
                "layer presenter must adopt (never own) the layer set"
            );
        }
        // Drop ends this presenter's residency claim (see its Drop);
        // the layer owns the set's contents and a later presenter
        // re-requests. Exercised here so the end path itself is run
        // against a real device when the ignored GPU test is enabled.
        drop(presenter);
    }

    #[test]
    fn previous_frame_hold_fast_path_when_already_signaled() {
        // Boundary included: signaled == waited is satisfied, and the
        // hold must not wait or consult the blocker at all.
        let waits_taken = std::cell::Cell::new(0_u64);
        hold_event_value_on_cpu(
            4,
            PREVIOUS_FRAME_MAX_SLICES,
            || 4,
            || waits_taken.set(waits_taken.get() + 1),
            || Err(MetalError::new("previous frame", "must not be consulted")),
        )
        .expect("signaled previous frame holds for zero slices");
        assert_eq!(waits_taken.get(), 0, "fast path must not wait at all");
    }

    #[test]
    fn previous_frame_hold_releases_when_producer_signals_within_budget() {
        // Simulation only: each slice stands for one real 10 ms poll,
        // and the producer signals after 42 slices (~420 ms), well
        // inside the hold budget, so acquisition proceeds.
        let signaled = std::cell::Cell::new(0_u64);
        let slices = std::cell::Cell::new(0_u64);
        hold_event_value_on_cpu(
            4,
            PREVIOUS_FRAME_MAX_SLICES,
            || signaled.get(),
            || {
                let elapsed = slices.get() + 1;
                slices.set(elapsed);
                if elapsed == 42 {
                    signaled.set(4);
                }
            },
            || Ok(()),
        )
        .expect("previous frame signaling within budget releases the CPU hold");
        assert_eq!(slices.get(), 42);
        assert_eq!(signaled.get(), 4);
    }

    #[test]
    fn previous_frame_hold_times_out_at_budget_instead_of_blocking_forever() {
        // A hung producer (never signals, never terminally fails, so
        // `check_blocker` stays silent) must exhaust exactly the slice
        // budget and fail the acquire — the acquiring thread is never
        // held without bound. Failing is safe: no command buffer or
        // GPU event wait exists yet, so the sequence is unconsumed and
        // the caller may retry once the producer lands, however long
        // that takes (past Metal's ~5 s GPU event-wait window alike).
        assert_eq!(PREVIOUS_FRAME_MAX_SLICES, 100);
        assert_eq!(PREVIOUS_FRAME_HOLD_TIMEOUT, PRESENT_WAIT_TIMEOUT);
        let slices = std::cell::Cell::new(0_u64);
        let checks = std::cell::Cell::new(0_u64);
        let error = hold_event_value_on_cpu(
            4,
            PREVIOUS_FRAME_MAX_SLICES,
            || 0,
            || slices.set(slices.get() + 1),
            || {
                checks.set(checks.get() + 1);
                Ok(())
            },
        )
        .expect_err("unsignaled previous frame must exhaust the hold budget");
        assert_eq!(error.operation, "presentation previous frame");
        assert!(
            error.to_string().contains("did not signal"),
            "expected budget timeout, got {error}"
        );
        assert_eq!(slices.get(), PREVIOUS_FRAME_MAX_SLICES);
        assert_eq!(checks.get(), PREVIOUS_FRAME_MAX_SLICES);
    }

    #[test]
    fn timed_pacing_duration_is_the_guest_33ms_constant_not_the_60hz_default() {
        // The opt-in 30 Hz timed present holds each drawable for the
        // guest's 33,333 µs, not Xenora's loader-side 16,667 µs default
        // frame interval.
        assert_eq!(
            (TIMED_PACING_30HZ_MIN_PRESENT_DURATION_SECS * 1_000_000_000.0).round() as u64,
            33_333_333
        );
    }

    /// Complete, finite temporal facts at a 1280x720 colour extent:
    /// the one shape `temporal_route` may engage on. Tests mutate
    /// copies of it per refusal case so each assertion names exactly
    /// the one missing precondition.
    fn complete_temporal_facts() -> TemporalInputFacts {
        TemporalInputFacts {
            has_depth: true,
            has_motion: true,
            depth_extent: (1280, 720),
            motion_extent: (1280, 720),
            jitter: [0.25, -0.5],
            motion_vector_scale: [1280.0, 720.0],
            exposure: Some(1.0),
        }
    }

    #[test]
    fn temporal_route_engages_only_for_complete_temporal_upscale_with_stage() {
        let input = (1280, 720);
        let output = (1920, 1080);
        let complete = Some(complete_temporal_facts());
        // The prepared state: complete inputs, temporal mode, stage
        // installed, strict upscale, no live resize.
        assert_eq!(
            temporal_route(MetalFxMode::Temporal, input, output, complete, true, false),
            TemporalRoute::Temporal
        );
        // One axis enlarged, the other equal, still engages (mirrors
        // the spatial route's shape rule).
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                (1280, 1080),
                complete,
                true,
                false
            ),
            TemporalRoute::Temporal
        );
        // No exposure hint is fine: None leaves policy to the stage.
        let mut no_exposure = complete_temporal_facts();
        no_exposure.exposure = None;
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(no_exposure),
                true,
                false
            ),
            TemporalRoute::Temporal
        );
    }

    #[test]
    fn temporal_route_falls_back_conventionally_for_every_incomplete_packet() {
        let input = (1280, 720);
        let output = (1920, 1080);
        let complete = complete_temporal_facts();
        // Mode gate: only Temporal engages, whatever the packet holds.
        for mode in [
            MetalFxMode::Off,
            MetalFxMode::Spatial,
            MetalFxMode::Interpolation,
        ] {
            assert_eq!(
                temporal_route(mode, input, output, Some(complete), true, false),
                TemporalRoute::Conventional,
                "mode {mode:?} must never engage temporal"
            );
        }
        // Explicitly disabled stage.
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(complete),
                false,
                false
            ),
            TemporalRoute::Conventional
        );
        // Live resize suppresses the stage, mirroring the spatial path.
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(complete),
                true,
                true
            ),
            TemporalRoute::Conventional
        );
        // Colour-only packet (the default every current caller sends).
        assert_eq!(
            temporal_route(MetalFxMode::Temporal, input, output, None, true, false),
            TemporalRoute::Conventional
        );
        // Missing either texture never engages and never fabricates:
        // motion without depth, and depth without motion, both refuse.
        let mut no_depth = complete;
        no_depth.has_depth = false;
        no_depth.depth_extent = (0, 0);
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(no_depth),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        let mut no_motion = complete;
        no_motion.has_motion = false;
        no_motion.motion_extent = (0, 0);
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(no_motion),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        // Depth/motion at the wrong extent (e.g. captured at display
        // size instead of render size) refuse rather than encode a
        // mismatched scaler.
        let mut wrong_depth = complete;
        wrong_depth.depth_extent = output;
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(wrong_depth),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        let mut wrong_motion = complete;
        wrong_motion.motion_extent = (640, 360);
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(wrong_motion),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
    }

    #[test]
    fn temporal_route_refuses_nonfinite_scalars_and_non_upscale_geometry() {
        let input = (1280, 720);
        let output = (1920, 1080);
        // Non-finite jitter, scale or exposure each refuse on their own.
        let mut bad_jitter = complete_temporal_facts();
        bad_jitter.jitter = [f32::NAN, 0.0];
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(bad_jitter),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        let mut bad_scale = complete_temporal_facts();
        bad_scale.motion_vector_scale = [1280.0, f32::INFINITY];
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(bad_scale),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        let mut bad_exposure = complete_temporal_facts();
        bad_exposure.exposure = Some(f32::NAN);
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                input,
                output,
                Some(bad_exposure),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
        for (motion_vector_scale, exposure) in [
            ([0.0, 1.0], None),
            ([1.0, -0.0], None),
            ([1.0, 1.0], Some(0.0)),
            ([1.0, 1.0], Some(-1.0)),
        ] {
            let facts = TemporalInputFacts {
                motion_vector_scale,
                exposure,
                ..complete_temporal_facts()
            };
            assert_eq!(
                temporal_route(
                    MetalFxMode::Temporal,
                    input,
                    output,
                    Some(facts),
                    true,
                    false
                ),
                TemporalRoute::Conventional
            );
        }
        // Equal extents, downscales (either axis), zero extents and
        // over-contract extents all stay conventional even with a
        // complete packet.
        let complete = Some(complete_temporal_facts());
        for (given_input, given_output) in [
            (input, input),
            (output, input),
            ((1280, 720), (1920, 360)),
            ((0, 720), output),
            (input, (0, 1080)),
            ((4097, 720), output),
            (input, (1920, 4097)),
        ] {
            assert_eq!(
                temporal_route(
                    MetalFxMode::Temporal,
                    given_input,
                    given_output,
                    complete,
                    true,
                    false
                ),
                TemporalRoute::Conventional,
                "{given_input:?} -> {given_output:?} must not engage temporal"
            );
        }
    }

    #[test]
    fn temporal_frame_inputs_default_is_the_color_only_packet() {
        // The default every current caller effectively sends: no
        // textures, zero scalars, incomplete for temporal, and the
        // route agrees (conventional) even in Temporal mode with a
        // stage installed.
        let inputs = TemporalFrameInputs::default();
        assert!(!inputs.is_complete());
        assert_eq!(inputs.jitter, [0.0, 0.0]);
        assert_eq!(inputs.motion_vector_scale, [0.0, 0.0]);
        assert_eq!(inputs.exposure, None);
        assert!(!inputs.reset);
        assert!(!inputs.depth_reversed);
        // The named constructor spells the same colour-only packet.
        let named = TemporalFrameInputs::color_only();
        assert!(!named.is_complete());
        assert_eq!(named.jitter, inputs.jitter);
        assert_eq!(named.motion_vector_scale, inputs.motion_vector_scale);
        assert_eq!(named.exposure, inputs.exposure);
        assert_eq!(named.reset, inputs.reset);
        assert_eq!(named.depth_reversed, inputs.depth_reversed);
        assert_eq!(
            temporal_route(
                MetalFxMode::Temporal,
                (1280, 720),
                (1920, 1080),
                Some(TemporalInputFacts::from_inputs(&inputs)),
                true,
                false
            ),
            TemporalRoute::Conventional
        );
    }

    #[test]
    fn previous_frame_hold_stops_when_producer_can_never_signal() {
        let slices = std::cell::Cell::new(0_u64);
        let checks = std::cell::Cell::new(0_u64);
        let error = hold_event_value_on_cpu(
            2,
            PREVIOUS_FRAME_MAX_SLICES,
            || 0,
            || slices.set(slices.get() + 1),
            || {
                let check = checks.get() + 1;
                checks.set(check);
                if check == 1 {
                    Ok(())
                } else {
                    Err(MetalError::new(
                        "presentation previous frame",
                        "producer failed",
                    ))
                }
            },
        )
        .expect_err("failed previous frame must stop the CPU hold");
        assert_eq!(error.operation, "presentation previous frame");
        assert_eq!(slices.get(), 1, "hold must not wait again after failure");
    }
}
