// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in parallel render encoding over `MTLParallelRenderCommandEncoder`.
//!
//! The prepared batch path can share a command buffer and render pass.
//! Independent passes can use [`coordinator`] for ordered submission.
//! With thousands of guest draws per in-world frame that serial encode
//! (plus per-draw commit/wait) is the CPU cost parallel encoding targets:
//! `MTLParallelRenderCommandEncoder` (macOS 10.11+, verified against the
//! SDK headers on this machine: `MTLParallelRenderCommandEncoder.h`
//! declares `renderCommandEncoder`, whose child "may be used to encode on
//! a different thread", and `MTLCommandBuffer.h` declares
//! `parallelRenderCommandEncoderWithDescriptor:`) lets one render pass be
//! encoded by several child encoders on several threads at once.
//!
//! This module is deliberately split in two:
//!
//! * A **pure planning core** ([`DrawSnapshot`], [`plan_parallel_encode`]):
//!   owned, self-contained per-draw state copies plus a deterministic
//!   segment planner with exact serial fallbacks. No Metal objects, fully
//!   unit-testable without a GPU.
//! * **Metal plumbing** ([`encode_parallel_segments`]): creates one
//!   parallel encoder and one child encoder per segment, runs each
//!   segment's encode closure on its own thread (each child encoder is
//!   ended by the helper, on the encoding thread, after its closure
//!   returns), then ends the parallel encoder. `objc2-metal`'s typed
//!   `MTLParallelRenderCommandEncoder` trait is not enabled in
//!   `crates/metal/Cargo.toml`, so creation goes through `msg_send!` with
//!   a `respondsToSelector:` guard — the same pattern as
//!   `uma.rs::allocate_with_logical`. The selector strings are the SDK's
//!   (`parallelRenderCommandEncoderWithDescriptor:`,
//!   `renderCommandEncoder`), not invented names.
//!
//! Metal 4 (macOS 26+) replaces `MTLParallelRenderCommandEncoder` with a
//! suspend/resume chain over *several* command buffers, each with its own
//! render encoder: Apple documents (`MTL4RenderEncoderOptions`) that the
//! first command buffer starts the pass with `suspending`, the last starts
//! it with `resuming`, every intermediate one with both, and that all of
//! them are committed together in submission order. [`EncodePlan::
//! metal4_segment_options`] expresses that arrangement for a plan and
//! [`metal4_options_chain_is_valid`] checks it. The Metal 4 encode plumbing
//! itself is not implemented here: it needs `MTL4CommandQueue`/
//! `MTL4CommandBuffer`/`MTL4CommandAllocator`, which this crate's
//! `objc2-metal` features do not enable, and the command queue is owned by
//! the prepared render path, not by this module.
//!
//! Correctness contract (why the gate defaults off):
//!
//! * One parallel encoder encodes **one** render pass. Every draw in a
//!   parallel group must therefore share one attachment set (same
//!   textures, extent, load/store actions, depth/stencil attachment) —
//!   the planner enforces this via `pass_key`, and the serial fallback
//!   handles any mixture.
//! * Draw order is preserved **inside** a segment by construction (one
//!   child encoder, sequential encode). Order **across** segments is
//!   Metal's to schedule; no SDK header text relied on here guarantees
//!   the GPU interleaving of child encoders. The planner therefore only
//!   parallelises draws the caller attests are order-insensitive
//!   (`order_sensitive == false`: no blending-order dependence, no
//!   read-after-write feedback into the target, no order-dependent
//!   clears). Anything else falls back serially with identical
//!   semantics. This has **not** been live-validated on an in-world
//!   draw-heavy scene; the env gate stays off until it is.
//! * State isolation: a parallel segment is replayed from
//!   [`DrawSnapshot`]s alone. The encode closure must re-set **all**
//!   per-draw state (pipeline, viewport, scissor, blend colour,
//!   depth/stencil state + reference, every buffer/texture/sampler
//!   binding) for **every** draw on its child encoder — child encoders
//!   start from fresh default state and nothing leaks between segments
//!   because no encoder state is ever shared or carried over.

use std::ffi::OsStr;
use std::ops::Range;

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::sel;
use objc2_foundation::NSObjectProtocol;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandEncoder, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
};

use crate::compute::MetalError;

pub mod coordinator;

/// Environment variable that opts in to parallel encoding. Only the exact
/// value `1` enables it; unset, empty, `0`, or any other value keeps the
/// serial path byte-for-byte.
pub const PARALLEL_ENCODE_ENV: &str = "XENORA_PARALLEL_ENCODE";

/// Minimum number of draws in one pass before parallel encoding is even
/// considered. Below this, one serial encoder's setup cost is cheaper
/// than spawning segment threads. Menu/splash-scale frames (single-digit
/// draws) therefore never parallelise.
pub const DEFAULT_PARALLEL_THRESHOLD: usize = 256;

/// Upper bound on segments (child encoders / encoding threads) per pass.
pub const MAX_PARALLEL_SEGMENTS: usize = 4;

/// Gate and thresholds for [`plan_parallel_encode`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParallelEncodeConfig {
    /// Master opt-in. `false` always yields the serial plan.
    pub enabled: bool,
    /// Minimum draw count for a parallel plan.
    pub threshold: usize,
    /// Maximum number of segments a parallel plan may use.
    pub max_segments: usize,
}

impl ParallelEncodeConfig {
    /// Serial-only configuration (the default everywhere).
    #[must_use]
    pub const fn serial() -> Self {
        Self {
            enabled: false,
            threshold: DEFAULT_PARALLEL_THRESHOLD,
            max_segments: MAX_PARALLEL_SEGMENTS,
        }
    }

    /// Environment configuration: enabled iff `XENORA_PARALLEL_ENCODE`
    /// is exactly `1`. Cached after the first read, matching the
    /// `XENORA_PROFILE_DRAWS` pattern in `prepared_impl.rs`.
    #[must_use]
    pub fn from_env() -> Self {
        static CACHED: std::sync::OnceLock<ParallelEncodeConfig> = std::sync::OnceLock::new();
        *CACHED
            .get_or_init(|| Self::from_env_value(std::env::var_os(PARALLEL_ENCODE_ENV).as_deref()))
    }

    /// Pure env-value mapping (the testable core of [`Self::from_env`]).
    #[must_use]
    pub fn from_env_value(value: Option<&OsStr>) -> Self {
        Self {
            enabled: value == Some(OsStr::new("1")),
            threshold: DEFAULT_PARALLEL_THRESHOLD,
            max_segments: MAX_PARALLEL_SEGMENTS,
        }
    }

    /// Enabled with explicit thresholds (tests and future call-site
    /// tuning; not wired to any other env var).
    #[must_use]
    pub const fn enabled_with(threshold: usize, max_segments: usize) -> Self {
        Self {
            enabled: true,
            threshold,
            max_segments,
        }
    }
}

/// One owned buffer binding in a [`DrawSnapshot`]: the slot plus a private
/// copy of the bytes. Owning the copy is the point — a snapshot must stay
/// valid and unchanged after the guest-side source slices are mutated,
/// freed, or handed to another draw, and must be movable to another
/// encoding thread.
#[derive(Clone, Debug, PartialEq)]
pub struct BufferBindingSnapshot {
    pub slot: u8,
    pub bytes: Vec<u8>,
}

impl BufferBindingSnapshot {
    /// Copy `bytes` for `slot` into an owned snapshot binding.
    #[must_use]
    pub fn capture(slot: u8, bytes: &[u8]) -> Self {
        Self {
            slot,
            bytes: bytes.to_vec(),
        }
    }
}

/// Shader stage a texture/sampler binding belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotStage {
    Vertex,
    Fragment,
}

/// One texture binding in a [`DrawSnapshot`]. `key` is the caller's stable
/// identity for the texture object (the pure layer never holds Metal
/// objects; the encode closure resolves keys to retained textures).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextureBindingSnapshot {
    pub stage: SnapshotStage,
    pub slot: u8,
    pub key: u64,
}

/// One sampler binding in a [`DrawSnapshot`]; see [`TextureBindingSnapshot`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SamplerBindingSnapshot {
    pub stage: SnapshotStage,
    pub slot: u8,
    pub key: u64,
}

/// The draw call itself, as owned scalar parameters. `index_buffer_key`
/// is the caller's identity for the index buffer object (resolved by the
/// encode closure); `index_type_size` is 2 (`UInt16`) or 4 (`UInt32`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrawKindSnapshot {
    Primitives {
        vertex_start: u32,
        vertex_count: u32,
        instance_count: u32,
        base_instance: u32,
    },
    Indexed {
        index_count: u32,
        index_type_size: u32,
        index_buffer_key: u64,
        index_buffer_offset: u64,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    },
}

/// Everything one draw needs to be re-encoded on *any* child encoder with
/// no reliance on state set by a previous draw. This mirrors the per-draw
/// state Xenora already carries today: the loader's `PhoenixV36ExecState`
/// (`crates/loader/src/graphics/handles.rs`: viewport, scissor,
/// blend_factor, stencil_reference, bound resources, topology) folded
/// into the prepared path's arguments (`prepared_impl.rs`: pipeline,
/// blend colour, depth/stencil state, vertex/fragment streams,
/// texture/sampler bindings, draw counts).
#[derive(Clone, Debug, PartialEq)]
pub struct DrawSnapshot {
    /// Global submission order of this draw. The planner requires the
    /// slice to be in strictly increasing `seq` order.
    pub seq: u64,
    /// Identity of the full attachment set for the draw's render pass
    /// (textures, extent, formats, load/store/clear, depth attachment).
    /// A parallel group is exactly the draws sharing one `pass_key`.
    pub pass_key: u64,
    /// Identity of the pipeline (e.g. `PreparedRenderPipeline::key_hash`).
    pub pipeline_key: u64,
    /// `MTLViewport` fields: originX, originY, width, height, znear, zfar.
    pub viewport: [f64; 6],
    /// `MTLScissorRect` (x, y, width, height); `None` leaves the fresh
    /// encoder's full-attachment default (what the serial prepared path
    /// does today — it never sets a scissor rect).
    pub scissor: Option<[u32; 4]>,
    /// Blend colour (`setBlendColorRed:green:blue:alpha:` input).
    pub blend_color: [f32; 4],
    /// Identity of the depth/stencil state for this draw, if any.
    pub depth_state_key: Option<u64>,
    /// Stencil reference value, if a stencil state is bound.
    pub stencil_reference: Option<u32>,
    /// Owned vertex-stage buffer bindings (slots + copied bytes).
    pub vertex_buffers: Vec<BufferBindingSnapshot>,
    /// Owned fragment-stage buffer bindings (slots + copied bytes).
    pub fragment_buffers: Vec<BufferBindingSnapshot>,
    /// Texture bindings by caller identity key.
    pub textures: Vec<TextureBindingSnapshot>,
    /// Sampler bindings by caller identity key.
    pub samplers: Vec<SamplerBindingSnapshot>,
    /// The draw call parameters.
    pub draw: DrawKindSnapshot,
    /// Caller attestation that moving this draw relative to other draws
    /// in **other segments** cannot change the result (no order-dependent
    /// blending, no feedback into the target being written, no
    /// order-dependent clear). Within a segment order is always
    /// preserved, so this only needs to be `false` when the caller has
    /// proven cross-segment reordering is unobservable. When in doubt,
    /// `true` — the planner falls back serially.
    pub order_sensitive: bool,
}

impl DrawSnapshot {
    /// Capture one draw's state, copying every buffer slice so later
    /// mutation of the sources cannot change the snapshot.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn capture(
        seq: u64,
        pass_key: u64,
        pipeline_key: u64,
        viewport: [f64; 6],
        scissor: Option<[u32; 4]>,
        blend_color: [f32; 4],
        depth_state_key: Option<u64>,
        stencil_reference: Option<u32>,
        vertex_buffers: &[(u8, &[u8])],
        fragment_buffers: &[(u8, &[u8])],
        textures: Vec<TextureBindingSnapshot>,
        samplers: Vec<SamplerBindingSnapshot>,
        draw: DrawKindSnapshot,
        order_sensitive: bool,
    ) -> Self {
        Self {
            seq,
            pass_key,
            pipeline_key,
            viewport,
            scissor,
            blend_color,
            depth_state_key,
            stencil_reference,
            vertex_buffers: vertex_buffers
                .iter()
                .map(|&(slot, bytes)| BufferBindingSnapshot::capture(slot, bytes))
                .collect(),
            fragment_buffers: fragment_buffers
                .iter()
                .map(|&(slot, bytes)| BufferBindingSnapshot::capture(slot, bytes))
                .collect(),
            textures,
            samplers,
            draw,
            order_sensitive,
        }
    }
}

/// Why a batch stayed on the serial path. Every reason produces exactly
/// the pre-existing serial encoding, so a refusal can never change the
/// rendered result — only the speed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialReason {
    /// Gate off (`XENORA_PARALLEL_ENCODE` not exactly `1`).
    Disabled,
    /// No draws at all.
    Empty,
    /// Fewer draws than the configured threshold.
    BelowThreshold,
    /// Draws do not all share one `pass_key` (one parallel encoder is one
    /// render pass with one attachment set).
    MixedPass,
    /// At least one draw is marked order-sensitive.
    OrderSensitive,
    /// `seq` values are not strictly increasing in slice order.
    OutOfOrder,
}

/// A contiguous `[start, end)` slice of the draw list, encoded by one
/// child encoder. Segments appear in submission order and partition the
/// whole batch (see [`segments_cover_in_order`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Segment {
    pub start: usize,
    pub end: usize,
}

impl Segment {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

/// The planner's decision for one batch of draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodePlan {
    /// Encode serially on one encoder, exactly as today.
    Serial { reason: SerialReason },
    /// Encode across these child-encoder segments of one parallel
    /// encoder. Segments are contiguous, in order, balanced (sizes
    /// differ by at most one), and cover the batch exactly.
    Parallel { segments: Vec<Segment> },
}

/// The subset of `MTL4RenderEncoderOptions` (macOS 26+) that one command
/// buffer of a stitched Metal 4 render pass needs.
///
/// Metal 4 encodes one render pass across several command buffers: the
/// first suspends the pass, the last resumes it, and every intermediate
/// command buffer does both. The booleans map one to one onto
/// `MTL4RenderEncoderOptionSuspending` and `MTL4RenderEncoderOptionResuming`
/// ([`Self::raw_value`] is the documented bit value).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Metal4EncoderOptions {
    /// `MTL4RenderEncoderOptionSuspending`: Metal may stitch this encoder's
    /// work with a later resuming encoder.
    pub suspending: bool,
    /// `MTL4RenderEncoderOptionResuming`: continues the work of an earlier
    /// suspending encoder.
    pub resuming: bool,
}

impl Metal4EncoderOptions {
    /// `MTL4RenderEncoderOptionNone`.
    pub const NONE: Self = Self {
        suspending: false,
        resuming: false,
    };
    /// `MTL4RenderEncoderOptionSuspending`: the first command buffer.
    pub const SUSPENDING: Self = Self {
        suspending: true,
        resuming: false,
    };
    /// `MTL4RenderEncoderOptionResuming`: the last command buffer.
    pub const RESUMING: Self = Self {
        suspending: false,
        resuming: true,
    };
    /// `Resuming | Suspending`: an intermediate command buffer.
    pub const RESUMING_AND_SUSPENDING: Self = Self {
        suspending: true,
        resuming: true,
    };

    /// The `MTL4RenderEncoderOptions` bit value (`suspending` is `1 << 0`,
    /// `resuming` is `1 << 1`).
    #[must_use]
    pub const fn raw_value(self) -> usize {
        (self.suspending as usize) | ((self.resuming as usize) << 1)
    }
}

impl EncodePlan {
    /// The Metal 4 suspend/resume options for each segment's command buffer,
    /// in submission order, or `None` when the plan is not a stitched pass.
    ///
    /// A serial plan has no chain, and a one-segment plan has nothing to
    /// stitch: Metal 4 requires at least a suspending first command buffer
    /// and a resuming last one.
    #[must_use]
    pub fn metal4_segment_options(&self) -> Option<Vec<Metal4EncoderOptions>> {
        let Self::Parallel { segments } = self else {
            return None;
        };
        if segments.len() < 2 {
            return None;
        }
        let last = segments.len() - 1;
        Some(
            (0..segments.len())
                .map(|index| match index {
                    0 => Metal4EncoderOptions::SUSPENDING,
                    index if index == last => Metal4EncoderOptions::RESUMING,
                    _ => Metal4EncoderOptions::RESUMING_AND_SUSPENDING,
                })
                .collect(),
        )
    }
}

/// True when `options` is one valid Metal 4 suspend/resume chain for a single
/// render pass: at least two command buffers, the first suspending, the last
/// resuming, every intermediate one both, and no command buffer resuming
/// before it has suspended.
#[must_use]
pub fn metal4_options_chain_is_valid(options: &[Metal4EncoderOptions]) -> bool {
    let Some((first, rest)) = options.split_first() else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return false;
    };
    *first == Metal4EncoderOptions::SUSPENDING
        && *last == Metal4EncoderOptions::RESUMING
        && middle
            .iter()
            .all(|options| *options == Metal4EncoderOptions::RESUMING_AND_SUSPENDING)
}

/// Decide serial vs. parallel encoding for one same-pass batch.
///
/// The gate and every eligibility check are evaluated before any segment
/// arithmetic, in this order: disabled, empty, below threshold,
/// order-sensitive, mixed pass, out-of-order sequence. A parallel plan
/// uses `min(max_segments, max(2, ceil(n / threshold)))` segments (never
/// more segments than draws); with `max_segments == 1` it degenerates to
/// one segment through the parallel encoder, which the caller may treat
/// as serial-equivalent.
#[must_use]
pub fn plan_parallel_encode(draws: &[DrawSnapshot], config: &ParallelEncodeConfig) -> EncodePlan {
    if !config.enabled {
        return EncodePlan::Serial {
            reason: SerialReason::Disabled,
        };
    }
    if draws.is_empty() {
        return EncodePlan::Serial {
            reason: SerialReason::Empty,
        };
    }
    let threshold = config.threshold.max(1);
    if draws.len() < threshold {
        return EncodePlan::Serial {
            reason: SerialReason::BelowThreshold,
        };
    }
    if draws.iter().any(|draw| draw.order_sensitive) {
        return EncodePlan::Serial {
            reason: SerialReason::OrderSensitive,
        };
    }
    let pass_key = draws[0].pass_key;
    if draws.iter().any(|draw| draw.pass_key != pass_key) {
        return EncodePlan::Serial {
            reason: SerialReason::MixedPass,
        };
    }
    if draws.windows(2).any(|pair| pair[1].seq <= pair[0].seq) {
        return EncodePlan::Serial {
            reason: SerialReason::OutOfOrder,
        };
    }
    // ceil(n / threshold), at least 2 when allowed, capped by max_segments
    // and by the draw count (segments must be non-empty).
    let by_threshold = draws.len().div_ceil(threshold);
    let count = by_threshold
        .max(2)
        .min(config.max_segments.max(1))
        .min(draws.len());
    let base = draws.len() / count;
    let remainder = draws.len() % count;
    let mut segments = Vec::with_capacity(count);
    let mut start = 0;
    for index in 0..count {
        let size = base + usize::from(index < remainder);
        segments.push(Segment {
            start,
            end: start + size,
        });
        start += size;
    }
    EncodePlan::Parallel { segments }
}

/// Verify that `segments` partition `0..len` contiguously, in order, with
/// no gaps, overlaps, empty segments, or reordering. Used by the tests
/// and available to callers that build plans by other means.
#[must_use]
pub fn segments_cover_in_order(segments: &[Segment], len: usize) -> bool {
    if segments.is_empty() {
        return len == 0;
    }
    let mut expected_start = 0;
    for segment in segments {
        if segment.start != expected_start || segment.end <= segment.start {
            return false;
        }
        expected_start = segment.end;
    }
    expected_start == len
}

/// Split `segment_count` segments across at most `max_workers` encoding
/// workers, returning one contiguous, non-empty index range per worker.
///
/// Runs are assigned in segment order, cover `0..segment_count` exactly,
/// and their sizes differ by at most one. Contiguity is what preserves
/// per-encoder ordering: each worker encodes its run front to back on one
/// thread, so a child encoder is still touched by exactly one thread and
/// segment `i` is never encoded after segment `j > i` on the same worker.
/// Different workers still run concurrently, exactly as separate segment
/// threads did before; only the thread count changes.
///
/// This is the spawn-cost lever for [`encode_parallel_segments`]: one
/// thread per worker instead of one per segment, so a pass creates at
/// most `min(segment_count, max_workers)` threads no matter how many
/// segments it has.
#[must_use]
pub fn plan_segment_workers(segment_count: usize, max_workers: usize) -> Vec<Range<usize>> {
    if segment_count == 0 {
        return Vec::new();
    }
    let workers = segment_count.min(max_workers.max(1));
    let base = segment_count / workers;
    let remainder = segment_count % workers;
    let mut chunks = Vec::with_capacity(workers);
    let mut start = 0;
    for index in 0..workers {
        let size = base + usize::from(index < remainder);
        chunks.push(start..start + size);
        start += size;
    }
    chunks
}

/// Wrapper that moves one child encoder reference to its encoding worker
/// thread.
///
/// SAFETY: `MTLParallelRenderCommandEncoder.h` documents that a child
/// encoder returned by `renderCommandEncoder` "may be used to encode on a
/// different thread", and this helper touches each child from exactly one
/// thread for the whole scope (one worker owns a contiguous run of child
/// encoders and visits them in order). The child object itself is only
/// referenced (never mutated through shared state) by that thread.
struct SendChild<'a>(&'a ProtocolObject<dyn MTLRenderCommandEncoder>);

impl SendChild<'_> {
    fn encoder(&self) -> &ProtocolObject<dyn MTLRenderCommandEncoder> {
        self.0
    }
}

// SAFETY: see the wrapper doc above — encoder confinement is by
// construction (one segment thread per child encoder), which is the
// usage the Metal API documents for parallel child encoders.
unsafe impl Send for SendChild<'_> {}

/// Encode `segments` of one render pass through a
/// `MTLParallelRenderCommandEncoder` on `command`.
///
/// Creates the parallel encoder from `pass`, creates one child encoder
/// per segment **in segment order**, then runs `encode_segment(segment,
/// child)` for each segment. Segments are distributed over at most
/// `min(segments, available cores)` worker threads by
/// [`plan_segment_workers`] (one contiguous run of segments per worker,
/// encoded front to back), or inline on the calling thread for a single
/// segment. Each child encoder is ended (on its encoding thread, after
/// the closure returns) before the parallel encoder is ended.
///
/// `encode_segment` owns all replay state for its segment: it must set
/// every piece of per-draw state on `child` for every draw (see the
/// module-level contract) and must **not** call `endEncoding` itself —
/// this helper ends each child exactly once, after the closure returns.
/// The caller must not commit `command` until this returns.
///
/// # Errors
///
/// Returns an error when `segments` is empty, the command buffer does
/// not respond to `parallelRenderCommandEncoderWithDescriptor:`, or the
/// parallel/child encoder creation returns nil. No fallback to a serial
/// encoder happens inside this function: callers that get an error here
/// have not encoded anything and must use the serial path explicitly
/// (there is no half-encoded command buffer to clean up beyond dropping
/// `command` uncommitted, which is inert).
pub fn encode_parallel_segments<F>(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
    pass: &MTLRenderPassDescriptor,
    segments: &[Segment],
    encode_segment: F,
) -> Result<(), MetalError>
where
    F: Fn(&Segment, &ProtocolObject<dyn MTLRenderCommandEncoder>) + Send + Sync,
{
    if segments.is_empty() {
        return Err(MetalError::new(
            "parallelEncode",
            "expected at least one segment",
        ));
    }
    if !segments_cover_in_order(segments, segments.last().map_or(0, |last| last.end)) {
        return Err(MetalError::new(
            "parallelEncode",
            "segments must partition the draw batch contiguously in order",
        ));
    }
    if !command.respondsToSelector(sel!(parallelRenderCommandEncoderWithDescriptor:)) {
        return Err(MetalError::new(
            "parallelEncode",
            "command buffer does not respond to parallelRenderCommandEncoderWithDescriptor:",
        ));
    }
    // SAFETY: the selector was verified above with respondsToSelector:;
    // the method returns an autoreleased (method family none) parallel
    // encoder for a valid pass descriptor, retained here for the scope.
    let parallel: Option<Retained<ProtocolObject<dyn MTLCommandEncoder>>> =
        unsafe { msg_send![command, parallelRenderCommandEncoderWithDescriptor: pass] };
    let parallel = parallel.ok_or_else(|| {
        MetalError::new(
            "parallelEncode",
            "parallelRenderCommandEncoderWithDescriptor: returned nil",
        )
    })?;
    if !parallel.respondsToSelector(sel!(renderCommandEncoder)) {
        parallel.endEncoding();
        return Err(MetalError::new(
            "parallelEncode",
            "parallel encoder does not respond to renderCommandEncoder",
        ));
    }
    // Create every child encoder up front, in segment order, before any
    // thread encodes: creation order is the only ordering lever the API
    // gives the caller, and the planner's segments are already ordered.
    let mut children: Vec<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> =
        Vec::with_capacity(segments.len());
    for _ in segments {
        // SAFETY: renderCommandEncoder is the documented child-encoder
        // factory on MTLParallelRenderCommandEncoder; the selector was
        // verified above. A nil result is refused, never encoded into.
        let child: Option<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> =
            unsafe { msg_send![&*parallel, renderCommandEncoder] };
        let Some(child) = child else {
            for created in &children {
                created.endEncoding();
            }
            parallel.endEncoding();
            return Err(MetalError::new(
                "parallelEncode",
                "renderCommandEncoder returned nil",
            ));
        };
        children.push(child);
    }

    if segments.len() == 1 {
        // Single segment: encode inline; identical semantics to a serial
        // encoder over the same pass, minus nothing.
        encode_segment(&segments[0], &children[0]);
        children[0].endEncoding();
    } else {
        // One thread per worker, not per segment: each worker encodes a
        // contiguous run of segments in order (see plan_segment_workers),
        // so the thread count is bounded by the cores available to this
        // process while every child encoder stays confined to one thread.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let workers = plan_segment_workers(segments.len(), cores.min(MAX_PARALLEL_SEGMENTS));
        std::thread::scope(|scope| {
            // The submitting thread owns the first range. Start the other
            // ranges first so their work overlaps the inline encode.
            let (caller, background) = workers.split_first().expect("nonempty segment plan");
            let mut handles = Vec::with_capacity(background.len());
            for worker in background {
                let worker_segments = &segments[worker.clone()];
                // Move the child encoders for this worker into the closure as
                // Send wrappers; the slice itself is not Send because the
                // retained protocol object is not Sync.
                let worker_children: Vec<SendChild<'_>> = children[worker.clone()]
                    .iter()
                    .map(|child| SendChild(child))
                    .collect();
                let encode_segment = &encode_segment;
                handles.push(scope.spawn(move || {
                    for (segment, child) in worker_segments.iter().zip(&worker_children) {
                        let encoder = child.encoder();
                        // Each encoding thread gets its own autoreleasepool
                        // per segment: temporaries the closure creates
                        // (buffers, retained objects) must not drain on the
                        // creating thread, and must be released before the
                        // next segment's encode starts on this worker.
                        autoreleasepool(|_| {
                            encode_segment(segment, encoder);
                            encoder.endEncoding();
                        });
                    }
                }));
            }
            for index in caller.clone() {
                autoreleasepool(|_| {
                    encode_segment(&segments[index], &children[index]);
                    children[index].endEncoding();
                });
            }
            for handle in handles {
                // Propagate an encode-closure panic instead of ending the
                // parallel encoder over half-encoded segments silently.
                if let Err(payload) = handle.join() {
                    std::panic::resume_unwind(payload);
                }
            }
        });
    }
    parallel.endEncoding();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(seq: u64) -> DrawSnapshot {
        DrawSnapshot::capture(
            seq,
            7,
            42,
            [0.0, 0.0, 640.0, 480.0, 0.0, 1.0],
            None,
            [1.0, 1.0, 1.0, 1.0],
            None,
            None,
            &[(0, &[1, 2, 3])],
            &[(0, &[9, 9])],
            vec![],
            vec![],
            DrawKindSnapshot::Primitives {
                vertex_start: 0,
                vertex_count: 3,
                instance_count: 1,
                base_instance: 0,
            },
            false,
        )
    }

    fn batch(n: usize) -> Vec<DrawSnapshot> {
        (0..n as u64).map(snapshot).collect()
    }

    #[test]
    fn env_gate_enables_only_on_exact_one() {
        assert!(ParallelEncodeConfig::from_env_value(Some(OsStr::new("1"))).enabled);
        for value in ["0", "true", "TRUE", "", " 1", "1 ", "01", "yes"] {
            assert!(
                !ParallelEncodeConfig::from_env_value(Some(OsStr::new(value))).enabled,
                "value {value:?} must stay serial"
            );
        }
        assert!(!ParallelEncodeConfig::from_env_value(None).enabled);
        let config = ParallelEncodeConfig::from_env_value(Some(OsStr::new("1")));
        assert_eq!(config.threshold, DEFAULT_PARALLEL_THRESHOLD);
        assert_eq!(config.threshold, 256);
        assert!(matches!(
            plan_parallel_encode(&batch(255), &config),
            EncodePlan::Serial {
                reason: SerialReason::BelowThreshold
            }
        ));
        assert!(matches!(
            plan_parallel_encode(&batch(256), &config),
            EncodePlan::Parallel { .. }
        ));
        assert_eq!(config.max_segments, MAX_PARALLEL_SEGMENTS);
    }

    #[test]
    fn serial_when_disabled_empty_or_below_threshold() {
        assert_eq!(
            plan_parallel_encode(&batch(1000), &ParallelEncodeConfig::serial()),
            EncodePlan::Serial {
                reason: SerialReason::Disabled
            }
        );
        let on = ParallelEncodeConfig::enabled_with(64, 8);
        assert_eq!(
            plan_parallel_encode(&[], &on),
            EncodePlan::Serial {
                reason: SerialReason::Empty
            }
        );
        assert_eq!(
            plan_parallel_encode(&batch(63), &on),
            EncodePlan::Serial {
                reason: SerialReason::BelowThreshold
            }
        );
        // Exactly at the threshold parallelises.
        assert!(matches!(
            plan_parallel_encode(&batch(64), &on),
            EncodePlan::Parallel { .. }
        ));
    }

    #[test]
    fn serial_on_mixed_pass_order_sensitive_or_out_of_order_seq() {
        let on = ParallelEncodeConfig::enabled_with(64, 8);

        let mut mixed = batch(128);
        mixed[64].pass_key = 8;
        assert_eq!(
            plan_parallel_encode(&mixed, &on),
            EncodePlan::Serial {
                reason: SerialReason::MixedPass
            }
        );

        let mut sensitive = batch(128);
        sensitive[100].order_sensitive = true;
        assert_eq!(
            plan_parallel_encode(&sensitive, &on),
            EncodePlan::Serial {
                reason: SerialReason::OrderSensitive
            }
        );

        let mut duplicate = batch(128);
        duplicate[10].seq = duplicate[9].seq;
        assert_eq!(
            plan_parallel_encode(&duplicate, &on),
            EncodePlan::Serial {
                reason: SerialReason::OutOfOrder
            }
        );

        let mut reversed = batch(128);
        reversed.reverse();
        assert_eq!(
            plan_parallel_encode(&reversed, &on),
            EncodePlan::Serial {
                reason: SerialReason::OutOfOrder
            }
        );
    }

    #[test]
    fn segments_are_balanced_contiguous_and_capped() {
        let on = ParallelEncodeConfig::enabled_with(64, 8);
        for n in [64usize, 65, 100, 128, 129, 1000, 10_000] {
            let draws = batch(n);
            let plan = plan_parallel_encode(&draws, &on);
            let EncodePlan::Parallel { segments } = plan else {
                panic!("n={n}: expected a parallel plan, got {plan:?}");
            };
            assert!(segments_cover_in_order(&segments, n), "n={n}: {segments:?}");
            assert!(segments.len() >= 2, "n={n}: want >=2 segments");
            assert!(segments.len() <= 8, "n={n}: want <=8 segments");
            let sizes: Vec<usize> = segments.iter().map(Segment::len).collect();
            let spread = sizes.iter().max().unwrap() - sizes.iter().min().unwrap();
            assert!(spread <= 1, "n={n}: unbalanced sizes {sizes:?}");
            // Segment-local order follows global seq order.
            for segment in &segments {
                let seqs: Vec<u64> = draws[segment.start..segment.end]
                    .iter()
                    .map(|draw| draw.seq)
                    .collect();
                assert!(
                    seqs.windows(2).all(|pair| pair[1] > pair[0]),
                    "n={n}: segment seq order broken"
                );
            }
        }
        // Exact shapes at the boundaries.
        let EncodePlan::Parallel { segments } = plan_parallel_encode(&batch(64), &on) else {
            panic!("expected parallel");
        };
        assert_eq!(
            segments,
            vec![
                Segment { start: 0, end: 32 },
                Segment { start: 32, end: 64 }
            ]
        );
        let EncodePlan::Parallel { segments } = plan_parallel_encode(&batch(1000), &on) else {
            panic!("expected parallel");
        };
        assert_eq!(segments.len(), 8);
        assert!(segments.iter().all(|segment| segment.len() == 125));
    }

    #[test]
    fn custom_thresholds_and_segment_caps_are_honoured() {
        // Threshold 1 with a 4-segment cap over 10 draws.
        let config = ParallelEncodeConfig::enabled_with(1, 4);
        let EncodePlan::Parallel { segments } = plan_parallel_encode(&batch(10), &config) else {
            panic!("expected parallel");
        };
        assert_eq!(segments.len(), 4);
        assert!(segments_cover_in_order(&segments, 10));

        // max_segments == 1 degenerates to a single segment.
        let config = ParallelEncodeConfig::enabled_with(64, 1);
        let EncodePlan::Parallel { segments } = plan_parallel_encode(&batch(500), &config) else {
            panic!("expected parallel");
        };
        assert_eq!(segments, vec![Segment { start: 0, end: 500 }]);

        // Threshold 0 is clamped to 1 rather than dividing by zero.
        let config = ParallelEncodeConfig::enabled_with(0, 8);
        assert!(matches!(
            plan_parallel_encode(&batch(3), &config),
            EncodePlan::Parallel { .. }
        ));
    }

    #[test]
    fn metal4_segment_options_form_one_suspend_resume_chain() {
        use Metal4EncoderOptions as Options;

        // A serial plan has no Metal 4 chain.
        let serial = plan_parallel_encode(&batch(1000), &ParallelEncodeConfig::serial());
        assert_eq!(serial.metal4_segment_options(), None);

        // One segment has nothing to stitch, even through a parallel plan.
        let one = ParallelEncodeConfig::enabled_with(64, 1);
        let single = plan_parallel_encode(&batch(500), &one);
        assert!(matches!(single, EncodePlan::Parallel { .. }));
        assert_eq!(single.metal4_segment_options(), None);

        // Two command buffers: suspend, then resume.
        let two = ParallelEncodeConfig::enabled_with(64, 2);
        let options = plan_parallel_encode(&batch(128), &two)
            .metal4_segment_options()
            .expect("two-segment chain");
        assert_eq!(options, vec![Options::SUSPENDING, Options::RESUMING]);
        assert!(metal4_options_chain_is_valid(&options));

        // Eight command buffers: first suspends, last resumes, all middle do
        // both, and the chain is as long as the segment list.
        let eight = ParallelEncodeConfig::enabled_with(64, 8);
        let plan = plan_parallel_encode(&batch(1000), &eight);
        let EncodePlan::Parallel { segments } = &plan else {
            panic!("expected parallel");
        };
        let options = plan.metal4_segment_options().expect("eight-segment chain");
        assert_eq!(options.len(), segments.len());
        assert_eq!(options[0], Options::SUSPENDING);
        assert_eq!(options[segments.len() - 1], Options::RESUMING);
        assert!(
            options[1..segments.len() - 1]
                .iter()
                .all(|options| *options == Options::RESUMING_AND_SUSPENDING)
        );
        assert!(metal4_options_chain_is_valid(&options));

        // The bit values are the documented MTL4RenderEncoderOptions ones.
        assert_eq!(Options::NONE.raw_value(), 0);
        assert_eq!(Options::SUSPENDING.raw_value(), 1);
        assert_eq!(Options::RESUMING.raw_value(), 2);
        assert_eq!(Options::RESUMING_AND_SUSPENDING.raw_value(), 3);
    }

    #[test]
    fn metal4_chain_validator_rejects_broken_arrangements() {
        use Metal4EncoderOptions as Options;
        assert!(!metal4_options_chain_is_valid(&[]));
        assert!(!metal4_options_chain_is_valid(&[Options::SUSPENDING]));
        assert!(!metal4_options_chain_is_valid(&[Options::RESUMING]));
        assert!(!metal4_options_chain_is_valid(&[
            Options::RESUMING,
            Options::SUSPENDING
        ]));
        assert!(!metal4_options_chain_is_valid(&[
            Options::SUSPENDING,
            Options::SUSPENDING
        ]));
        assert!(!metal4_options_chain_is_valid(&[
            Options::RESUMING,
            Options::RESUMING
        ]));
        assert!(!metal4_options_chain_is_valid(&[
            Options::SUSPENDING,
            Options::RESUMING,
            Options::RESUMING
        ]));
        // A second chain after a completed one is not one stitched pass.
        assert!(!metal4_options_chain_is_valid(&[
            Options::SUSPENDING,
            Options::RESUMING,
            Options::SUSPENDING,
            Options::RESUMING
        ]));
        assert!(metal4_options_chain_is_valid(&[
            Options::SUSPENDING,
            Options::RESUMING
        ]));
        assert!(metal4_options_chain_is_valid(&[
            Options::SUSPENDING,
            Options::RESUMING_AND_SUSPENDING,
            Options::RESUMING
        ]));
    }

    #[test]
    fn snapshot_copies_buffer_bytes_at_capture_time() {
        let mut source = vec![1u8, 2, 3, 4];
        let binding = BufferBindingSnapshot::capture(3, &source);
        source[0] = 99;
        assert_eq!(binding.slot, 3);
        assert_eq!(binding.bytes, vec![1, 2, 3, 4]);

        // The full capture path copies too: mutating the vertex source
        // after capture leaves the snapshot at the captured values.
        let mut vertex = vec![7u8, 8, 9];
        let snap = DrawSnapshot::capture(
            5,
            7,
            42,
            [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
            Some([1, 2, 3, 4]),
            [0.5, 0.25, 0.0, 1.0],
            Some(11),
            Some(3),
            &[(0, &vertex)],
            &[],
            vec![TextureBindingSnapshot {
                stage: SnapshotStage::Fragment,
                slot: 0,
                key: 77,
            }],
            vec![SamplerBindingSnapshot {
                stage: SnapshotStage::Vertex,
                slot: 1,
                key: 88,
            }],
            DrawKindSnapshot::Indexed {
                index_count: 36,
                index_type_size: 4,
                index_buffer_key: 55,
                index_buffer_offset: 8,
                instance_count: 2,
                base_vertex: -3,
                base_instance: 1,
            },
            true,
        );
        vertex[0] = 0;
        assert_eq!(snap.vertex_buffers[0].bytes, vec![7, 8, 9]);
        assert_eq!(snap.scissor, Some([1, 2, 3, 4]));
        assert_eq!(snap.blend_color, [0.5, 0.25, 0.0, 1.0]);
        assert_eq!(snap.depth_state_key, Some(11));
        assert_eq!(snap.stencil_reference, Some(3));
        assert_eq!(
            snap.textures[0],
            TextureBindingSnapshot {
                stage: SnapshotStage::Fragment,
                slot: 0,
                key: 77,
            }
        );
        assert_eq!(
            snap.draw,
            DrawKindSnapshot::Indexed {
                index_count: 36,
                index_type_size: 4,
                index_buffer_key: 55,
                index_buffer_offset: 8,
                instance_count: 2,
                base_vertex: -3,
                base_instance: 1,
            }
        );
        assert!(snap.order_sensitive);
    }

    #[test]
    fn planning_does_not_mutate_snapshots_and_state_stays_isolated() {
        let mut draws = batch(128);
        // Distinct per-draw state that must survive planning untouched:
        // replay relies on it, and the planner must never "optimise" it
        // into shared encoder state.
        draws[0].viewport = [0.0, 0.0, 320.0, 240.0, 0.0, 1.0];
        draws[1].viewport = [10.0, 20.0, 100.0, 50.0, 0.0, 1.0];
        draws[1].blend_color = [0.25, 0.5, 0.75, 1.0];
        draws[1].scissor = Some([5, 6, 70, 80]);
        draws[2].stencil_reference = Some(9);
        let before = draws.clone();
        let on = ParallelEncodeConfig::enabled_with(64, 8);
        let plan = plan_parallel_encode(&draws, &on);
        assert!(matches!(plan, EncodePlan::Parallel { .. }));
        assert_eq!(draws, before);
        assert_ne!(draws[0].viewport, draws[1].viewport);
        assert_ne!(draws[0].blend_color, draws[1].blend_color);
        assert_eq!(draws[0].scissor, None);
        assert_eq!(draws[1].scissor, Some([5, 6, 70, 80]));
        // Unequal snapshots stay unequal: no field is silently normalised.
        let mut altered = draws[0].clone();
        altered.vertex_buffers[0].bytes[0] = 42;
        assert_ne!(altered, draws[0]);
    }

    #[test]
    fn cover_verifier_rejects_gaps_overlaps_and_reordering() {
        assert!(segments_cover_in_order(&[], 0));
        assert!(!segments_cover_in_order(&[], 3));
        assert!(segments_cover_in_order(
            &[Segment { start: 0, end: 2 }, Segment { start: 2, end: 5 }],
            5
        ));
        // Gap.
        assert!(!segments_cover_in_order(
            &[Segment { start: 0, end: 2 }, Segment { start: 3, end: 5 }],
            5
        ));
        // Overlap.
        assert!(!segments_cover_in_order(
            &[Segment { start: 0, end: 3 }, Segment { start: 2, end: 5 }],
            5
        ));
        // Reordered.
        assert!(!segments_cover_in_order(
            &[Segment { start: 2, end: 5 }, Segment { start: 0, end: 2 }],
            5
        ));
        // Empty segment and short coverage.
        assert!(!segments_cover_in_order(
            &[Segment { start: 0, end: 0 }, Segment { start: 0, end: 5 }],
            5
        ));
        assert!(!segments_cover_in_order(&[Segment { start: 0, end: 4 }], 5));
    }

    #[test]
    fn worker_plan_is_bounded_ordered_and_balanced() {
        for n in 1..=32usize {
            for max in 1..=8usize {
                let workers = plan_segment_workers(n, max);
                // At most N workers, and never more workers than segments.
                assert!(
                    workers.len() <= max.min(n),
                    "n={n} max={max}: too many workers {workers:?}"
                );
                assert_eq!(workers.len(), max.min(n), "n={n} max={max}: {workers:?}");
                // Exact cover in segment order: every segment is encoded
                // once, and no worker's run starts before the previous
                // worker's run ended.
                let mut expected = 0;
                for worker in &workers {
                    assert!(!worker.is_empty(), "n={n} max={max}: empty run");
                    assert_eq!(worker.start, expected, "n={n} max={max}: {workers:?}");
                    expected = worker.end;
                }
                assert_eq!(expected, n, "n={n} max={max}: incomplete cover");
                // Balanced run sizes.
                let sizes: Vec<usize> = workers
                    .iter()
                    .map(|worker| worker.end - worker.start)
                    .collect();
                let spread = sizes.iter().max().unwrap() - sizes.iter().min().unwrap();
                assert!(spread <= 1, "n={n} max={max}: unbalanced {sizes:?}");
                // Per encoder (worker), segment order is preserved: each
                // run is contiguous and strictly increasing.
                for worker in &workers {
                    let indices: Vec<usize> = worker.clone().collect();
                    assert!(
                        indices.windows(2).all(|pair| pair[1] == pair[0] + 1),
                        "n={n} max={max}: order broken in {worker:?}"
                    );
                }
            }
        }
        // No segments, no workers.
        assert!(plan_segment_workers(0, 8).is_empty());
        // A zero worker budget still makes progress with one worker.
        assert_eq!(plan_segment_workers(3, 0), vec![0..3]);
        // One segment stays on one worker even with many cores.
        assert_eq!(plan_segment_workers(1, 8), vec![0..1]);
        // Eight segments on four cores: two ordered segments per worker.
        assert_eq!(plan_segment_workers(8, 4), vec![0..2, 2..4, 4..6, 6..8]);
    }
}
