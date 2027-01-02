use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::c_void;
use std::fmt;
use std::mem::size_of_val;
use std::ptr::{NonNull, copy_nonoverlapping};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Instant;

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_foundation::NSString;
use objc2_metal::{
    MTL4Compiler, MTL4CompilerDescriptor, MTL4PipelineDataSetSerializer,
    MTL4PipelineDataSetSerializerConfiguration, MTL4PipelineDataSetSerializerDescriptor,
    MTLBarrierScope, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLCompileOptions, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLDispatchType, MTLFunction, MTLGPUFamily,
    MTLLibrary, MTLMathFloatingPointFunctions, MTLMathMode, MTLOrigin, MTLPixelFormat, MTLRegion,
    MTLResidencySet, MTLResourceOptions, MTLSamplerState, MTLShaderValidation, MTLSharedEvent,
    MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_texture::{
    AddressMode, Bc1Upload, BcAlphaFormat, BcAlphaUpload, BcChannelFormat, BcChannelUpload,
    BptcFormat, BptcUpload, FilterMode, TiledBc1,
};

#[path = "graphics_pass.rs"]
mod graphics_pass;
#[path = "render.rs"]
mod render;

pub use graphics_pass::{
    ConstantBufferBinding, GraphicsColorFormat, GraphicsColorTarget, GraphicsPass,
    GraphicsPassDraw, GraphicsPassOutput,
};
pub use render::{
    BlendDraw, BlendFactor, BlendOperation, BlendPass, BlendState, ColorWriteMask, DepthCompare,
    DepthDraw, DepthFill, DepthOutput, DepthPass, DepthState, IndexBuffer, IndexedDraw,
    IndexedPass, MetalBufferStream, MetalRenderFence, MetalResourceStage, MetalSamplerBinding,
    MetalTextureBinding, PhoenixV366DepthDraw, PreparedBatchDraw, PreparedBlendAttachment,
    PreparedColorAttachment, PreparedDepthFormat, PreparedPipelineDesc, PreparedRenderPipeline,
    PreparedRenderTargetFormat, RetainedDrawQueue,
};

const MAX_THREADS_PER_GROUP: usize = 64;
const MAX_GROUPS: usize = 64;
const MAX_GRID_WORDS: usize = MAX_GROUPS * MAX_THREADS_PER_GROUP;
/// Largest texel count for a BC texture bound for fragment sampling.
///
/// Sampling binds the texture to a fragment stage; it is not a compute
/// dispatch, so the per-texel compute-word grid cap ([`MAX_GRID_WORDS`],
/// 4096 texels = 64x64) does not apply. This bound only keeps extents
/// overflow-safe and allocation-sane for sampled-render paths; the
/// compute-readback paths keep using [`MAX_GRID_WORDS`].
const MAX_SAMPLED_BC_DIMENSION: usize = 16384;
const MAX_SAMPLED_BC_TEXELS: usize = MAX_SAMPLED_BC_DIMENSION * MAX_SAMPLED_BC_DIMENSION;
const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_IN_FLIGHT: usize = 16;
/// Upper bound on dispatches packed into one command buffer.
const MAX_BATCH_COMMANDS: usize = 8;
/// Upper bound on cached compute pipelines.
///
/// Sized for a frame's pipeline set, not a handful of kernels: a title
/// frame can touch well over a hundred distinct compute pipelines (culling,
/// skinning, particles, post-processing and their variants), and every
/// distinct pipeline beyond this bound is evicted and rebuilt on the next
/// frame. The previous bound of 16 was smaller than a single frame's set,
/// so it thrashed. 256 matches the render-side pipeline bound in
/// `frame.rs`; each entry retains one `MTLComputePipelineState` plus its
/// key text, and key text stays bounded by the per-entry 64 KiB source
/// validation and the insert-time budget check.
const MAX_CACHED_PIPELINES: usize = 256;
/// Upper bound on memoized compiled libraries. Insertion stops at this bound
/// (no eviction): later distinct sources compile uncached instead of
/// displacing entries already held for this device.
const MAX_CACHED_LIBRARIES: usize = 256;
/// Upper bound on the total MSL bytes retained in library cache keys.
/// Validated sources are at most 64 KiB, so 256 entries already bound
/// key text to 16 MiB; this budget makes the byte bound explicit and
/// also covers any caller that reaches `compile_library` unvalidated.
const MAX_CACHED_LIBRARY_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_POOLED_BUFFERS: usize = MAX_IN_FLIGHT * 2;
const MAX_POOLED_BUFFER_BYTES: usize = 1024 * 1024;

type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;
type SharedBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;

struct CachedPipeline {
    source: Box<str>,
    entry: Box<str>,
    shader_validation: bool,
    /// Maximum threadgroup width for this pipeline, captured once when the
    /// pipeline is built. The device and pipeline limits cannot change for
    /// an immutable pipeline object, so a dispatch reuses this instead of
    /// querying the device and pipeline again.
    group_width_limit: usize,
    pipeline: ComputePipeline,
}

type CachedLibrary = Retained<ProtocolObject<dyn MTLLibrary>>;

/// Identity of a memoized compiled library: the full MSL source (never a
/// hash alone) plus the compile-option state that `compile_options` sets.
/// That factory is the sole source of `MTLCompileOptions` in this crate and
/// sets only math mode (`Safe`) and math floating-point functions
/// (`Precise`), leaving every other field at its `new()` default, so these
/// two read-back values plus the source are the complete varying input.
/// `MTL_SHADER_VALIDATION` is pipeline/archive state, not a library compile
/// option, and is deliberately excluded: downstream pipeline creation and
/// its own cache key already account for it.
#[derive(PartialEq, Eq, Hash)]
struct LibraryCacheKey {
    source: Box<str>,
    math_mode: MTLMathMode,
    math_floating_point_functions: MTLMathFloatingPointFunctions,
}

struct IdleBuffer {
    byte_len: usize,
    buffer: SharedBuffer,
}

// SAFETY: Idle buffers are owned by a mutex, never accessed by an in-flight
// command, and copied only while that mutex is held. Retain/release and shared
// contents access may occur on the thread that next checks the buffer out.
unsafe impl Send for IdleBuffer {}
unsafe impl Sync for IdleBuffer {}

#[derive(Default)]
struct BufferPool {
    idle: Vec<IdleBuffer>,
    idle_bytes: usize,
    allocations: usize,
}

impl BufferPool {
    fn acquire(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        words: &[u32],
    ) -> Result<SharedBuffer, MetalError> {
        let byte_len = size_of_val(words);
        if let Some(index) = self.idle.iter().position(|idle| idle.byte_len == byte_len) {
            let idle = self.idle.swap_remove(index);
            self.idle_bytes -= idle.byte_len;
            // SAFETY: This shared buffer is idle and has exactly byte_len bytes.
            // The source slice is initialized and disjoint from Metal storage.
            unsafe {
                copy_nonoverlapping(
                    words.as_ptr().cast::<u8>(),
                    idle.buffer.contents().cast::<u8>().as_ptr(),
                    byte_len,
                );
            }
            return Ok(idle.buffer);
        }

        let bytes = NonNull::from(words).cast::<c_void>();
        // SAFETY: Metal reads exactly byte_len bytes from the live, initialized
        // slice and makes its own copy within this call.
        let buffer = unsafe {
            device
                .newBufferWithBytes_length_options(
                    bytes,
                    byte_len,
                    MTLResourceOptions::StorageModeShared,
                )
                .ok_or_else(|| {
                    MetalError::new("newBufferWithBytes", "shared buffer allocation failed")
                })?
        };
        self.allocations += 1;
        Ok(buffer)
    }

    /// Acquire an exact-size shared buffer whose words are all `fill`.
    ///
    /// On a miss this allocates with `newBufferWithLength_options` and fills
    /// the shared storage directly, so a poisoned or zeroed output buffer
    /// costs one write pass instead of building a host vector, copying it
    /// into Metal with `newBufferWithBytes_length_options`, and discarding
    /// the host copy. Exact-size matching (including the miss counter) is
    /// deliberately the same policy as [`Self::acquire`].
    fn acquire_filled(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        byte_len: usize,
        fill: u32,
    ) -> Result<SharedBuffer, MetalError> {
        debug_assert!(byte_len.is_multiple_of(size_of::<u32>()));
        let buffer =
            if let Some(index) = self.idle.iter().position(|idle| idle.byte_len == byte_len) {
                let idle = self.idle.swap_remove(index);
                self.idle_bytes -= idle.byte_len;
                idle.buffer
            } else {
                // SAFETY of the fill below does not depend on the source: a fresh
                // shared buffer is uninitialized and exclusively ours.
                let buffer = device
                    .newBufferWithLength_options(byte_len, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| {
                        MetalError::new("newBufferWithLength", "shared buffer allocation failed")
                    })?;
                self.allocations += 1;
                buffer
            };
        // SAFETY: The buffer is live, holds exactly byte_len bytes, and is
        // either idle (no command references it) or freshly allocated. The
        // slice covers its whole contents and u32 accepts every bit pattern.
        unsafe {
            let words = std::slice::from_raw_parts_mut(
                buffer.contents().cast::<u32>().as_ptr(),
                byte_len / size_of::<u32>(),
            );
            words.fill(fill);
        }
        Ok(buffer)
    }

    fn release(&mut self, buffer: SharedBuffer) {
        let byte_len = buffer.length();
        if self.idle.len() >= MAX_POOLED_BUFFERS
            || byte_len > MAX_POOLED_BUFFER_BYTES.saturating_sub(self.idle_bytes)
        {
            return;
        }
        self.idle_bytes += byte_len;
        self.idle.push(IdleBuffer { byte_len, buffer });
    }
}

const BC_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_bc(texture2d<float, access::read> image [[texture(0)]],
                    device uint *output [[buffer(1)]],
                    uint index [[thread_position_in_grid]]) {
    uint width = image.get_width();
    uint4 channels = uint4(round(image.read(uint2(index % width, index / width)) * 255.0f));
    output[index] = channels.r | (channels.g << 8u) | (channels.b << 16u) | (channels.a << 24u);
}
";

// Signed formats return -1.0..=1.0; each byte holds the channel times 127.
const BC_SNORM_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_bc_snorm(texture2d<float, access::read> image [[texture(0)]],
                          device uint *output [[buffer(1)]],
                          uint index [[thread_position_in_grid]]) {
    uint width = image.get_width();
    float4 texel = clamp(image.read(uint2(index % width, index / width)), -1.0f, 1.0f);
    uint4 bytes = uint4(int4(round(texel * 127.0f))) & 0xffu;
    output[index] = bytes.r | (bytes.g << 8u) | (bytes.b << 16u) | (bytes.a << 24u);
}
";

// BC6H decodes to half floats. Each texel returns its four channels as
// binary32 bit patterns, so a value between two half floats stays visible
// instead of being rounded to one of them.
const BC_FLOAT_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_bc_float(texture2d<float, access::read> image [[texture(0)]],
                          device uint *output [[buffer(1)]],
                          uint index [[thread_position_in_grid]]) {
    uint width = image.get_width();
    uint texel = index / 4u;
    float4 value = image.read(uint2(texel % width, texel / width));
    output[index] = as_type<uint>(value[index % 4u]);
}
";

/// Output words of each BC6H texel from [`NativeCompute::read_bptc_upload`].
const BC_FLOAT_WORDS: usize = 4;

enum ComputeInput<'a> {
    Words(&'a [u32]),
    /// Word input whose output buffer implements a zero-initialized memory contract.
    WordsZeroed(&'a [u32]),
    /// Flat-memory contract input: the output aperture is four times the
    /// dispatch width and starts zeroed, matching the CPU references.
    FlatWords(&'a [u32]),
    Texture(&'a ProtocolObject<dyn MTLTexture>, usize),
    SampledTexture {
        texture: &'a ProtocolObject<dyn MTLTexture>,
        sampler: &'a ProtocolObject<dyn MTLSamplerState>,
        coords: &'a [u32],
    },
    /// A translated gfx1030 kernel that typed-reads a bound texture: input
    /// words go to `[[buffer(0)]]`, output to `[[buffer(1)]]`, and the texture
    /// to `[[texture(0)]]`. There is no sampler or fault word.
    WordsImage {
        words: &'a [u32],
        texture: &'a ProtocolObject<dyn MTLTexture>,
    },
    /// A translated gfx1030 kernel that typed-writes a bound texture and uses
    /// the one-word typed-store fault flag at `[[buffer(2)]]`.
    WordsImageStore {
        words: &'a [u32],
        texture: &'a ProtocolObject<dyn MTLTexture>,
        fault: &'a ProtocolObject<dyn MTLBuffer>,
    },
    /// A translated gfx1030 kernel that samples a bound texture: the input
    /// words go to `[[buffer(0)]]`, output to `[[buffer(1)]]`, and the texture
    /// and sampler to `[[texture(0)]]` and `[[sampler(0)]]`, and the one-word
    /// sample-domain fault flag to `[[buffer(2)]]`.
    WordsSampled {
        words: &'a [u32],
        texture: &'a ProtocolObject<dyn MTLTexture>,
        sampler: &'a ProtocolObject<dyn MTLSamplerState>,
        fault: &'a ProtocolObject<dyn MTLBuffer>,
    },
}

impl ComputeInput<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Words(words) | Self::WordsZeroed(words) | Self::FlatWords(words) => words.len(),
            Self::Texture(_, pixels) => *pixels,
            Self::SampledTexture { coords, .. } => coords.len() / 2,
            Self::WordsImage { words, .. }
            | Self::WordsImageStore { words, .. }
            | Self::WordsSampled { words, .. } => words.len(),
        }
    }
}

/// Host-provided backing bytes for one synthetic guest resource.
pub struct GuestBuffer<'a> {
    pub format: u32,
    pub bytes: &'a [u8],
}

impl GuestBuffer<'_> {
    /// The synthetic ABI's format identifier for little-endian 32-bit words.
    pub const U32_LE: u32 = 1;
}

/// The synthetic guest's selection of an input range from a resource table.
#[derive(Debug, Clone, Copy)]
pub struct GuestBufferView {
    /// Zero-based index in the supplied resource table.
    pub handle: usize,
    /// Input slot in the fixture ABI. Only slot zero accepts guest data.
    pub binding: u32,
    pub byte_offset: usize,
    pub byte_len: usize,
}

/// Failure at a named operation in the native Metal backend.
#[derive(Debug)]
pub struct MetalError {
    pub operation: &'static str,
    pub detail: String,
}

impl MetalError {
    /// Operation name of the error returned when the device lacks BC texture
    /// compression, which is a hardware capability, not an implementation fault.
    pub const BC_UNAVAILABLE: &'static str = "supportsBCTextureCompression";

    /// Operation name when the Metal device or runtime lacks placement heaps or
    /// `MTLResidencySet` support.
    pub const RESIDENCY_UNAVAILABLE: &'static str = "residencySetUnsupported";

    /// Whether the device lacks a required capability, as opposed to a failure
    /// in Xenora's validation or Metal execution.
    #[must_use]
    pub fn is_capability_unavailable(&self) -> bool {
        matches!(
            self.operation,
            Self::BC_UNAVAILABLE | Self::RESIDENCY_UNAVAILABLE
        )
    }

    pub(crate) fn new(operation: &'static str, detail: impl Into<String>) -> Self {
        Self {
            operation,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for MetalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.operation, self.detail)
    }
}

impl std::error::Error for MetalError {}

/// One compiled-and-dispatched kernel with its measured stage timings.
///
/// Durations come from monotonic host clocks for the compiler stages and from
/// the command buffer's GPU start and end timestamps for `gpu_seconds`. They
/// measure a single submission and are not a benchmark distribution.
#[derive(Debug, Clone)]
pub struct RunProfile {
    /// Host library compilation time, or zero when reusing a compute pipeline.
    pub library_seconds: f64,
    /// Host pipeline creation time, or zero when reusing a compute pipeline.
    pub pipeline_seconds: f64,
    pub gpu_seconds: f64,
    /// Host seconds from committing the command buffer to the GPU starting it.
    /// Zero unless `XENORA_GPU_IDLE_PROFILE=1` and Metal published a start
    /// timestamp; the commit instant is sampled on the same mach host clock as
    /// `GPUStartTime`, never from an `Instant`.
    pub gpu_start_delay_seconds: f64,
    /// Host wall time from the start of setup until wait observes completion.
    pub host_seconds: f64,
    /// Host time to acquire and initialize the input and output shared buffers,
    /// including any new Metal allocations.
    pub alloc_seconds: f64,
    /// Host time to create the command buffer and encode the dispatch.
    pub encode_seconds: f64,
    /// Host time spent in `commit`.
    pub commit_seconds: f64,
    /// Host time spent in `waitUntilCompleted`.
    pub wait_seconds: f64,
    /// Host time to copy the output words back; not part of `host_seconds`.
    pub readback_seconds: f64,
    pub output: Vec<u32>,
}

/// Internal view of one `(source, entry, input, output_slot)` batch tuple.
struct BatchCommandSpec<'a> {
    source: &'a str,
    entry: &'a str,
    input: &'a [u32],
    output_slot: usize,
}

/// Host-side record of prepared pipelines actually drawn from, appended to
/// `path` one `drawn <hash>` line per newly seen pipeline. `seen` is kept
/// in memory even when a file append fails so callers can still diff drawn
/// hashes against the prepared-pipeline cache at shutdown; `warned`
/// latches the one-time append-failure log.
struct DrawnManifest {
    file: std::fs::File,
    path: std::path::PathBuf,
    seen: BTreeSet<u64>,
    warned: bool,
}

/// A native Metal device and its command queue for the fixture ABI.
pub struct NativeCompute {
    graphics_air_verified: std::sync::OnceLock<Result<(), MetalError>>,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    submissions: Mutex<SubmissionTable>,
    // Idle shared buffers are recycled only after their command reaches a terminal state.
    buffer_pool: Mutex<BufferPool>,
    // Least recently used first, bounded by MAX_CACHED_PIPELINES. Lookups
    // compare a stored content id before the full MSL text (see
    // `ContentIdLru`). In-flight submissions retain their own reference.
    compute_pipelines: Mutex<ContentIdLru<CachedPipeline>>,
    // Prepared native render pipelines keyed by shader + attachment + blend + sample state.
    render_pipelines: Mutex<HashMap<render::PreparedPipelineKey, Arc<PreparedRenderPipeline>>>,
    // Prepared-pipeline cache counters (see `prepared_pipeline_cache_stats`
    // in render_parts/prepared_prepare.rs): fast-path hits, build-path
    // misses, and entries evicted at the bound. Cumulative for the life of
    // this device context; clearing the cache does not reset them.
    prepared_cache_hits: AtomicUsize,
    prepared_cache_misses: AtomicUsize,
    prepared_cache_evictions: AtomicUsize,
    // Bounded depth-stencil state cache keyed by (depth state, stencil
    // words); the plain no-stencil path keys on `[0; 7]`. See
    // `cached_depth_state` in render_parts/depth.rs.
    depth_stencil_states: Mutex<
        HashMap<
            (render::DepthState, [u32; 7]),
            Retained<ProtocolObject<dyn objc2_metal::MTLDepthStencilState>>,
        >,
    >,
    // Bounded sampler cache keyed by canonical sampler state; see
    // `cached_sampler` in render_parts/depth.rs.
    cached_samplers: crate::resources::MetalSamplerCache,
    // Compiled libraries keyed by full MSL + compile-option state, so identical
    // MSL under different pipeline-state permutations is compiled once per
    // device. Bounded by MAX_CACHED_LIBRARIES; insertion stops there.
    libraries: Mutex<HashMap<LibraryCacheKey, CachedLibrary>>,
    // Singleflight registries (see `singleflight` in `core_dispatch`): one
    // in-flight compile per key per device context. Entries exist only while
    // a leader compiles; the caches above are the persistent stores. The
    // registry locks are held only to register/join and to remove the entry,
    // never across compilation or while waiting.
    library_in_flight: Mutex<HashMap<LibraryCacheKey, Arc<SingleflightSlot<CachedLibrary>>>>,
    compute_pipeline_in_flight: Mutex<
        HashMap<ComputePipelineKey, Arc<SingleflightSlot<(ComputePipeline, usize, f64, f64)>>>,
    >,
    render_pipeline_in_flight: Mutex<
        HashMap<render::PreparedPipelineKey, Arc<SingleflightSlot<Arc<PreparedRenderPipeline>>>>,
    >,
    // Compute builds snapshot one selected shard, search outside the list
    // lock and recheck its identity before harvest and autosave.
    binary_archives: Mutex<Vec<crate::archive::PipelineBinaryArchive>>,
    // Save path per attached shard (attach order), set only by
    // `attach_binary_archives_from_paths` and empty otherwise. Parallel to
    // `binary_archives`; read briefly (cloned, then dropped) by autosave,
    // which is always called with the `binary_archives` guard held, so the
    // lock order is binary_archives -> save_paths everywhere.
    binary_archive_save_paths: Mutex<Vec<std::path::PathBuf>>,
    // Per shard, the `recorded_functions` count at its last successful save
    // (0 for a fresh attach); autosave triggers once a shard gains
    // `ARCHIVE_AUTOSAVE_EVERY_ADDS` functions beyond this baseline. After a
    // successful save the attached shard is replaced by a reopened copy
    // (see `replace_archive_after_save`), whose counter restarts at 0, so
    // the baseline resets to 0 at that point.
    binary_archive_saved_counts: Mutex<Vec<u64>>,
    // Per shard, whether its last autosave failed; a failed shard stops
    // retrying until the next attach (serialize failures are expensive
    // and usually deterministic, e.g. a shard holding a pipeline kind the
    // archiver rejects). Finish-time saves still attempt every shard.
    binary_archive_save_failed: Mutex<Vec<bool>>,
    // Per shard, cumulative telemetry of archive objects already replaced
    // after a save (see `replace_archive_after_save`). The replacement's
    // own counters restart at 0; `binary_archive_stats` and
    // `binary_archives_stats` add these bases back so totals stay
    // monotonic across replacements (the CLI session's save-if-dirty
    // check compares `recorded_functions` against its last-saved value).
    binary_archive_stats_base: Mutex<Vec<crate::archive::BinaryArchiveStats>>,
    // Optional drawn-pipeline manifest: hashes of prepared pipelines that
    // passed validation and were drawn from, appended to a host file (see
    // `enable_drawn_pipeline_manifest`). `None` until enabled; recording is
    // then a no-op.
    drawn_manifest: Mutex<Option<DrawnManifest>>,
    // When true, render pipeline builds with at least one archive attached use
    // MTLPipelineOptionFailOnBinaryArchiveMiss. Defaults to false; set
    // explicitly via `set_fail_on_binary_archive_miss` (no environment read).
    fail_on_binary_archive_miss: std::sync::atomic::AtomicBool,
    // Number of buffer barriers encoded by the most recent successful batch.
    batch_barriers: AtomicUsize,
    // Number of dispatches the most recent successful batch encoded under
    // MTLDispatchType::Concurrent (0 when the runtime reported serial).
    batch_concurrent_dispatches: AtomicUsize,
    // Prepared-batch encode counters (see `render_prepared_batch` in
    // render_parts/prepared_impl.rs): same-pass groups executed, command
    // buffers committed, completion waits performed. One group commits one
    // command buffer and waits once, so a successful run keeps all three
    // equal. Cumulative for the life of this device context; both the serial
    // and the opt-in parallel batch encoders count.
    batch_groups: AtomicUsize,
    batch_command_buffers: AtomicUsize,
    batch_waits: AtomicUsize,
}

/// A submitted dispatch whose result can be collected by its issuing context.
#[must_use]
pub struct Submission<'a> {
    context: &'a NativeCompute,
    id: u64,
}

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        let mut table = self.context.submissions();
        if let Some(entry) = table.entries.get_mut(&self.id) {
            if entry.resources.is_some() {
                entry.abandoned = true;
            } else {
                table.entries.remove(&self.id);
            }
        }
    }
}

#[doc(hidden)]
pub struct SubmissionGate {
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
}

impl SubmissionGate {
    pub fn open(&self) {
        self.event.setSignaledValue(1);
    }
}

impl Drop for SubmissionGate {
    fn drop(&mut self) {
        self.open();
    }
}

#[derive(Default)]
struct SubmissionTable {
    next_id: u64,
    entries: BTreeMap<u64, SubmissionEntry>,
}

impl SubmissionTable {
    fn in_flight(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.resources.is_some())
            .count()
    }

    fn queued_commands(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.resources.is_some())
            .map(|entry| entry.command_count)
            .sum()
    }

    fn check_capacity(&self) -> Result<(), MetalError> {
        if self.in_flight() >= MAX_IN_FLIGHT {
            return Err(MetalError::new(
                "in-flight limit",
                format!("at most {MAX_IN_FLIGHT} compute submissions may be in flight"),
            ));
        }
        Ok(())
    }

    fn check_batch_capacity(&self, commands: usize) -> Result<(), MetalError> {
        self.check_capacity()?;
        let limit = MAX_IN_FLIGHT * MAX_BATCH_COMMANDS;
        if self.queued_commands().saturating_add(commands) > limit {
            return Err(MetalError::new(
                "queue depth",
                format!("at most {limit} queued compute commands are allowed"),
            ));
        }
        Ok(())
    }
}

struct SubmissionEntry {
    resources: Option<InFlightResources>,
    result: Result<SubmissionResult, MetalError>,
    host_start: Instant,
    /// Host-clock seconds (mach absolute time, the domain of Metal's
    /// `GPUStartTime`) sampled when the command buffer was committed; zero
    /// when GPU-idle profiling is disabled.
    committed_host_seconds: f64,
    command_count: usize,
    abandoned: bool,
    waiting: bool,
}

struct BatchProfile {
    commands: Vec<RunProfile>,
    gpu_seconds: f64,
    host_seconds: f64,
    encode_seconds: f64,
    commit_seconds: f64,
    wait_seconds: f64,
    readback_seconds: f64,
}

enum SubmissionResult {
    Single(RunProfile),
    Batch(BatchProfile),
}

struct RetiredBuffers {
    inputs: Vec<Option<SharedBuffer>>,
    outputs: Vec<SharedBuffer>,
}

/// Owns every resource referenced by the unretained command buffer until
/// Metal reports Completed or Error.
struct InFlightResources {
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    _pipelines: Vec<ComputePipeline>,
    _inputs: Vec<Option<SharedBuffer>>,
    outputs: Vec<SharedBuffer>,
    _texture: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    _sampler: Option<Retained<ProtocolObject<dyn MTLSamplerState>>>,
    _fault: Option<SharedBuffer>,
    gate: Option<Retained<ProtocolObject<dyn MTLSharedEvent>>>,
    word_counts: Vec<usize>,
    output_slots: Vec<usize>,
}

// SAFETY: Metal permits command buffers to move between threads with exclusive
// access. The table mutex and waiting flag keep sweeps off a command during its
// wait. Readback uses private shared storage after GPU completion. Retained
// textures and input buffers are only kept alive by the table.
unsafe impl Send for InFlightResources {}

impl SubmissionEntry {
    fn retire(&mut self, status: MTLCommandBufferStatus) -> Option<RetiredBuffers> {
        if !is_terminal(status) {
            return None;
        }
        let resources = self.resources.take()?;
        if let Err(error) = check_command_status(&resources.command, status) {
            self.result = Err(error);
            return Some(RetiredBuffers {
                inputs: resources._inputs,
                outputs: resources.outputs,
            });
        }
        if let Ok(result) = &mut self.result {
            let gpu_start = resources.command.GPUStartTime();
            let gpu_seconds = resources.command.GPUEndTime() - gpu_start;
            let gpu_start_delay_seconds = if gpu_start > 0.0 && self.committed_host_seconds > 0.0 {
                let delay = gpu_start - self.committed_host_seconds;
                if delay.is_finite() && delay >= 0.0 {
                    delay
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let host_seconds = self.host_start.elapsed().as_secs_f64();
            let readback_start = Instant::now();
            match result {
                SubmissionResult::Single(profile) => {
                    copy_slot_output(
                        &resources.outputs,
                        &resources.word_counts,
                        0,
                        &mut profile.output,
                    );
                    profile.gpu_seconds = gpu_seconds;
                    profile.gpu_start_delay_seconds = gpu_start_delay_seconds;
                    profile.host_seconds = host_seconds;
                    profile.readback_seconds = readback_start.elapsed().as_secs_f64();
                }
                SubmissionResult::Batch(batch) => {
                    for (command, slot) in batch.commands.iter_mut().zip(&resources.output_slots) {
                        copy_slot_output(
                            &resources.outputs,
                            &resources.word_counts,
                            *slot,
                            &mut command.output,
                        );
                        command.gpu_start_delay_seconds = gpu_start_delay_seconds;
                    }
                    batch.gpu_seconds = gpu_seconds;
                    batch.host_seconds = host_seconds;
                    batch.readback_seconds = readback_start.elapsed().as_secs_f64();
                }
            }
        }
        Some(RetiredBuffers {
            inputs: resources._inputs,
            outputs: resources.outputs,
        })
    }
}

/// Copy one completed shared output slot into its already initialized host vector.
fn copy_slot_output(
    outputs: &[SharedBuffer],
    word_counts: &[usize],
    slot: usize,
    destination: &mut Vec<u32>,
) {
    let buffer = outputs
        .get(slot)
        .unwrap_or_else(|| panic!("output slot {slot} has no buffer"));
    let word_count = word_counts
        .get(slot)
        .copied()
        .unwrap_or_else(|| panic!("output slot {slot} has no word count"));
    assert!(destination.capacity() >= word_count);
    let byte_len = word_count * size_of::<u32>();
    // SAFETY: The initialized shared output is distinct from the host vector
    // and the GPU has finished writing to it. Both ranges hold byte_len bytes
    // and all u32 bit patterns are valid.
    unsafe {
        copy_nonoverlapping(
            buffer.contents().cast::<u8>().as_ptr(),
            destination.as_mut_ptr().cast::<u8>(),
            byte_len,
        );
        // Publish the words only after the entire copy has initialized them.
        destination.set_len(word_count);
    }
}

/// What teardown does with one still-listed submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TeardownPlan {
    /// Signal the submission's shared event. An abandoned token must not
    /// leave its command waiting at an event nobody will open.
    open_gate: bool,
    /// Release the command buffer and its buffers. False means Metal has not
    /// reported a terminal state, so the resources are leaked on purpose.
    release: bool,
}

/// Classify one submission for teardown. `has_gate` says whether it carries a
/// shared event; `status` is the command-buffer status. Completed and Error
/// are terminal; any other status means the wait returned early and the
/// resources must be leaked rather than released out from under the driver.
fn teardown_plan(has_gate: bool, status: MTLCommandBufferStatus) -> TeardownPlan {
    TeardownPlan {
        open_gate: has_gate,
        release: is_terminal(status),
    }
}

impl Drop for NativeCompute {
    fn drop(&mut self) {
        // Detach the entries before waiting. The wait below then runs with no
        // borrow of the submissions table, and no other thread can observe a
        // half-drained table.
        let entries: Vec<SubmissionEntry> = {
            let table = self
                .submissions
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut table.entries).into_values().collect()
        };
        // Tokens can be abandoned (or forgotten) while their work is pending.
        // Open all remaining gates before draining the queue.
        for entry in &entries {
            if let Some(resources) = &entry.resources
                && teardown_plan(resources.gate.is_some(), resources.command.status()).open_gate
                && let Some(gate) = &resources.gate
            {
                gate.setSignaledValue(1);
            }
        }
        for entry in entries {
            if let Some(resources) = entry.resources {
                resources.command.waitUntilCompleted();
                if !teardown_plan(resources.gate.is_some(), resources.command.status()).release {
                    // Metal returned before reporting a terminal state
                    // (Completed or Error). The driver may still reference the
                    // command buffer and its buffers, so releasing them here
                    // would be a use-after-free. Leaking them is intentional:
                    // this context is being torn down and the outstanding
                    // command is left to finish.
                    std::mem::forget(resources);
                }
            }
        }
    }
}

impl NativeCompute {
    /// Open the default Apple GPU and create a command queue.
    ///
    /// # Errors
    ///
    /// Returns an error if discovery, the capability check, or queue creation fails.
    pub fn new() -> Result<Self, MetalError> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice().ok_or_else(|| {
                MetalError::new("MTLCreateSystemDefaultDevice", "no Metal device")
            })?;
            // Apple family 7 documents nonuniform threadgroups, which this ABI needs.
            if !device.supportsFamily(MTLGPUFamily::Apple7) {
                return Err(MetalError::new(
                    "supportsFamily",
                    "Apple family 7 capabilities are required",
                ));
            }
            // Maximize concurrent shader compilation for boot speed unless
            // XENORA_METAL_MAX_CONCURRENT_COMPILE=0 opts out (any other value,
            // or unset, leaves it on). Guarded by selector because older Metal
            // runtimes may lack it; that case is logged, never silently skipped.
            if std::env::var("XENORA_METAL_MAX_CONCURRENT_COMPILE").as_deref() == Ok("0") {
                eprintln!(
                    "xenora-metal: XENORA_METAL_MAX_CONCURRENT_COMPILE=0; \
                     leaving maximum concurrent compilation unchanged"
                );
            } else if !device.respondsToSelector(sel!(setShouldMaximizeConcurrentCompilation:)) {
                eprintln!(
                    "xenora-metal: setShouldMaximizeConcurrentCompilation: unavailable \
                     on this Metal device; continuing without maximized concurrent compilation"
                );
            } else {
                let before = device.maximumConcurrentCompilationTaskCount();
                device.setShouldMaximizeConcurrentCompilation(true);
                let after = device.maximumConcurrentCompilationTaskCount();
                eprintln!(
                    "xenora-metal: setShouldMaximizeConcurrentCompilation(true) enabled; \
                     maximumConcurrentCompilationTaskCount {before} -> {after}"
                );
            }
            let queue = device
                .newCommandQueue()
                .ok_or_else(|| MetalError::new("newCommandQueue", "queue creation failed"))?;
            let cached_samplers = crate::resources::MetalSamplerCache::new(&device);
            Ok(Self {
                device,
                queue,
                graphics_air_verified: std::sync::OnceLock::new(),
                submissions: Mutex::default(),
                buffer_pool: Mutex::default(),
                compute_pipelines: Mutex::new(ContentIdLru::new(MAX_CACHED_PIPELINES)),
                render_pipelines: Mutex::default(),
                prepared_cache_hits: AtomicUsize::new(0),
                prepared_cache_misses: AtomicUsize::new(0),
                prepared_cache_evictions: AtomicUsize::new(0),
                depth_stencil_states: Mutex::default(),
                cached_samplers,
                libraries: Mutex::default(),
                library_in_flight: Mutex::default(),
                compute_pipeline_in_flight: Mutex::default(),
                render_pipeline_in_flight: Mutex::default(),
                binary_archives: Mutex::default(),
                binary_archive_save_paths: Mutex::default(),
                binary_archive_saved_counts: Mutex::default(),
                binary_archive_save_failed: Mutex::default(),
                binary_archive_stats_base: Mutex::default(),
                drawn_manifest: Mutex::default(),
                fail_on_binary_archive_miss: std::sync::atomic::AtomicBool::new(false),
                batch_barriers: AtomicUsize::new(0),
                batch_concurrent_dispatches: AtomicUsize::new(0),
                batch_groups: AtomicUsize::new(0),
                batch_command_buffers: AtomicUsize::new(0),
                batch_waits: AtomicUsize::new(0),
            })
        })
    }

    /// Compile one trusted MSL compute entry and export its Metal 4 pipeline
    /// script. This explicit capture leaves the dispatch archive untouched.
    ///
    /// # Errors
    /// Requires macOS 26 and a Metal 4 device. Compilation or serialization
    /// failures are returned to the caller.
    pub fn capture_compute_pipeline_script(
        &self,
        source: &str,
        entry: &str,
    ) -> Result<Vec<u8>, MetalError> {
        autoreleasepool(|_| {
            let compiler = self
                .new_metal4_compiler_with_serializer(Some(
                    MTL4PipelineDataSetSerializerConfiguration::CaptureDescriptors,
                ))
                .ok_or_else(|| {
                    MetalError::new("pipeline capture", "Metal 4 compiler unavailable")
                })?;
            let serializer = compiler
                .pipelineDataSetSerializer()
                .ok_or_else(|| MetalError::new("pipeline capture", "compiler has no serializer"))?;
            let options = compile_options()?;
            let library = self
                .device
                .newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options))
                .map_err(|e| {
                    MetalError::new(
                        "pipeline capture library",
                        e.localizedDescription().to_string(),
                    )
                })?;
            let function = objc2_metal::MTL4LibraryFunctionDescriptor::new();
            function.setLibrary(Some(&library));
            function.setName(Some(&NSString::from_str(entry)));
            let descriptor = objc2_metal::MTL4ComputePipelineDescriptor::new();
            descriptor.setComputeFunctionDescriptor(Some(&function));
            let _pipeline = compiler
                .newComputePipelineStateWithDescriptor_compilerTaskOptions_error(&descriptor, None)
                .map_err(|e| {
                    MetalError::new(
                        "pipeline capture compilation",
                        e.localizedDescription().to_string(),
                    )
                })?;
            let script = serializer
                .serializeAsPipelinesScriptWithError()
                .map_err(|e| {
                    MetalError::new("pipeline script", e.localizedDescription().to_string())
                })?;
            if script.length() == 0 {
                return Err(MetalError::new(
                    "pipeline script",
                    "empty serializer output",
                ));
            }
            Ok(script.to_vec())
        })
    }

    /// Creates an `MTL4Compiler` for this device when the runtime supports it.
    ///
    /// Returns `None` below macOS 26, when the device does not respond to
    /// `newCompilerWithDescriptor:error:`, when creation fails (the
    /// `NSError` is logged, not discarded), or when the returned compiler
    /// belongs to a different device and is rejected instead of being
    /// handed to later pipeline creation.
    // used by MTL4 spike step
    #[allow(dead_code)]
    pub(crate) fn new_metal4_compiler(&self) -> Option<Retained<ProtocolObject<dyn MTL4Compiler>>> {
        self.new_metal4_compiler_with_serializer(None)
    }

    /// Creates an `MTL4Compiler` for this device with an optional
    /// `MTL4PipelineDataSetSerializer` attached (macOS 26+).
    pub(crate) fn new_metal4_compiler_with_serializer(
        &self,
        serializer_config: Option<MTL4PipelineDataSetSerializerConfiguration>,
    ) -> Option<Retained<ProtocolObject<dyn MTL4Compiler>>> {
        let (major_version, ..) = crate::metalfx::macos_version();
        if major_version < 26 || !self.device.supportsFamily(MTLGPUFamily::Metal4) {
            return None;
        }
        if serializer_config.is_some()
            && !self
                .device
                .respondsToSelector(sel!(newPipelineDataSetSerializerWithDescriptor:))
        {
            return None;
        }
        if !self
            .device
            .respondsToSelector(sel!(newCompilerWithDescriptor:error:))
        {
            return None;
        }
        autoreleasepool(|_| {
            let descriptor = MTL4CompilerDescriptor::new();
            descriptor.setLabel(Some(&NSString::from_str("xenora.mtl4.compiler")));
            if let Some(config) = serializer_config {
                let serializer_desc = MTL4PipelineDataSetSerializerDescriptor::new();
                serializer_desc.setConfiguration(config);
                let serializer: Retained<ProtocolObject<dyn MTL4PipelineDataSetSerializer>> = self
                    .device
                    .newPipelineDataSetSerializerWithDescriptor(&serializer_desc);
                descriptor.setPipelineDataSetSerializer(Some(&serializer));
            }
            let compiler = match self.device.newCompilerWithDescriptor_error(&descriptor) {
                Ok(compiler) => compiler,
                Err(error) => {
                    eprintln!(
                        "xenora-metal: MTL4Compiler creation failed: {}",
                        error.localizedDescription()
                    );
                    return None;
                }
            };
            let compiler_device = compiler.device();
            if !std::ptr::eq(Retained::as_ptr(&compiler_device), &*self.device) {
                eprintln!("xenora-metal: MTL4Compiler belongs to a different device; rejecting it");
                return None;
            }
            Some(compiler)
        })
    }

    fn submissions(&self) -> MutexGuard<'_, SubmissionTable> {
        self.submissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn retire_completed(&self) {
        let retired = {
            let mut table = self.submissions();
            let mut retired = Vec::new();
            for entry in table.entries.values_mut() {
                if !entry.waiting
                    && let Some(resources) = &entry.resources
                    && let Some(buffers) = entry.retire(resources.command.status())
                {
                    retired.push(buffers);
                }
            }
            table
                .entries
                .retain(|_, entry| !entry.abandoned || entry.resources.is_some());
            retired
        };
        self.recycle_buffers(retired);
    }

    fn recycle_buffers(&self, retired: Vec<RetiredBuffers>) {
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for buffers in retired {
            for input in buffers.inputs.into_iter().flatten() {
                pool.release(input);
            }
            for output in buffers.outputs {
                pool.release(output);
            }
        }
    }

    fn begin_submission(&self) -> Instant {
        let host_start = Instant::now();
        self.retire_completed();
        host_start
    }

    #[doc(hidden)]
    pub fn in_flight(&self) -> usize {
        self.submissions().in_flight()
    }

    #[doc(hidden)]
    pub fn queued_commands(&self) -> usize {
        self.submissions().queued_commands()
    }

    #[doc(hidden)]
    pub fn last_batch_barriers(&self) -> usize {
        self.batch_barriers.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn last_batch_concurrent_dispatches(&self) -> usize {
        self.batch_concurrent_dispatches.load(Ordering::Relaxed)
    }

    #[doc(hidden)]
    pub fn tracked(&self) -> usize {
        self.submissions().entries.len()
    }

    #[doc(hidden)]
    pub fn buffer_allocations(&self) -> usize {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .allocations
    }

    #[doc(hidden)]
    pub fn idle_buffer_count(&self) -> usize {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle
            .len()
    }

    #[doc(hidden)]
    pub fn idle_buffer_bytes(&self) -> usize {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle_bytes
    }

    /// Report the selected device's registered name.
    pub fn device_name(&self) -> String {
        autoreleasepool(|_| self.device.name().to_string())
    }

    /// Access the underlying native Metal device protocol object.
    #[inline]
    pub fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    /// Access the underlying native Metal command queue protocol object.
    #[inline]
    /// Returns the Metal command queue used by this context.
    pub fn queue(&self) -> &ProtocolObject<dyn MTLCommandQueue> {
        &self.queue
    }

    /// Allocates a bounded 16 KiB page-aligned zero-copy `StorageModeShared` buffer.
    pub fn allocate_uma_buffer(
        &self,
        min_bytes: usize,
    ) -> Result<crate::uma::UmaSharedBuffer, MetalError> {
        crate::uma::UmaSharedBuffer::allocate_aligned(&self.device, min_bytes)
    }

    /// Allocates an exact page-multiple zero-copy `StorageModeShared` buffer.
    pub fn allocate_uma_exact_pages(
        &self,
        byte_len: usize,
    ) -> Result<crate::uma::UmaSharedBuffer, MetalError> {
        crate::uma::UmaSharedBuffer::allocate_exact_pages(&self.device, byte_len)
    }

    /// Executes a synchronous compute dispatch reading `input` (`buffer(0)`) and
    /// writing `output` (`buffer(1)`) directly in zero-copy UMA memory.
    pub fn dispatch_uma_words(
        &self,
        source: &str,
        entry: &str,
        input: &crate::uma::UmaSharedBuffer,
        output: &mut crate::uma::UmaSharedBuffer,
        word_count: usize,
    ) -> Result<crate::uma::UmaRunTiming, MetalError> {
        let required_bytes = word_count
            .checked_mul(std::mem::size_of::<u32>())
            .ok_or_else(|| MetalError::new("dispatch_uma_words", "word count overflows bytes"))?;
        if word_count == 0
            || required_bytes > input.logical_bytes()
            || required_bytes > output.logical_bytes()
        {
            return Err(MetalError::new(
                "dispatch_uma_words",
                "dispatch word count exceeds UMA buffer bounds",
            ));
        }
        autoreleasepool(|_| {
            let start = Instant::now();
            let (pipeline, limit, library_seconds, pipeline_seconds) =
                self.prepare_compute_pipeline_with_limit(source, entry)?;
            let width = MAX_THREADS_PER_GROUP.min(word_count).min(limit);
            if width == 0 || word_count.div_ceil(width) > MAX_GROUPS {
                return Err(MetalError::new(
                    "dispatch_uma_words",
                    "device or pipeline would require too many threadgroups",
                ));
            }
            Self::validate_dispatch_counts(checked_threadgroups(word_count, width)?, 0, 0, 0)?;
            // Unretained references: this synchronous path waits for
            // completion (complete_command below) while the borrowed UMA
            // buffers and the local pipeline are all still alive, so the
            // command buffer need not retain/release them.
            let command = self
                .queue
                .commandBufferWithUnretainedReferences()
                .ok_or_else(|| {
                    MetalError::new("commandBuffer", "command buffer creation failed")
                })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "compute encoder creation failed")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: Both `input` and `&mut output` are exclusively borrowed for
            // this synchronous call and backed by live page-aligned `MTLBuffer`s;
            // `complete_command` waits until GPU completion before returning.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(input.metal_buffer()), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(output.metal_buffer()), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(size(word_count), size(width));
            encoder.endEncoding();
            let completion = complete_command(&command);
            // The command is terminal here. Report the dispatched span to the
            // guest-write completion hooks before propagating a failed status:
            // a failed command may still have written part of the span, and
            // dirty tracking must not miss those bytes. Both bound buffers are
            // reported because the shader, not this host API, decides which one
            // it writes; a read-only span is conservatively over-approximated.
            let input_notified = input.note_gpu_completion(0..required_bytes);
            let output_notified = output.note_gpu_completion(0..required_bytes);
            completion?;
            input_notified?;
            output_notified?;
            Ok(crate::uma::UmaRunTiming {
                library_seconds,
                pipeline_seconds,
                gpu_seconds: command.GPUEndTime() - command.GPUStartTime(),
                host_seconds: start.elapsed().as_secs_f64(),
            })
        })
    }

    /// Creates an empty archive or opens an existing serialized `MTLBinaryArchive`
    /// after leaf symlink, regular-file, and bounded-size validation.
    pub fn create_binary_archive(
        &self,
        path: Option<&std::path::Path>,
    ) -> Result<crate::archive::PipelineBinaryArchive, MetalError> {
        crate::archive::PipelineBinaryArchive::open_or_create(&self.device, path)
    }

    /// Opens an existing serialized `MTLBinaryArchive` at `path`.
    pub fn open_binary_archive(
        &self,
        path: &std::path::Path,
    ) -> Result<crate::archive::PipelineBinaryArchive, MetalError> {
        crate::archive::PipelineBinaryArchive::open(&self.device, path)
    }

    /// Attaches a persistent binary archive whose validation mode matches the
    /// active `MTL_SHADER_VALIDATION` configuration.
    ///
    /// Compatibility wrapper: replaces any attached archives with this single
    /// archive. Prefer [`Self::attach_binary_archives`] for sharded caches.
    pub fn attach_binary_archive(
        &self,
        archive: crate::archive::PipelineBinaryArchive,
    ) -> Result<(), MetalError> {
        self.attach_binary_archives(vec![archive])
    }

    /// Replaces the attached binary archives with `archives` (shards, in
    /// attach order). Every archive's validation mode must match the active
    /// `MTL_SHADER_VALIDATION` configuration; on mismatch nothing is
    /// attached. An empty vector detaches all archives.
    ///
    /// At most `MAX_ATTACHED_BINARY_ARCHIVES` (64) archives may be attached
    /// at once; that bound is local Xenora policy, not an Apple-published
    /// limit (Apple documents no numeric maximum). Exceeding it is an error
    /// and nothing is attached, leaving any previously attached archives in
    /// place.
    pub fn attach_binary_archives(
        &self,
        archives: Vec<crate::archive::PipelineBinaryArchive>,
    ) -> Result<(), MetalError> {
        crate::archive::validate_attached_archive_count(archives.len())?;
        let validation = crate::archive::current_shader_validation();
        if archives
            .iter()
            .any(|archive| archive.shader_validation() != validation)
        {
            return Err(MetalError::new(
                "attach_binary_archives",
                "binary archive shader validation mode does not match MTL_SHADER_VALIDATION",
            ));
        }
        // A plain attach carries no save paths (see below): clear any
        // periodic-save opt-in on the incoming shards so render harvests
        // into them never save periodically. Attach-from-paths re-enables
        // it per shard after this call.
        for archive in &archives {
            archive.set_periodic_save_path(None);
        }
        let mut guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = archives;
        // A plain attach carries no save paths: reset the autosave state so
        // a previously attached set's paths can never be saved into by
        // later adds to these archives. Called with the archive guard held,
        // keeping the lock order binary_archives -> save paths/counts.
        self.clear_binary_archive_save_state();
        Ok(())
    }

    /// Clears the parallel autosave save-path/baseline state. Called with
    /// the `binary_archives` guard held; each save-state lock is taken and
    /// dropped separately (never nested inside the other), so the lock
    /// order is always binary_archives -> save paths, then
    /// binary_archives -> saved counts.
    fn clear_binary_archive_save_state(&self) {
        self.binary_archive_save_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.binary_archive_saved_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.binary_archive_save_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.binary_archive_stats_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Creates or opens one binary archive per path and attaches them all
    /// as shards (attach order = path order), remembering the paths so
    /// shards autosave during pipeline creation (see
    /// `maybe_autosave_shard`).
    ///
    /// Every archive is created first; only when all creations succeed are
    /// they attached (replacing any previously attached archives, exactly
    /// as [`Self::attach_binary_archives`]). On any error nothing from this
    /// call is attached and the error is returned; previously attached
    /// archives stay in place. Each shard's autosave baseline starts at 0,
    /// which is its `recorded_functions` at attach: `open_or_create`
    /// initializes that counter to 0, so even a loaded archive counts only
    /// functions added during this session.
    ///
    /// Shards open on their first pipeline cache miss. For comparison,
    /// XENORA_DEFER_ARCHIVE_ZERO=0 opens shard zero eagerly. Other shards
    /// use `PipelineBinaryArchive::deferred`
    /// and keep no resident `MTLBinaryArchive` object until the first
    /// search/harvest/save for that shard materializes it under that
    /// shard's lock. Attach still validates every path (leaf/size) up
    /// front, so bad-path errors keep failing the attach; only a
    /// Metal-open failure on a deferred shard surfaces later, logged once
    /// at first use, where that shard simply misses.
    pub fn attach_binary_archives_from_paths(
        &self,
        paths: &[std::path::PathBuf],
    ) -> Result<(), MetalError> {
        // Startup hygiene once per distinct shard directory, before any
        // shard is opened: strand-temp/UUID-scratch removal and the
        // total-size ceiling live in `archive::cleanup_archive_dir`.
        // Recent files are skipped there, so a live concurrent run's
        // in-flight writes are not disturbed.
        let mut cleaned_dirs: Vec<std::path::PathBuf> = Vec::new();
        for path in paths {
            if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
                && !cleaned_dirs.iter().any(|dir| dir == parent)
            {
                cleaned_dirs.push(parent.to_path_buf());
                crate::archive::cleanup_archive_dir(parent);
            }
        }
        let defer_zero = std::env::var_os("XENORA_DEFER_ARCHIVE_ZERO").is_none_or(|v| v != "0");
        let results: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                if index == 0 && !defer_zero {
                    self.create_binary_archive(Some(path))
                } else {
                    crate::archive::PipelineBinaryArchive::deferred(&self.device, path)
                }
            })
            .collect();
        let archives: Vec<crate::archive::PipelineBinaryArchive> =
            results.into_iter().collect::<Result<_, _>>()?;
        self.attach_binary_archives(archives)?;
        *self
            .binary_archive_save_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = paths.to_vec();
        *self
            .binary_archive_saved_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = vec![0; paths.len()];
        *self
            .binary_archive_save_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = vec![false; paths.len()];
        *self
            .binary_archive_stats_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            vec![crate::archive::BinaryArchiveStats::default(); paths.len()];
        // Opt each shard into periodic render saves to its own path
        // (crash-loss bound during long render enumerations; see
        // `RENDER_ARCHIVE_AUTOSAVE_EVERY_ADDS` in `archive.rs`). This is
        // the same path set the compute autosave and the finish-time
        // save use, so a periodic write never targets a different file
        // than `save_binary_archives` would flush to.
        {
            let guard = self
                .binary_archives
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (archive, path) in guard.iter().zip(paths.iter()) {
                archive.set_periodic_save_path(Some(path.clone()));
            }
        }
        Ok(())
    }

    /// Replaces an archive that was just serialized to `path` with a fresh
    /// archive object holding the same contents, loaded back from `path`.
    ///
    /// Serialize-once invariant: an attached `MTLBinaryArchive` object is
    /// serialized at most once during its tenure. Re-serializing the same
    /// archive object after further functions have been added is the
    /// pattern behind a documented in-Metal crash in
    /// `-[_MTLBinaryArchive airntSerializeToURL:options:error:]`
    /// (EXC_BAD_ACCESS, no error returned; the first save of a session
    /// succeeded and a later periodic save crashed, on a serial queue).
    /// Reopening the just-written file yields a never-serialized archive
    /// object with identical contents, so the next save is again a first
    /// serialize. If reopening fails, a fresh empty archive is attached
    /// instead and the previously harvested functions remain only in the
    /// file at `path`; later builds simply miss and recompile. The
    /// replacement's own telemetry restarts (`opened_existing` set,
    /// counters at 0); shard `shard`'s outgoing counters are first folded
    /// into `binary_archive_stats_base` so the totals reported by
    /// `binary_archive_stats`/`binary_archives_stats` stay monotonic.
    /// Callers must still reset parallel autosave baselines, which track
    /// per-object counters.
    fn replace_archive_after_save(
        &self,
        archive: &mut crate::archive::PipelineBinaryArchive,
        path: &std::path::Path,
        shard: usize,
    ) {
        let replacement = match crate::archive::PipelineBinaryArchive::open(&self.device, path) {
            Ok(fresh) => Some(fresh),
            Err(error) => {
                eprintln!(
                    "xenora-metal: reopening just-saved binary archive at {} failed: \
                     {error}; attaching a fresh empty archive instead",
                    path.display()
                );
                match crate::archive::PipelineBinaryArchive::create_empty(&self.device) {
                    Ok(fresh) => Some(fresh),
                    Err(error) => {
                        eprintln!(
                            "xenora-metal: creating a fresh binary archive failed too: \
                             {error}; keeping the already-serialized archive attached"
                        );
                        None
                    }
                }
            }
        };
        if let Some(fresh) = replacement {
            // Replacement succeeded: bank the outgoing object's counters so
            // reported totals stay monotonic (skipped when the serialized
            // object is kept, where its counters remain live).
            let outgoing = archive.stats();
            {
                let mut bases = self
                    .binary_archive_stats_base
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if bases.len() <= shard {
                    bases.resize(shard + 1, crate::archive::BinaryArchiveStats::default());
                }
                if let Some(base) = bases.get_mut(shard) {
                    base.archive_lookups = base
                        .archive_lookups
                        .saturating_add(outgoing.archive_lookups);
                    base.render_lookups =
                        base.render_lookups.saturating_add(outgoing.render_lookups);
                    base.recorded_functions = base
                        .recorded_functions
                        .saturating_add(outgoing.recorded_functions);
                    base.save_count = base.save_count.saturating_add(outgoing.save_count);
                    base.queued_saves = base.queued_saves.saturating_add(outgoing.queued_saves);
                    base.dropped_saves = base.dropped_saves.saturating_add(outgoing.dropped_saves);
                }
            }
            *archive = fresh;
        }
    }

    /// Saves shard `shard` of `archives` to its remembered path when it has
    /// recorded at least `ARCHIVE_AUTOSAVE_EVERY_ADDS` functions since its
    /// last successful save.
    ///
    /// The caller holds the `binary_archives` guard (passed in as
    /// `archives`) across its pipeline build, so no other thread adds to
    /// or saves these archives concurrently. The save path and baseline
    /// are read under their locks first and both locks are dropped before
    /// saving; the baseline is updated under its lock only after a
    /// successful save. Lock order is therefore binary_archives (already
    /// held by the caller) -> save paths -> saved counts, with no save
    /// lock held during the save itself. A failed save is logged and
    /// otherwise ignored: autosave never fails a pipeline build, and the
    /// next attempt happens only after at least another interval of adds.
    /// No-op when no save path is remembered for the shard (plain
    /// `attach_binary_archives` attaches). The save runs asynchronously
    /// on the archive writer thread: this function only enqueues it, and
    /// a later call collects the finished write, replaces the shard by a
    /// reopened copy (see `replace_archive_after_save`) and resets its
    /// baseline to 0, so the next autosave is a first serialize of a
    /// fresh archive object after another full interval of adds.
    fn maybe_autosave_shard(
        &self,
        archives: &mut [crate::archive::PipelineBinaryArchive],
        shard: usize,
    ) {
        // Kill switch: autosave serialization runs inside Metal's archiver;
        // XENORA_BINARY_ARCHIVE_AUTOSAVE=0 disables it (finish-time saves
        // via save_binary_archives are unaffected).
        static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DISABLED
            .get_or_init(|| std::env::var("XENORA_BINARY_ARCHIVE_AUTOSAVE").as_deref() == Ok("0"))
        {
            return;
        }
        let path = {
            let paths = self
                .binary_archive_save_paths
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            paths.get(shard).cloned()
        };
        let Some(path) = path else { return };
        {
            let failed = self
                .binary_archive_save_failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if failed.get(shard).copied().unwrap_or(false) {
                return;
            }
        }
        let baseline = {
            let counts = self
                .binary_archive_saved_counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            counts.get(shard).copied()
        };
        let Some(baseline) = baseline else { return };
        let Some(archive) = archives.get_mut(shard) else {
            return;
        };
        // Collect a finished asynchronous autosave first. The writer
        // thread serialized the shard on an earlier build's behalf; only
        // now, on this build thread, do the serialize-once replacement
        // (reopen the file just written) and the baseline reset happen,
        // so no build ever waits on the write itself.
        if let Some(done) = archive.poll_completed_save() {
            match done.outcome {
                Ok(_) => {
                    self.replace_archive_after_save(archive, &done.path, shard);
                    // Successful-save collection point: drop the reopened
                    // object again (keeping the just-written path) so an
                    // idle shard stays non-resident until its next build
                    // materializes it. No-op if not clean (save pending /
                    // serialized); see `detach_loaded_object_keeping_path`.
                    archive.detach_loaded_object_keeping_path(&done.path);
                    let mut counts = self
                        .binary_archive_saved_counts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(count) = counts.get_mut(shard) {
                        *count = 0;
                    }
                }
                Err((operation, detail)) => {
                    eprintln!(
                        "xenora-metal: binary archive autosave failed for shard {shard} \
                         at {}: {} (autosave disabled for this shard until reattach)",
                        done.path.display(),
                        MetalError::new(operation, detail)
                    );
                    let mut failed = self
                        .binary_archive_save_failed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(slot) = failed.get_mut(shard) {
                        *slot = true;
                    }
                }
            }
            return;
        }
        if archive.save_pending() {
            // Write still in flight on the writer thread; functions
            // harvested meanwhile join it up to the serialize latch.
            return;
        }
        if archive.stats().recorded_functions.saturating_sub(baseline)
            < crate::archive::ARCHIVE_AUTOSAVE_EVERY_ADDS
        {
            return;
        }
        // Enqueue instead of serializing inline: this build thread never
        // waits on `serializeToURL`, the temp-file sync, or the rename.
        // A queue-full drop leaves the baseline untouched (counted in the
        // shard's `dropped_saves`), so the next build retries.
        match archive.enqueue_save_to_path(&path) {
            Ok(
                crate::archive::ArchiveSaveEnqueue::Queued
                | crate::archive::ArchiveSaveEnqueue::Coalesced
                | crate::archive::ArchiveSaveEnqueue::DroppedFull,
            ) => {}
            Err(error) => {
                eprintln!(
                    "xenora-metal: binary archive autosave failed for shard {shard} \
                     at {}: {error} (autosave disabled for this shard until reattach)",
                    path.display()
                );
                let mut failed = self
                    .binary_archive_save_failed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = failed.get_mut(shard) {
                    *slot = true;
                }
            }
        }
    }

    /// Release cold file-backed archives. Never wait for an active build or
    /// serialize an archive on the system pressure callback.
    pub fn trim_binary_archives(&self, pressure: bool) {
        let Ok(archives) = self.binary_archives.try_lock() else {
            return;
        };
        for archive in archives.iter() {
            archive.trim_if_idle(pressure);
        }
    }

    /// Detaches and returns the attached binary archive, if any.
    /// Compatibility wrapper for the single-archive API; use
    /// [`Self::detach_binary_archives`] to detach every shard.
    ///
    /// When more than one archive is attached this is an error and nothing
    /// is detached: silently dropping the first archive (and shifting the
    /// remaining shards) would hide the shard mismatch. With zero or one
    /// attached archive the result is `Ok(None)` / `Ok(Some(archive))`,
    /// matching the previous single-archive behavior.
    pub fn detach_binary_archive(
        &self,
    ) -> Result<Option<crate::archive::PipelineBinaryArchive>, MetalError> {
        let mut guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() > 1 {
            return Err(MetalError::new(
                "detach_binary_archive",
                format!(
                    "{} binary archives are attached; use detach_binary_archives to detach every shard",
                    guard.len()
                ),
            ));
        }
        let detached = if guard.is_empty() {
            None
        } else {
            Some(guard.remove(0))
        };
        // Autosave state must not outlive the archive set it parallels.
        self.clear_binary_archive_save_state();
        Ok(detached)
    }

    /// Detaches and returns every attached binary archive, in attach order.
    /// Also clears the autosave save paths and baselines.
    pub fn detach_binary_archives(&self) -> Vec<crate::archive::PipelineBinaryArchive> {
        let mut guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let detached = std::mem::take(&mut *guard);
        self.clear_binary_archive_save_state();
        detached
    }

    /// Atomically saves the attached binary archive to `path`, returning
    /// `Ok(None)` if no archive is attached. Compatibility wrapper; prefer
    /// [`Self::save_binary_archives`] when multiple shards are attached.
    ///
    /// When more than one archive is attached this is an error and nothing
    /// is saved: silently saving only the first shard would drop the rest
    /// without any signal. With zero or one attached archive the result is
    /// `Ok(None)` / `Ok(Some(bytes_saved))`, matching the previous
    /// single-archive behavior.
    ///
    /// After a successful save the attached archive is replaced by a
    /// reopened copy of the file just written (see
    /// `replace_archive_after_save`), so no archive object is ever
    /// serialized twice; reported telemetry stays monotonic across the
    /// replacement via per-shard stats bases.
    pub fn save_binary_archive(&self, path: &std::path::Path) -> Result<Option<u64>, MetalError> {
        let mut guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() > 1 {
            return Err(MetalError::new(
                "save_binary_archive",
                format!(
                    "{} binary archives are attached; use save_binary_archives to save every shard",
                    guard.len()
                ),
            ));
        }
        let Some(archive) = guard.first_mut() else {
            return Ok(None);
        };
        let saved = archive.save_to_path(path)?;
        self.replace_archive_after_save(archive, path, 0);
        Ok(Some(saved))
    }

    /// Atomically saves each attached archive to the corresponding entry in
    /// `paths` (attach order), returning the serialized byte count per
    /// archive. Fails before saving anything when the counts differ. Saves
    /// are sequential and each is atomic; on error, archives saved earlier
    /// in the sequence remain saved (and already replaced, below) and the
    /// error is returned.
    ///
    /// After each successful save that shard is replaced by a reopened
    /// copy of the file just written (see `replace_archive_after_save`),
    /// so no archive object is ever serialized twice; per-shard autosave
    /// baselines reset to 0 to match the replacements' restarted counters.
    pub fn save_binary_archives(
        &self,
        paths: &[std::path::PathBuf],
    ) -> Result<Vec<u64>, MetalError> {
        let mut guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() != paths.len() {
            return Err(MetalError::new(
                "save_binary_archives",
                format!(
                    "attached archive count ({}) does not match path count ({})",
                    guard.len(),
                    paths.len()
                ),
            ));
        }
        // Binary-archive trace (XENORA_BINARY_ARCHIVE_TRACE=1): begun only
        // after the archive guard is held and the count check passed, so
        // this interval does not include lock-acquisition waiting. The
        // per-shard serialize_to_url intervals nest inside it (same
        // thread, original shard pointers; replacements installed by
        // `replace_archive_after_save` appear there, not here).
        let mut archive_trace = crate::archive::BinaryArchiveTraceGuard::begin(
            "finish_save",
            crate::archive::archive_trace_identities(&guard[..]),
            format!("shards={} paths={}", guard.len(), paths.len()),
        );
        let mut saved = Vec::with_capacity(guard.len());
        for shard in 0..guard.len() {
            let bytes = guard[shard].save_to_path(&paths[shard])?;
            saved.push(bytes);
            self.replace_archive_after_save(&mut guard[shard], &paths[shard], shard);
        }
        archive_trace.set_outcome("ok");
        drop(archive_trace);
        {
            let mut counts = self
                .binary_archive_saved_counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for slot in counts.iter_mut().take(saved.len()) {
                *slot = 0;
            }
        }
        Ok(saved)
    }

    /// Adds shard `index`'s cumulative stats base (telemetry of archive
    /// objects replaced after saves) back onto its current stats, so
    /// reported totals stay monotonic across serialize-once replacements.
    fn stats_with_base(
        &self,
        index: usize,
        mut stats: crate::archive::BinaryArchiveStats,
    ) -> crate::archive::BinaryArchiveStats {
        let bases = self
            .binary_archive_stats_base
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(base) = bases.get(index) {
            stats.opened_existing |= base.opened_existing;
            stats.archive_lookups = stats.archive_lookups.saturating_add(base.archive_lookups);
            stats.render_lookups = stats.render_lookups.saturating_add(base.render_lookups);
            stats.recorded_functions = stats
                .recorded_functions
                .saturating_add(base.recorded_functions);
            stats.save_count = stats.save_count.saturating_add(base.save_count);
            stats.queued_saves = stats.queued_saves.saturating_add(base.queued_saves);
            stats.dropped_saves = stats.dropped_saves.saturating_add(base.dropped_saves);
        }
        stats
    }

    /// Returns aggregated telemetry across all attached archives, or `None`
    /// if none is attached. Counters are summed (saturating) and include
    /// replacements made after saves (see `binary_archive_stats_base`);
    /// `opened_existing` is true when any attached archive was opened from
    /// disk. With a single attached archive and no replacement yet this is
    /// exactly that archive's stats.
    pub fn binary_archive_stats(&self) -> Option<crate::archive::BinaryArchiveStats> {
        let guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut aggregate: Option<crate::archive::BinaryArchiveStats> = None;
        for (index, archive) in guard.iter().enumerate() {
            let stats = self.stats_with_base(index, archive.stats());
            match &mut aggregate {
                None => aggregate = Some(stats),
                Some(total) => {
                    total.opened_existing |= stats.opened_existing;
                    total.archive_lookups =
                        total.archive_lookups.saturating_add(stats.archive_lookups);
                    total.render_lookups =
                        total.render_lookups.saturating_add(stats.render_lookups);
                    total.recorded_functions = total
                        .recorded_functions
                        .saturating_add(stats.recorded_functions);
                    total.save_count = total.save_count.saturating_add(stats.save_count);
                    total.queued_saves = total.queued_saves.saturating_add(stats.queued_saves);
                    total.dropped_saves = total.dropped_saves.saturating_add(stats.dropped_saves);
                }
            }
        }
        aggregate
    }

    /// Process-global hashed-library cache telemetry (memory hits,
    /// verified persisted-metallib hits, disk misses/invalid entries,
    /// and persisted stores). Counters are cumulative for the life of
    /// the process across every device context, mirroring
    /// [`crate::archive::library_cache_stats`]; exposed so a hosted
    /// session can prove warm library-cache hit rates in a run log
    /// instead of inferring them from file timestamps.
    #[must_use]
    pub fn library_cache_stats(&self) -> crate::archive::LibraryCacheStats {
        crate::archive::library_cache_stats()
    }

    /// `(hits, misses, pruned)` for the opt-in weak shared prepared-pipeline
    /// table (`XENORA_PSO_SHARED_PIPELINE_CACHE=1`). Cumulative for the
    /// process; the table holds no strong reference, so a pipeline is
    /// released with its parent entry and a later identical prepare is a
    /// miss that recompiles.
    #[must_use]
    pub fn shared_pipeline_cache_stats(&self) -> (u64, u64, u64) {
        render::shared_pipeline_cache_stats()
    }

    /// Returns per-archive telemetry for every attached archive, in attach
    /// order, including cumulative bases from serialize-once replacements.
    /// Empty when no archive is attached.
    pub fn binary_archives_stats(&self) -> Vec<crate::archive::BinaryArchiveStats> {
        let guard = self
            .binary_archives
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .iter()
            .enumerate()
            .map(|(index, archive)| self.stats_with_base(index, archive.stats()))
            .collect()
    }

    /// Sets whether render pipeline builds with at least one binary archive
    /// attached must fail on an archive miss
    /// (`MTLPipelineOptionFailOnBinaryArchiveMiss`) instead of compiling from
    /// source. Defaults to false. This is an explicit setter only; no
    /// environment variable is read.
    pub fn set_fail_on_binary_archive_miss(&self, fail_on_miss: bool) {
        self.fail_on_binary_archive_miss
            .store(fail_on_miss, Ordering::Relaxed);
    }

    /// Returns whether strict binary-archive-miss behavior is enabled for
    /// render pipeline builds. See [`Self::set_fail_on_binary_archive_miss`].
    #[must_use]
    pub fn fail_on_binary_archive_miss(&self) -> bool {
        self.fail_on_binary_archive_miss.load(Ordering::Relaxed)
    }

    /// Enables the drawn-pipeline manifest at `path`: appends a
    /// `# run device=<device name>` header line now and one
    /// `drawn <hash>` line per prepared pipeline first drawn from during
    /// this run (see `record_drawn_pipeline`).
    ///
    /// The file is created if absent and appended to if present; its
    /// parent directory must already exist (the caller ensures it). This
    /// is best-effort bookkeeping with an `()` result by design: if the
    /// header cannot be written, the manifest stays disabled, the failure
    /// is logged once, and drawing proceeds unchanged. Enabling again
    /// replaces the manifest (and its in-memory seen set) and appends a
    /// fresh header to the new path.
    pub fn enable_drawn_pipeline_manifest(&self, path: std::path::PathBuf) {
        use std::io::Write as _;
        let header = format!("# run device={}\n", self.device_name());
        let append = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| {
                file.write_all(header.as_bytes())?;
                Ok(file)
            });
        match append {
            Ok(file) => {
                *self
                    .drawn_manifest
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(DrawnManifest {
                    file,
                    path,
                    seen: BTreeSet::new(),
                    warned: false,
                });
            }
            Err(error) => {
                eprintln!(
                    "xenora-metal: drawn pipeline manifest disabled; cannot write \
                     header to {}: {error}",
                    path.display()
                );
                *self
                    .drawn_manifest
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
            }
        }
    }

    /// Records that the prepared pipeline with `hash` was drawn from.
    /// No-op when no manifest is enabled or the hash was already recorded.
    /// A newly seen hash is appended as `drawn {hash:016x}`; append
    /// failures are logged once and otherwise ignored (the hash stays in
    /// the in-memory seen set for shutdown diffing). The manifest lock is
    /// held across the append so seen-set insertion and file order agree.
    fn record_drawn_pipeline(&self, hash: u64) {
        use std::io::Write as _;
        let mut guard = self
            .drawn_manifest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(manifest) = guard.as_mut() else {
            return;
        };
        if !manifest.seen.insert(hash) {
            return;
        }
        let line = format!("drawn {hash:016x}\n");
        let append = manifest.file.write_all(line.as_bytes());
        if let Err(error) = append {
            if !manifest.warned {
                manifest.warned = true;
                eprintln!(
                    "xenora-metal: drawn pipeline manifest append failed for {}: {error}",
                    manifest.path.display()
                );
            }
        }
    }

    /// Hashes of prepared pipelines recorded as drawn from while the
    /// manifest is enabled; empty when no manifest is enabled. Includes
    /// hashes whose file append failed (see `record_drawn_pipeline`).
    #[must_use]
    pub fn drawn_pipeline_key_hashes(&self) -> BTreeSet<u64> {
        let guard = self
            .drawn_manifest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .map(|manifest| manifest.seen.clone())
            .unwrap_or_default()
    }

    /// Key hash of every pipeline currently in the prepared render
    /// pipeline cache, in cache iteration order.
    #[must_use]
    pub fn prepared_pipeline_key_hashes(&self) -> Vec<u64> {
        let cache = self
            .render_pipelines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.keys().map(render::prepared_key_hash).collect()
    }
}
include!("compute_parts/texture_readback.rs");
include!("compute_parts/run_words.rs");
include!("compute_parts/submit_batch.rs");
include!("compute_parts/dispatch_extras.rs");
include!("compute_parts/core_dispatch.rs");
impl NativeCompute {
    fn new_buffer(
        &self,
        words: &[u32],
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        let bytes = NonNull::from(words).cast::<c_void>();
        // SAFETY: Metal reads exactly size_of_val(words) bytes from the live,
        // initialized slice and makes its own copy within this call.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                bytes,
                size_of_val(words),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| MetalError::new("newBufferWithBytes", "shared buffer allocation failed"))
    }

    /// Check a shared buffer out of the bounded pool with `words` copied in.
    /// The caller must return it with [`Self::release_pooled_buffer`] only
    /// after no in-flight or pending command references it (for the
    /// synchronous paths here, after command completion and any CPU read of
    /// its contents).
    fn pooled_buffer(&self, words: &[u32]) -> Result<SharedBuffer, MetalError> {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire(&self.device, words)
    }

    /// Check an exact-size filled shared buffer out of the pool; see
    /// `BufferPool::acquire_filled` for why this avoids a host copy.
    fn pooled_filled_buffer(&self, byte_len: usize, fill: u32) -> Result<SharedBuffer, MetalError> {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire_filled(&self.device, byte_len, fill)
    }

    /// Return a buffer checked out via [`Self::pooled_buffer`] or
    /// [`Self::pooled_filled_buffer`] to the pool for reuse.
    fn release_pooled_buffer(&self, buffer: SharedBuffer) {
        self.buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release(buffer)
    }
}

include!("compute_parts/helpers.rs");
// V15: real standalone native Metal MSAA attachment allocation. This does
// not bind an Xbox VA or resolve the guest color/depth alias. Its caller must
// hold the returned texture and synchronize it with guest-backed storage.
impl NativeCompute {
    pub fn phoenix_v15_msaa_attachment(
        &self,
        width: usize,
        height: usize,
        samples: usize,
        depth: bool,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        if width == 0
            || height == 0
            || !matches!(samples, 2 | 4 | 8)
            || width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(samples))
                .and_then(|n| n.checked_mul(if depth { 8 } else { 4 }))
                .is_none_or(|n| n > 128 * 1024 * 1024)
        {
            return Err(MetalError::new(
                "MSAA bounds",
                "invalid attachment dimensions or budget",
            ));
        }
        if !self.device.supportsTextureSampleCount(samples) {
            return Err(MetalError::new(
                "MSAA capability",
                "sample count unsupported",
            ));
        }
        let format = if depth {
            MTLPixelFormat::Depth32Float_Stencil8
        } else {
            MTLPixelFormat::RGBA8Unorm
        };
        let desc = MTLTextureDescriptor::new();
        desc.setTextureType(objc2_metal::MTLTextureType::Type2DMultisample);
        desc.setPixelFormat(format);
        // SAFETY: all extents are positive, bounded, and the sample count is supported.
        unsafe {
            desc.setWidth(width);
            desc.setHeight(height);
            desc.setSampleCount(samples);
        }
        desc.setStorageMode(MTLStorageMode::Private);
        desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        let texture = self
            .device
            .newTextureWithDescriptor(&desc)
            .ok_or_else(|| MetalError::new("MSAA texture", "Metal allocation failed"))?;
        if texture.sampleCount() != samples
            || texture.width() != width
            || texture.height() != height
            || texture.pixelFormat() != format
        {
            return Err(MetalError::new(
                "MSAA texture",
                "native descriptor mismatch",
            ));
        }
        Ok(texture)
    }
}

// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_FIRST_LIGHT_V21

// PHOENIX_V37_4_NATIVE_BINDINGS
/// Explicit buffer-only compute ABI for trusted MSL produced by a validated
/// translator or an independently authored test. The extent is a contract:
/// this API does not infer memory accesses from source code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetalComputeBufferLayout {
    pub slot: u8,
    pub words: usize,
    pub writable: bool,
}

/// A real prepared native compute pipeline. Retained with the compiling
/// NativeCompute context's device, not a guest-visible D3D12 handle.
pub struct PreparedComputeBindings {
    pipeline: ComputePipeline,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    layouts: Vec<MetalComputeBufferLayout>,
    group: [usize; 3],
}

impl NativeCompute {
    /// The caller must validate the shader's buffer ABI and access bounds.
    /// Supports multidimensional workgroups and sparse explicit buffer slots.
    pub fn prepare_compute_bindings(
        &self,
        source: &str,
        entry: &str,
        group: [usize; 3],
        layouts: &[MetalComputeBufferLayout],
    ) -> Result<PreparedComputeBindings, MetalError> {
        validate_source(source, &[entry])?;
        let fail = |s| MetalError::new("compute binding ABI", s);
        if layouts.is_empty() || layouts.len() > 31 {
            return Err(fail("invalid buffer count"));
        }
        let mut used = [false; 31];
        let mut words = 0usize;
        for b in layouts {
            if b.slot > 30 || b.words == 0 || used[usize::from(b.slot)] {
                return Err(fail("invalid or duplicate slot"));
            }
            used[usize::from(b.slot)] = true;
            words = words
                .checked_add(b.words)
                .ok_or_else(|| fail("buffer size overflow"))?;
        }
        if words > 16 * 1024 * 1024 {
            return Err(fail("buffer budget"));
        }
        let product = group
            .into_iter()
            .try_fold(1usize, |a, b| a.checked_mul(b))
            .filter(|&n| n > 0)
            .ok_or_else(|| fail("invalid group"))?;
        let limits = self.device.maxThreadsPerThreadgroup();
        if group[0] > limits.width || group[1] > limits.height || group[2] > limits.depth {
            return Err(fail("group dimension exceeds device"));
        }
        let (pipeline, _, _) = self.prepare_compute_pipeline(source, entry)?;
        if product > pipeline.maxTotalThreadsPerThreadgroup() {
            return Err(fail("group exceeds pipeline capacity"));
        }
        Ok(PreparedComputeBindings {
            pipeline,
            device: self.device.clone(),
            layouts: layouts.to_vec(),
            group,
        })
    }

    /// Dispatch whole groups and return completed writable buffers by slot.
    /// Every declared slot must be initialized with the exact declared size.
    /// No guest memory is modified or success published before completion.
    pub fn dispatch_compute_bindings(
        &self,
        prepared: &PreparedComputeBindings,
        groups: [usize; 3],
        inputs: &[(u8, &[u32])],
    ) -> Result<Vec<(u8, Vec<u32>)>, MetalError> {
        let fail = |s| MetalError::new("compute binding dispatch", s);
        if !std::ptr::eq(&*prepared.device, &*self.device) {
            return Err(fail("pipeline belongs to another device"));
        }
        let threads = groups
            .into_iter()
            .chain(prepared.group)
            .try_fold(1usize, |a, b| a.checked_mul(b))
            .filter(|&n| n > 0 && n <= 16 * 1024 * 1024)
            .ok_or_else(|| fail("dispatch budget"))?;
        let _ = threads;
        if inputs.len() != prepared.layouts.len() {
            return Err(fail("wrong binding count"));
        }
        for b in &prepared.layouts {
            let mut found = inputs.iter().filter(|(s, _)| *s == b.slot);
            let (_, data) = found.next().ok_or_else(|| fail("missing binding"))?;
            if found.next().is_some() || data.len() != b.words {
                return Err(fail("duplicate binding or extent mismatch"));
            }
        }
        let mut threadgroups = [0_u32; 3];
        for (checked, axis) in threadgroups.iter_mut().zip(groups) {
            *checked =
                u32::try_from(axis).map_err(|_| fail("dispatch axis does not fit in 32 bits"))?;
        }
        Self::validate_dispatch_counts(threadgroups, 0, 0, 0)?;
        autoreleasepool(|_| {
            let mut buffers = Vec::with_capacity(inputs.len());
            for &(slot, data) in inputs {
                buffers.push((slot, self.pooled_buffer(data)?));
            }
            // Unretained references: buffers are local and the completion
            // wait below happens before they are read back or returned to
            // the pool, so the command buffer need not retain them.
            let cmd = self
                .queue
                .commandBufferWithUnretainedReferences()
                .ok_or_else(|| fail("command buffer"))?;
            let enc = cmd.computeCommandEncoder().ok_or_else(|| fail("encoder"))?;
            enc.setComputePipelineState(&prepared.pipeline);
            for (slot, b) in &buffers {
                // SAFETY: validated slots and retained initialized buffers.
                unsafe {
                    enc.setBuffer_offset_atIndex(Some(b), 0, usize::from(*slot));
                }
            }
            let [width, height, depth] = groups;
            let [gw, gh, gd] = prepared.group;
            enc.dispatchThreadgroups_threadsPerThreadgroup(
                MTLSize {
                    width,
                    height,
                    depth,
                },
                MTLSize {
                    width: gw,
                    height: gh,
                    depth: gd,
                },
            );
            enc.endEncoding();
            complete_command(&cmd)?;
            let mut output = Vec::with_capacity(prepared.layouts.len());
            for layout in prepared.layouts.iter().filter(|l| l.writable) {
                let (_, b) = buffers
                    .iter()
                    .find(|(s, _)| *s == layout.slot)
                    .expect("validated binding");
                // SAFETY: GPU completed and shared allocation contains exactly
                // layout.words initialized u32 elements.
                let data = unsafe {
                    std::slice::from_raw_parts(b.contents().cast::<u32>().as_ptr(), layout.words)
                }
                .to_vec();
                output.push((layout.slot, data));
            }
            // Completion was checked and every writable buffer has been
            // copied out above, so none of these buffers is referenced by a
            // pending command; return them for reuse instead of deallocating.
            for (_, buffer) in buffers {
                self.release_pooled_buffer(buffer);
            }
            Ok(output)
        })
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    #[test]
    fn teardown_plan_classifies_entries() {
        use MTLCommandBufferStatus as S;
        // Terminal statuses may release the resources.
        assert_eq!(
            teardown_plan(true, S::Completed),
            TeardownPlan {
                open_gate: true,
                release: true
            }
        );
        assert_eq!(
            teardown_plan(false, S::Error),
            TeardownPlan {
                open_gate: false,
                release: true
            }
        );
        // Every non-terminal status keeps the gate open and leaks the
        // resources: Metal has not finished with them.
        for pending in [S::NotEnqueued, S::Enqueued, S::Committed, S::Scheduled] {
            assert_eq!(
                teardown_plan(true, pending),
                TeardownPlan {
                    open_gate: true,
                    release: false
                },
                "must leak on {pending:?}"
            );
        }
        // A submission without a gate is never signaled, whatever its status.
        for status in [S::Scheduled, S::Completed, S::Error] {
            assert!(!teardown_plan(false, status).open_gate);
        }
    }
}
