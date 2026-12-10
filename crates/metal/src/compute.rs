use std::collections::{BTreeMap, HashMap, VecDeque};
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
    MTLBarrierScope, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLCompileOptions, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLFunction, MTLGPUFamily, MTLLibrary,
    MTLMathFloatingPointFunctions, MTLMathMode, MTLOrigin, MTLPixelFormat, MTLRegion,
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
    MetalTextureBinding, PhoenixV366DepthDraw, PreparedBlendAttachment, PreparedDepthFormat,
    PreparedPipelineDesc, PreparedRenderPipeline, PreparedRenderTargetFormat,
};

const MAX_THREADS_PER_GROUP: usize = 64;
const MAX_GROUPS: usize = 64;
const MAX_GRID_WORDS: usize = MAX_GROUPS * MAX_THREADS_PER_GROUP;
const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_IN_FLIGHT: usize = 16;
/// Upper bound on dispatches packed into one command buffer.
const MAX_BATCH_COMMANDS: usize = 8;
const MAX_CACHED_PIPELINES: usize = 16;
const MAX_POOLED_BUFFERS: usize = MAX_IN_FLIGHT * 2;
const MAX_POOLED_BUFFER_BYTES: usize = 1024 * 1024;

type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;
type SharedBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;

struct CachedPipeline {
    source: Box<str>,
    entry: Box<str>,
    shader_validation: bool,
    pipeline: ComputePipeline,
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

/// A native Metal device and its command queue for the fixture ABI.
pub struct NativeCompute {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    submissions: Mutex<SubmissionTable>,
    // Idle shared buffers are recycled only after their command reaches a terminal state.
    buffer_pool: Mutex<BufferPool>,
    // Least recently used first. In-flight submissions retain their own reference.
    compute_pipelines: Mutex<VecDeque<CachedPipeline>>,
    // Prepared native render pipelines keyed by shader + attachment + blend + sample state.
    render_pipelines: Mutex<HashMap<render::PreparedPipelineKey, Arc<PreparedRenderPipeline>>>,
    // Optional persistent MTLBinaryArchive cache synchronized after compute_pipelines.
    binary_archive: Mutex<Option<crate::archive::PipelineBinaryArchive>>,
    // Number of buffer barriers encoded by the most recent successful batch.
    batch_barriers: AtomicUsize,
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
            let gpu_seconds = resources.command.GPUEndTime() - resources.command.GPUStartTime();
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
    destination: &mut [u32],
) {
    let buffer = outputs
        .get(slot)
        .unwrap_or_else(|| panic!("output slot {slot} has no buffer"));
    let word_count = word_counts
        .get(slot)
        .copied()
        .unwrap_or_else(|| panic!("output slot {slot} has no word count"));
    debug_assert_eq!(destination.len(), word_count);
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
    }
}

impl Drop for NativeCompute {
    fn drop(&mut self) {
        // Tokens can be abandoned (or forgotten) while their work is pending.
        // Open all remaining gates before draining the queue.
        let table = self
            .submissions
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for resources in table
            .entries
            .values()
            .filter_map(|entry| entry.resources.as_ref())
        {
            if let Some(gate) = &resources.gate {
                gate.setSignaledValue(1);
            }
        }
        for (_, entry) in std::mem::take(&mut table.entries) {
            if let Some(resources) = entry.resources {
                resources.command.waitUntilCompleted();
                if !is_terminal(resources.command.status()) {
                    // Preserve the resources if Metal unexpectedly returns before completion.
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
            Ok(Self {
                device,
                queue,
                submissions: Mutex::default(),
                buffer_pool: Mutex::default(),
                compute_pipelines: Mutex::default(),
                render_pipelines: Mutex::default(),
                binary_archive: Mutex::default(),
                batch_barriers: AtomicUsize::new(0),
            })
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
            let (pipeline, library_seconds, pipeline_seconds) =
                self.prepare_compute_pipeline(source, entry)?;
            let limit = self.pipeline_group_width_limit(&pipeline);
            let width = MAX_THREADS_PER_GROUP.min(word_count).min(limit);
            if width == 0 || word_count.div_ceil(width) > MAX_GROUPS {
                return Err(MetalError::new(
                    "dispatch_uma_words",
                    "device or pipeline would require too many threadgroups",
                ));
            }
            let command = self.queue.commandBuffer().ok_or_else(|| {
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
            complete_command(&command)?;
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
    pub fn attach_binary_archive(
        &self,
        archive: crate::archive::PipelineBinaryArchive,
    ) -> Result<(), MetalError> {
        let validation = crate::archive::current_shader_validation();
        if archive.shader_validation() != validation {
            return Err(MetalError::new(
                "attach_binary_archive",
                "binary archive shader validation mode does not match MTL_SHADER_VALIDATION",
            ));
        }
        let mut guard = self
            .binary_archive
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(archive);
        Ok(())
    }

    /// Detaches and returns the attached binary archive, if any.
    pub fn detach_binary_archive(&self) -> Option<crate::archive::PipelineBinaryArchive> {
        self.binary_archive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Atomically saves the attached binary archive to `path`, returning `Ok(None)`
    /// if no archive is attached.
    pub fn save_binary_archive(&self, path: &std::path::Path) -> Result<Option<u64>, MetalError> {
        let mut guard = self
            .binary_archive
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .as_mut()
            .map(|archive| archive.save_to_path(path))
            .transpose()
    }

    /// Returns telemetry for the currently attached binary archive, if any.
    pub fn binary_archive_stats(&self) -> Option<crate::archive::BinaryArchiveStats> {
        self.binary_archive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(crate::archive::PipelineBinaryArchive::stats)
    }

    /// Read an original synthetic BC1 subresource with a native Metal texture.
    ///
    /// The fixed compute kernel returns row-major RGBA8 texels. Each returned
    /// word stores red in the least significant byte and alpha in the highest.
    ///
    /// # Errors
    ///
    /// Returns an error if the subresource is invalid, exceeds the 4096-texel
    /// limit, BC texture compression is unavailable, or Metal execution fails.
    pub fn read_tiled_bc1(
        &self,
        tiled: &TiledBc1<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let (width, height) = tiled
            .mip_extent(mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let pixels = self.validate_bc_extent(width, height, "BC1")?;
        let blocks = tiled
            .linearize(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        self.read_bc_blocks(
            MTLPixelFormat::BC1_RGBA,
            &blocks,
            width.div_ceil(4) * 8,
            width,
            height,
            pixels,
        )
    }

    /// Sample a native Metal RGBA8 texture using a native Metal sampler on Apple Silicon GPU.
    ///
    /// Accepts normalized float UV coordinates.
    /// Executes an authored compute fixture sampling the texture at `[[texture(0)]]` using
    /// the sampler at `[[sampler(0)]]`, reading coordinates from `[[buffer(0)]]`, and writing
    /// row-major RGBA8 texels to `[[buffer(1)]]`.
    ///
    /// # Errors
    ///
    /// Returns an error if the number of sample points exceeds maximum allowable limits,
    /// or if Metal compilation, dispatch or completion fails.
    pub fn sample_rgba8(
        &self,
        texture: &crate::texture_pipeline::MetalRgba8Texture,
        sampler: &crate::sampler::MetalSampler,
        uv_coords: &[[f32; 2]],
    ) -> Result<Vec<u32>, MetalError> {
        const SAMPLER_KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void sample_rgba8(texture2d<float, access::sample> tex [[texture(0)]],
                         sampler s [[sampler(0)]],
                         device const float2 *coords [[buffer(0)]],
                         device uint *output [[buffer(1)]],
                         uint id [[thread_position_in_grid]]) {
    float4 color = tex.sample(s, coords[id], level(0.0f));
    uint4 channels = uint4(round(color * 255.0f));
    output[id] = channels.r | (channels.g << 8u) | (channels.b << 16u) | (channels.a << 24u);
}
"#;
        if uv_coords.is_empty() || uv_coords.len() > MAX_GRID_WORDS {
            return Err(MetalError::new(
                "sample bounds",
                format!(
                    "expected 1..={MAX_GRID_WORDS} sample points, got {}",
                    uv_coords.len()
                ),
            ));
        }

        let words: Vec<u32> = uv_coords
            .iter()
            .flat_map(|[u, v]| [u.to_bits(), v.to_bits()])
            .collect();

        validate_source(SAMPLER_KERNEL, &["sample_rgba8"])?;
        autoreleasepool(|_| {
            self.run(
                SAMPLER_KERNEL,
                "sample_rgba8",
                ComputeInput::SampledTexture {
                    texture: texture.raw(),
                    sampler: sampler.raw(),
                    coords: &words,
                },
            )
            .map(|profile| profile.output)
        })
    }

    /// Read a selected subresource from a validated pitched BC1 upload.
    ///
    /// Output matches [`Self::read_tiled_bc1`]. Metal receives the upload's
    /// block-row stride and reads only the selected level's logical blocks.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression, or Metal setup or execution failure.
    pub fn read_bc1_upload(
        &self,
        upload: &Bc1Upload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let pixels = self.validate_bc_extent(level.width, level.height, "BC1")?;
        self.read_bc_blocks(
            MTLPixelFormat::BC1_RGBA,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC2 or BC3 upload.
    ///
    /// The original 16-byte blocks go to a native `BC2_RGBA` or `BC3_RGBA`
    /// texture, and the output has the layout of [`Self::read_bc1_upload`].
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression, or Metal setup or execution failure.
    pub fn read_bc_alpha_upload(
        &self,
        upload: &BcAlphaUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, name) = match upload.format() {
            BcAlphaFormat::Bc2 => (MTLPixelFormat::BC2_RGBA, "BC2"),
            BcAlphaFormat::Bc3 => (MTLPixelFormat::BC3_RGBA, "BC3"),
        };
        let pixels = self.validate_bc_extent(level.width, level.height, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC4 or BC5 upload.
    ///
    /// The original blocks go to a native `BC4_R*` or `BC5_RG*` texture.
    /// Unsigned output has the layout of [`Self::read_bc1_upload`]. Signed
    /// output stores each channel, times 127 and rounded, as a two's-complement
    /// byte in the same order. Metal fills missing green and blue with 0 and
    /// alpha with 1.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression (operation `supportsBCTextureCompression`),
    /// or Metal setup or execution failure.
    pub fn read_bc_channel_upload(
        &self,
        upload: &BcChannelUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, name) = match upload.format() {
            BcChannelFormat::Bc4Unorm => (MTLPixelFormat::BC4_RUnorm, "BC4 UNORM"),
            BcChannelFormat::Bc4Snorm => (MTLPixelFormat::BC4_RSnorm, "BC4 SNORM"),
            BcChannelFormat::Bc5Unorm => (MTLPixelFormat::BC5_RGUnorm, "BC5 UNORM"),
            BcChannelFormat::Bc5Snorm => (MTLPixelFormat::BC5_RGSnorm, "BC5 SNORM"),
        };
        let pixels = self.validate_bc_extent(level.width, level.height, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            pixels,
        )
    }

    /// Read a selected subresource from a validated pitched BC6H or BC7 upload.
    ///
    /// The original 16-byte blocks go to a native `BC7_RGBAUnorm`,
    /// `BC6H_RGBUfloat` or `BC6H_RGBFloat` texture. BC7 output has the layout
    /// of [`Self::read_bc1_upload`], one word per texel. BC6H output has four
    /// words per texel, row-major: the red, green, blue and alpha channels as
    /// the GPU reads them, each as a binary32 bit pattern. Metal fills BC6H
    /// alpha with 1.0. A BC6H level therefore holds at most 1024 texels.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid layer or mip, out-of-policy size,
    /// unavailable BC compression (operation `supportsBCTextureCompression`),
    /// or Metal setup or execution failure.
    pub fn read_bptc_upload(
        &self,
        upload: &BptcUpload<'_>,
        layer: usize,
        mip: u32,
    ) -> Result<Vec<u32>, MetalError> {
        let level = upload
            .subresource(layer, mip)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        let (format, words_per_texel, name) = match upload.format() {
            BptcFormat::Bc6hUfloat => (
                MTLPixelFormat::BC6H_RGBUfloat,
                BC_FLOAT_WORDS,
                "BC6H UFLOAT",
            ),
            BptcFormat::Bc6hSfloat => {
                (MTLPixelFormat::BC6H_RGBFloat, BC_FLOAT_WORDS, "BC6H SFLOAT")
            }
            BptcFormat::Bc7Unorm => (MTLPixelFormat::BC7_RGBAUnorm, 1, "BC7 UNORM"),
        };
        let words = self.validate_bc_words(level.width, level.height, words_per_texel, name)?;
        self.read_bc_blocks(
            format,
            level.bytes,
            level.row_pitch,
            level.width,
            level.height,
            words,
        )
    }

    /// [`Self::validate_bc_words`] for formats read back as one word per texel.
    fn validate_bc_extent(
        &self,
        width: usize,
        height: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        self.validate_bc_words(width, height, 1, name)
    }

    /// Checks the level's size against the dispatch limit and the device's
    /// BC support, and returns the number of output words.
    fn validate_bc_words(
        &self,
        width: usize,
        height: usize,
        words_per_texel: usize,
        name: &str,
    ) -> Result<usize, MetalError> {
        let limit = MAX_GRID_WORDS / words_per_texel;
        let pixels = width
            .checked_mul(height)
            .filter(|pixels| (1..=limit).contains(pixels))
            .ok_or_else(|| {
                MetalError::new("texture bounds", format!("expected 1..={limit} texels"))
            })?;
        if !self.device.supportsBCTextureCompression() {
            return Err(MetalError::new(
                MetalError::BC_UNAVAILABLE,
                format!("{name} is unavailable"),
            ));
        }
        Ok(pixels * words_per_texel)
    }

    fn read_bc_blocks(
        &self,
        format: MTLPixelFormat,
        blocks: &[u8],
        row_pitch: usize,
        width: usize,
        height: usize,
        words: usize,
    ) -> Result<Vec<u32>, MetalError> {
        autoreleasepool(|_| {
            // SAFETY: The positive bounded dimensions and supported BC format
            // describe a 2D texture with just its base level.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format, width, height, false,
                )
            };
            descriptor.setStorageMode(MTLStorageMode::Shared);
            descriptor.setUsage(MTLTextureUsage::ShaderRead);
            let texture = self
                .device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| {
                    MetalError::new("newTextureWithDescriptor", "BC allocation failed")
                })?;
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            // Apple documents a zero stride for a single compressed block row.
            let bytes_per_row = if height <= 4 { 0 } else { row_pitch };
            // SAFETY: The region spans the whole level, including any partial
            // edge block. Both callers validate that the input holds all rows
            // of complete blocks of this format at the supplied, block-aligned
            // stride.
            unsafe {
                texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    0,
                    NonNull::from(blocks).cast(),
                    bytes_per_row,
                );
            }
            let (source, entry) =
                if format == MTLPixelFormat::BC4_RSnorm || format == MTLPixelFormat::BC5_RGSnorm {
                    (BC_SNORM_READBACK, "read_bc_snorm")
                } else if format == MTLPixelFormat::BC6H_RGBUfloat
                    || format == MTLPixelFormat::BC6H_RGBFloat
                {
                    (BC_FLOAT_READBACK, "read_bc_float")
                } else {
                    (BC_READBACK, "read_bc")
                };
            self.run(source, entry, ComputeInput::Texture(&texture, words))
                .map(|profile| profile.output)
        })
    }

    /// Run trusted MSL with read-only words at buffer 0 and output words at buffer 1.
    ///
    /// The kernel must use one invocation per word and restrict its memory accesses
    /// to these bindings and ranges. Run this inside a child process with a wall
    /// deadline. The backend caps resources and dispatch size but does not verify
    /// the MSL, its control flow, or its termination.
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource setup,
    /// dispatch or completion failure.
    pub fn run_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        self.run_words_profiled(source, entry, input)
            .map(|profile| profile.output)
    }

    /// Run trusted MSL under the flat memory contract: the output aperture is
    /// four times the dispatch width, zero-initialized before the dispatch,
    /// matching `xenora_ref`'s flat memory model. The bounds, completion and
    /// trusted-kernel requirements of [`Self::run_words`] apply.
    ///
    /// # Errors
    ///
    /// Same error policy as [`Self::run_words`].
    pub fn run_words_flat(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::FlatWords(input), None)
                .map(|profile| profile.output)
        })
    }

    /// Run trusted MSL with the output buffer zero-initialized instead of the
    /// diagnostic poison fill used by [`Self::run_words`].
    ///
    /// This entry point is for trusted kernels whose documented memory model
    /// includes readable or atomically updated output memory with a defined
    /// initial value. It has the same bounds and completion requirements.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::run_words`].
    pub fn run_words_zeroed(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::WordsZeroed(input), None)
                .map(|profile| profile.output)
        })
    }

    /// Run a compiled gfx1030 kernel that performs integer-coordinate typed
    /// reads from a bound RGBA8 texture. The input's T# is validated against
    /// the texture; unlike sampling there is no sampler or runtime fault word.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a descriptor/binding mismatch,
    /// compilation, resource setup, dispatch or completion failure.
    pub fn run_words_typed_image(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_resource_binding(input, texture)?;
        autoreleasepool(|_| {
            self.run_sized(
                source,
                entry,
                ComputeInput::WordsImage {
                    words: input,
                    texture: texture.raw(),
                },
                None,
            )
            .map(|result| result.output)
        })
    }

    /// Run a compiled gfx1030 kernel that performs integer-coordinate typed
    /// writes to a bound RGBA8 texture. The input's T# is validated against the
    /// texture. The kernel takes a zeroed fault word at `[[buffer(2)]]`; a
    /// nonzero word after completion means an active lane stored outside the
    /// bounded resource or used non-finite data, and the output is discarded.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a descriptor/binding mismatch,
    /// compilation, resource setup, dispatch or completion failure, or a
    /// typed-store domain fault.
    pub fn run_words_typed_image_store(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_resource_binding(input, texture)?;
        autoreleasepool(|_| {
            let fault = self.new_buffer(&[0])?;
            let output = self
                .run_sized(
                    source,
                    entry,
                    ComputeInput::WordsImageStore {
                        words: input,
                        texture: texture.raw(),
                        fault: &fault,
                    },
                    None,
                )?
                .output;
            // SAFETY: run_sized returned after the command buffer completed, so
            // the GPU no longer writes the live, one-word shared buffer.
            let flags = unsafe { fault.contents().cast::<u32>().as_ptr().read() };
            image_store_domain_result(flags)?;
            Ok(output)
        })
    }

    /// Run trusted MSL that also samples a bound RGBA8 texture and sampler.
    ///
    /// The input words reach `[[buffer(0)]]`, the output `[[buffer(1)]]`, and
    /// the validated texture and sampler `[[texture(0)]]` and `[[sampler(0)]]`.
    /// The bounds, completion and trusted-kernel requirements of
    /// [`Self::run_words`] apply. The kernel also takes a zeroed fault word at
    /// `[[buffer(2)]]`; a nonzero word after completion means an active lane
    /// sampled outside the supported domain, and the output is discarded.
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource
    /// setup, dispatch or completion failure, and when an active lane's
    /// explicit LOD is not a whole mip level or a coordinate is NaN or
    /// infinite (the cases the CPU reference refuses).
    pub fn run_words_sampled(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
        sampler: &crate::sampler::MetalSampler,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        validate_image_binding(input, texture, sampler)?;
        autoreleasepool(|_| {
            let fault = self.new_buffer(&[0])?;
            let output = self
                .run_sized(
                    source,
                    entry,
                    ComputeInput::WordsSampled {
                        words: input,
                        texture: texture.raw(),
                        sampler: sampler.raw(),
                        fault: &fault,
                    },
                    None,
                )?
                .output;
            // SAFETY: run_sized returned after the command buffer completed, so
            // the GPU no longer writes the live, one-word shared buffer.
            let flags = unsafe { fault.contents().cast::<u32>().as_ptr().read() };
            sample_domain_result(flags)?;
            Ok(output)
        })
    }

    /// Resolve a synthetic guest input view and run the trusted fixture kernel.
    ///
    /// The validated word range is copied into its own Metal buffer at slot zero.
    /// Slot one receives a separate output buffer with the same number of words.
    /// The trusted-kernel requirements of [`Self::run_words`] also apply here.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported bindings or formats, invalid handles or
    /// ranges, or any error from [`Self::run_words`].
    pub fn run_guest_words(
        &self,
        source: &str,
        entry: &str,
        resources: &[GuestBuffer<'_>],
        view: GuestBufferView,
    ) -> Result<Vec<u32>, MetalError> {
        if view.binding != 0 {
            return Err(MetalError::new(
                "guest buffer binding",
                "expected input slot 0",
            ));
        }
        let buffer = resources
            .get(view.handle)
            .ok_or_else(|| MetalError::new("guest buffer handle", "handle is not in the table"))?;
        if buffer.format != GuestBuffer::U32_LE {
            return Err(MetalError::new("guest buffer format", "expected U32_LE"));
        }
        let word_size = size_of::<u32>();
        if !view.byte_offset.is_multiple_of(word_size)
            || !view.byte_len.is_multiple_of(word_size)
            || !(1..=MAX_GRID_WORDS).contains(&(view.byte_len / word_size))
        {
            return Err(MetalError::new(
                "guest buffer bounds",
                format!("expected an aligned range of 1..={MAX_GRID_WORDS} words"),
            ));
        }
        let bytes = view
            .byte_offset
            .checked_add(view.byte_len)
            .and_then(|end| buffer.bytes.get(view.byte_offset..end))
            .ok_or_else(|| MetalError::new("guest buffer bounds", "range exceeds the resource"))?;
        let words: Vec<_> = bytes
            .as_chunks::<{ size_of::<u32>() }>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        self.run_words(source, entry, &words)
    }

    /// Run trusted MSL and report the measured compilation and execution stages.
    ///
    /// Applies the same bounds and completion checks as [`Self::run_words`].
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource setup,
    /// dispatch or completion failure.
    pub fn run_words_profiled(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<RunProfile, MetalError> {
        self.run_profiled_words(source, entry, input, None)
    }

    /// Submit trusted MSL with read-only words at buffer 0 and output words at buffer 1.
    ///
    /// The trusted-kernel requirements of [`Self::run_words`] apply.
    /// Use [`Self::wait`] to collect the result.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input or source, compilation or dispatch
    /// setup failure, or a full in-flight table.
    pub fn submit_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Submission<'_>, MetalError> {
        autoreleasepool(|_| {
            let host_start = self.begin_submission();
            validate_words(source, entry, input)?;
            self.submit_sized(
                source,
                entry,
                ComputeInput::Words(input),
                None,
                None,
                host_start,
            )
        })
    }

    #[doc(hidden)]
    pub fn submit_words_gated(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<(Submission<'_>, SubmissionGate), MetalError> {
        autoreleasepool(|_| {
            let host_start = self.begin_submission();
            validate_words(source, entry, input)?;
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "gate creation failed"))?;
            let submission = self.submit_sized(
                source,
                entry,
                ComputeInput::Words(input),
                None,
                Some(&event),
                host_start,
            )?;
            Ok((submission, SubmissionGate { event }))
        })
    }

    /// Submit independent or intentionally ordered compute commands in one command buffer.
    ///
    /// Each tuple is `(source, entry, input, output_slot)`. Distinct slots are
    /// independent and receive their own output buffers; a reused slot shares
    /// one output buffer. A buffer-scope barrier is encoded between consecutive
    /// dispatches, including across shared slots, so a later dispatch can read
    /// an earlier write. Slots must be below the batch length. The trusted-kernel
    /// requirements of [`Self::submit_words`] apply to every command. Use
    /// [`Self::wait_batch`] with the returned token to collect every output.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty or oversized batch, an invalid output
    /// slot, a per-command validation failure, resource or encoding failure, or
    /// a full in-flight or queued-command table.
    pub fn submit_words_batch(
        &self,
        commands: &[(&str, &str, &[u32], usize)],
    ) -> Result<Submission<'_>, MetalError> {
        autoreleasepool(|_| {
            let specs: Vec<BatchCommandSpec<'_>> = commands
                .iter()
                .map(|&(source, entry, input, output_slot)| BatchCommandSpec {
                    source,
                    entry,
                    input,
                    output_slot,
                })
                .collect();
            self.submit_words_batch_inner(&specs, None)
        })
    }

    #[doc(hidden)]
    pub fn submit_words_batch_gated(
        &self,
        commands: &[(&str, &str, &[u32], usize)],
    ) -> Result<(Submission<'_>, SubmissionGate), MetalError> {
        autoreleasepool(|_| {
            let specs: Vec<BatchCommandSpec<'_>> = commands
                .iter()
                .map(|&(source, entry, input, output_slot)| BatchCommandSpec {
                    source,
                    entry,
                    input,
                    output_slot,
                })
                .collect();
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "gate creation failed"))?;
            let submission = self.submit_words_batch_inner(&specs, Some(&event))?;
            Ok((submission, SubmissionGate { event }))
        })
    }

    fn submit_words_batch_inner(
        &self,
        commands: &[BatchCommandSpec<'_>],
        gate: Option<&ProtocolObject<dyn MTLSharedEvent>>,
    ) -> Result<Submission<'_>, MetalError> {
        let host_start = self.begin_submission();
        if commands.is_empty() || commands.len() > MAX_BATCH_COMMANDS {
            return Err(MetalError::new(
                "batch bounds",
                format!("expected 1..={MAX_BATCH_COMMANDS} commands"),
            ));
        }
        for (index, command) in commands.iter().enumerate() {
            validate_words(command.source, command.entry, command.input)?;
            if command.output_slot >= commands.len() {
                return Err(MetalError::new(
                    "batch output slot",
                    format!(
                        "command {index} names slot {}, outside 0..{}",
                        command.output_slot,
                        commands.len()
                    ),
                ));
            }
        }
        self.submissions().check_batch_capacity(commands.len())?;

        let mut pipelines = Vec::with_capacity(commands.len());
        let mut widths = Vec::with_capacity(commands.len());
        let mut build_times = Vec::with_capacity(commands.len());
        for command in commands {
            let (pipeline, library_seconds, pipeline_seconds) =
                self.prepare_compute_pipeline(command.source, command.entry)?;
            let limit = self.pipeline_group_width_limit(&pipeline);
            let width = MAX_THREADS_PER_GROUP.min(command.input.len()).min(limit);
            if width == 0 || command.input.len().div_ceil(width) > MAX_GROUPS {
                return Err(MetalError::new(
                    "dispatch bounds",
                    "device or pipeline would require too many groups",
                ));
            }
            pipelines.push(pipeline);
            widths.push(width);
            build_times.push((library_seconds, pipeline_seconds));
        }

        let slot_count = commands
            .iter()
            .map(|command| command.output_slot)
            .max()
            .expect("a nonempty batch has a maximum slot")
            + 1;
        let mut slot_words = vec![0_usize; slot_count];
        for command in commands {
            let words = &mut slot_words[command.output_slot];
            *words = (*words).max(command.input.len());
        }
        for &words in &slot_words {
            let byte_len = words.checked_mul(size_of::<u32>()).ok_or_else(|| {
                MetalError::new("buffer bounds", "batch output byte count overflowed")
            })?;
            if byte_len > self.device.maxBufferLength() {
                return Err(MetalError::new(
                    "buffer bounds",
                    "batch output exceeds device buffer limit",
                ));
            }
        }

        let alloc_start = Instant::now();
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut inputs = Vec::with_capacity(commands.len());
        for command in commands {
            match pool.acquire(&self.device, command.input) {
                Ok(buffer) => inputs.push(Some(buffer)),
                Err(error) => {
                    for input in inputs.into_iter().flatten() {
                        pool.release(input);
                    }
                    return Err(error);
                }
            }
        }
        let poison: Vec<Vec<u32>> = slot_words
            .iter()
            .map(|&words| vec![0xA5A5_A5A5; words])
            .collect();
        let mut outputs = Vec::with_capacity(slot_count);
        for words in &poison {
            match pool.acquire(&self.device, words) {
                Ok(buffer) => outputs.push(buffer),
                Err(error) => {
                    for input in inputs.into_iter().flatten() {
                        pool.release(input);
                    }
                    for output in outputs {
                        pool.release(output);
                    }
                    return Err(error);
                }
            }
        }
        let alloc_seconds = alloc_start.elapsed().as_secs_f64();
        drop(pool);

        let mut table = self.submissions();
        if let Err(error) = table.check_batch_capacity(commands.len()) {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
            return Err(error);
        }
        let id = table.next_id;
        table.next_id = match id.checked_add(1) {
            Some(next) => next,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                return Err(MetalError::new("submission", "submission ids exhausted"));
            }
        };
        let command = match self.queue.commandBufferWithUnretainedReferences() {
            Some(command) => command,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                return Err(MetalError::new(
                    "commandBuffer",
                    "command buffer creation failed",
                ));
            }
        };
        if let Some(gate) = gate {
            command.encodeWaitForEvent_value(gate.as_ref(), 1);
        }

        let encode_start = Instant::now();
        let encoder = match command.computeCommandEncoder() {
            Some(encoder) => encoder,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                return Err(MetalError::new(
                    "computeCommandEncoder",
                    "compute encoder creation failed",
                ));
            }
        };
        for (index, fixture) in commands.iter().enumerate() {
            encoder.setComputePipelineState(&pipelines[index]);
            // SAFETY: Every input and output slot is live, initialized and
            // allocated by this device. Each kernel reads buffer zero and
            // writes buffer one at offset zero; the barrier does not release
            // ownership of either buffer.
            unsafe {
                encoder.setBuffer_offset_atIndex(inputs[index].as_deref(), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(&outputs[fixture.output_slot]), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(
                size(fixture.input.len()),
                size(widths[index]),
            );
            if index + 1 < commands.len() {
                if !encoder.respondsToSelector(sel!(memoryBarrierWithScope:)) {
                    drop(table);
                    self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                    return Err(MetalError::new(
                        "memoryBarrierWithScope",
                        "this Metal runtime lacks compute buffer barriers",
                    ));
                }
                encoder.memoryBarrierWithScope(MTLBarrierScope::Buffers);
            }
        }
        encoder.endEncoding();
        let encode_seconds = encode_start.elapsed().as_secs_f64();
        self.batch_barriers
            .store(commands.len() - 1, Ordering::Relaxed);

        let resources = InFlightResources {
            command,
            _pipelines: pipelines,
            _inputs: inputs,
            outputs,
            _texture: None,
            _sampler: None,
            _fault: None,
            gate: gate.map(Message::retain),
            word_counts: slot_words,
            output_slots: commands.iter().map(|c| c.output_slot).collect(),
        };
        let profiles = commands
            .iter()
            .zip(&resources.output_slots)
            .zip(&build_times)
            .map(
                |((_fixture, slot), (library_seconds, pipeline_seconds))| RunProfile {
                    library_seconds: *library_seconds,
                    pipeline_seconds: *pipeline_seconds,
                    gpu_seconds: 0.0,
                    host_seconds: 0.0,
                    alloc_seconds,
                    encode_seconds: 0.0,
                    commit_seconds: 0.0,
                    wait_seconds: 0.0,
                    readback_seconds: 0.0,
                    output: vec![0; resources.word_counts[*slot]],
                },
            )
            .collect();
        let mut batch = BatchProfile {
            commands: profiles,
            gpu_seconds: 0.0,
            host_seconds: 0.0,
            encode_seconds,
            commit_seconds: 0.0,
            wait_seconds: 0.0,
            readback_seconds: 0.0,
        };
        let commit_start = Instant::now();
        resources.command.commit();
        let commit_seconds = commit_start.elapsed().as_secs_f64();
        batch.commit_seconds = commit_seconds;
        table.entries.insert(
            id,
            SubmissionEntry {
                resources: Some(resources),
                result: Ok(SubmissionResult::Batch(batch)),
                host_start,
                command_count: commands.len(),
                abandoned: false,
                waiting: false,
            },
        );
        Ok(Submission { context: self, id })
    }

    /// Wait for this context's submission and return its readback and timings.
    ///
    /// # Errors
    ///
    /// Returns an error for a token from another context, a batch token, an
    /// unknown submission, or a Metal completion failure.
    pub fn wait(&self, submission: Submission<'_>) -> Result<RunProfile, MetalError> {
        if !std::ptr::eq(self, submission.context) {
            return Err(MetalError::new(
                "submission",
                "token belongs to another context",
            ));
        }
        autoreleasepool(|_| {
            let id = submission.id;
            std::mem::forget(submission);
            let (result, host_seconds) = self.take_result(id)?;
            self.retire_completed();
            let SubmissionResult::Single(mut profile) = result else {
                return Err(MetalError::new("submission", "token belongs to a batch"));
            };
            if let Some(host_seconds) = host_seconds {
                profile.host_seconds = host_seconds;
            }
            Ok(profile)
        })
    }

    /// Wait for this context's batch and return one profile per command.
    ///
    /// The returned profiles are in submission order. Because one command
    /// buffer carries the batch, its whole-buffer timings are repeated in each
    /// profile's `gpu_seconds`, `host_seconds`, `encode_seconds`,
    /// `commit_seconds`, `wait_seconds` and `readback_seconds` fields. The
    /// `output` field is read from that command's output slot after the whole
    /// batch completes, so commands sharing a slot see its final contents.
    ///
    /// # Errors
    ///
    /// Returns an error for a token from another context, a single-submission
    /// token, an unknown batch, or a Metal completion failure.
    pub fn wait_batch(&self, submission: Submission<'_>) -> Result<Vec<RunProfile>, MetalError> {
        if !std::ptr::eq(self, submission.context) {
            return Err(MetalError::new(
                "submission",
                "token belongs to another context",
            ));
        }
        autoreleasepool(|_| {
            let id = submission.id;
            std::mem::forget(submission);
            let (result, host_seconds) = self.take_result(id)?;
            self.retire_completed();
            let SubmissionResult::Batch(batch) = result else {
                return Err(MetalError::new(
                    "submission",
                    "token belongs to a single dispatch",
                ));
            };
            let BatchProfile {
                mut commands,
                gpu_seconds,
                host_seconds: batch_host_seconds,
                encode_seconds,
                commit_seconds,
                wait_seconds,
                readback_seconds,
                ..
            } = batch;
            let host_seconds = host_seconds.unwrap_or(batch_host_seconds);
            for profile in &mut commands {
                profile.gpu_seconds = gpu_seconds;
                profile.host_seconds = host_seconds;
                profile.encode_seconds = encode_seconds;
                profile.commit_seconds = commit_seconds;
                profile.wait_seconds = wait_seconds;
                profile.readback_seconds = readback_seconds;
            }
            Ok(commands)
        })
    }

    fn take_result(&self, id: u64) -> Result<(SubmissionResult, Option<f64>), MetalError> {
        let unknown = || MetalError::new("submission", "unknown submission id");
        let command = {
            let mut table = self.submissions();
            let entry = table.entries.get_mut(&id).ok_or_else(unknown)?;
            entry.resources.as_ref().map(|resources| {
                entry.waiting = true;
                resources.command.clone()
            })
        };
        let wait_seconds = command.map_or(0.0, |command| {
            // Keep the table available to other submitters while Metal waits.
            let start = Instant::now();
            command.waitUntilCompleted();
            start.elapsed().as_secs_f64()
        });

        let (mut result, host_seconds, retired) = {
            let mut table = self.submissions();
            let entry = table.entries.get_mut(&id).ok_or_else(unknown)?;
            entry.waiting = false;
            let mut retired = None;
            let host_seconds = if let Some(resources) = &entry.resources {
                let status = resources.command.status();
                if !is_terminal(status) {
                    entry.abandoned = true;
                    check_command_status(&resources.command, status)?;
                }
                retired = entry.retire(status);
                None
            } else {
                Some(entry.host_start.elapsed().as_secs_f64())
            };
            let result = table.entries.remove(&id).ok_or_else(unknown)?.result;
            (result, host_seconds, retired)
        };
        if let Some(buffers) = retired {
            self.recycle_buffers(vec![buffers]);
        }
        match &mut result {
            Ok(SubmissionResult::Single(profile)) => profile.wait_seconds = wait_seconds,
            Ok(SubmissionResult::Batch(batch)) => batch.wait_seconds = wait_seconds,
            Err(..) => {}
        }
        Ok((result?, host_seconds))
    }

    /// Run trusted MSL with an explicit one-dimensional threadgroup width.
    ///
    /// The grid still contains one invocation per input word. The requested width
    /// is passed to Metal even when the grid is smaller or ends in a partial group.
    /// The trusted-kernel requirements of [`Self::run_words`] apply.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::run_words_profiled`], with dispatch
    /// bounds evaluated using this width. Zero and widths above the device or
    /// pipeline limit are rejected.
    pub fn run_words_with_group_width(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        width: usize,
    ) -> Result<RunProfile, MetalError> {
        self.run_profiled_words(source, entry, input, Some(width))
    }

    /// Run a trusted four-word-per-invocation Wave64 prepass with an exact
    /// threadgroup width. Input includes all padded lanes. Callers must validate
    /// the returned execution status or finite vertex positions before use.
    pub fn run_words_flat_with_group_width(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        width: usize,
    ) -> Result<Vec<u32>, MetalError> {
        validate_words(source, entry, input)?;
        if width != 64 || input.is_empty() || input.len() % 64 != 0 {
            return Err(MetalError::new(
                "wave64 prepass",
                "expected complete 64-lane workgroups",
            ));
        }
        autoreleasepool(|_| {
            self.run_sized(source, entry, ComputeInput::FlatWords(input), Some(width))
                .map(|profile| profile.output)
        })
    }

    /// Find or compile the kernel and report the smaller of the device and pipeline width limits.
    ///
    /// Input size and threadgroup count are checked separately at dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error if source validation, compilation or pipeline setup fails.
    pub fn max_group_width(&self, source: &str, entry: &str) -> Result<usize, MetalError> {
        validate_source(source, &[entry])?;
        autoreleasepool(|_| {
            let (pipeline, _, _) = self.prepare_compute_pipeline(source, entry)?;
            Ok(self.pipeline_group_width_limit(&pipeline))
        })
    }

    /// Execute a trusted generated resource kernel using an explicit narrow
    /// ABI: fault buffer 0, read-only input buffer 1, writable texture 0.
    /// Exactly 64 lanes, independently bounded; no guest command state inferred.
    pub fn phoenix_v18_dispatch_resource_wave64(
        &self,
        source: &str,
        input: &[u32],
        texture: &crate::texture_pipeline::MetalRgba8Texture,
    ) -> Result<Vec<u32>, MetalError> {
        let entry = "phoenix_native_resources_v15";
        validate_source(source, &[entry])?;
        if input.len() < 4 || input.len() > 16384 {
            return Err(MetalError::new("resource dispatch", "input bounds"));
        }
        autoreleasepool(|_| {
            let (p, _, _) = self.prepare_compute_pipeline(source, entry)?;
            if self.pipeline_group_width_limit(&p) < 64 {
                return Err(MetalError::new(
                    "resource dispatch",
                    "Wave64 width unsupported",
                ));
            }
            let data = self.new_buffer(input)?;
            let fault = self.new_buffer(&[u32::MAX; 64])?;
            let cmd = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("resource dispatch", "command buffer"))?;
            let enc = cmd
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("resource dispatch", "compute encoder"))?;
            enc.setComputePipelineState(&p);
            // SAFETY: explicit caller ABI, retained buffers and texture, exact group width.
            unsafe {
                enc.setBuffer_offset_atIndex(Some(&fault), 0, 0);
                enc.setBuffer_offset_atIndex(Some(&data), 0, 1);
                enc.setTexture_atIndex(Some(texture.raw()), 0);
            }
            enc.dispatchThreads_threadsPerThreadgroup(size(64), size(64));
            enc.endEncoding();
            complete_command(&cmd)?;
            // SAFETY: the 64-word shared buffer is live and GPU completion was checked.
            let result =
                unsafe { std::slice::from_raw_parts(fault.contents().cast::<u32>().as_ptr(), 64) }
                    .to_vec();
            if result.iter().any(|&x| x != 0) {
                return Err(MetalError::new(
                    "resource dispatch",
                    format!(
                        "{} shader fault lanes",
                        result.iter().filter(|&&x| x != 0).count()
                    ),
                ));
            }
            Ok(result)
        })
    }

    /// Native singleton texture sampler witness, taking an explicit snapshot.
    /// No inference of guest shader bindings or sampler state is performed.
    pub fn phoenix_v21_sample_singletons(
        &self,
        dimension: u32,
        pixels: &[[u8; 4]],
    ) -> Result<Vec<u32>, MetalError> {
        use objc2_metal::MTLTextureType;
        let n = pixels.len();
        if !(2..=64).contains(&n)
            || !match dimension {
                5 => true,
                9 => n == 6,
                10 => n >= 12 && n % 6 == 0,
                _ => false,
            }
        {
            return Err(MetalError::new("singleton array", "unsupported view shape"));
        }
        autoreleasepool(|_| {
            let desc = MTLTextureDescriptor::new();
            desc.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
            desc.setTextureType(match dimension {
                5 => MTLTextureType::Type2DArray,
                9 => MTLTextureType::TypeCube,
                _ => MTLTextureType::TypeCubeArray,
            });
            // SAFETY: 1x1, one mip, array length consistent with type and bound.
            unsafe {
                desc.setWidth(1);
                desc.setHeight(1);
                desc.setArrayLength(if dimension == 5 { n } else { n / 6 });
            }
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setResourceOptions(MTLResourceOptions::StorageModeShared);
            desc.setUsage(MTLTextureUsage::ShaderRead);
            let texture = self
                .device
                .newTextureWithDescriptor(&desc)
                .ok_or_else(|| MetalError::new("singleton array", "native texture allocation"))?;
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            };
            for (i, pixel) in pixels.iter().enumerate() {
                // SAFETY: exact one RGBA8 texel per valid face/array slice.
                unsafe {
                    texture.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                        region,
                        0,
                        i,
                        NonNull::from(pixel).cast(),
                        4,
                        4,
                    );
                }
            }
            let (ty, expr) = match dimension {
                5 => (
                    "texture2d_array<float>",
                    "tex.sample(s,float2(0.5f),gid,level(0.0f))",
                ),
                9 => (
                    "texturecube<float>",
                    "tex.sample(s,dir[gid%6u],level(0.0f))",
                ),
                _ => (
                    "texturecube_array<float>",
                    "tex.sample(s,dir[gid%6u],gid/6u,level(0.0f))",
                ),
            };
            let source = format!(
                "#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_v21_sample(device uint* out [[buffer(0)]], {ty} tex [[texture(0)]],uint gid [[thread_position_in_grid]]) {{ constexpr sampler s(coord::normalized,address::clamp_to_edge,filter::nearest); const float3 dir[6]={{float3(1,0,0),float3(-1,0,0),float3(0,1,0),float3(0,-1,0),float3(0,0,1),float3(0,0,-1)}}; uint4 p=uint4(round(clamp({expr},0.0f,1.0f)*255.0f)); out[gid]=p.x|(p.y<<8)|(p.z<<16)|(p.w<<24); }}"
            );
            let (pipe, _, _) = self.prepare_compute_pipeline(&source, "phoenix_v21_sample")?;
            let result = self.new_buffer(&vec![0u32; n])?;
            let cmd = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("singleton array", "command buffer"))?;
            let enc = cmd
                .computeCommandEncoder()
                .ok_or_else(|| MetalError::new("singleton array", "encoder"))?;
            enc.setComputePipelineState(&pipe);
            unsafe {
                enc.setBuffer_offset_atIndex(Some(&result), 0, 0);
                enc.setTexture_atIndex(Some(&texture), 0);
            }
            let width = n.min(self.pipeline_group_width_limit(&pipe));
            if width == 0 {
                return Err(MetalError::new("singleton array", "group width"));
            }
            enc.dispatchThreads_threadsPerThreadgroup(size(n), size(width));
            enc.endEncoding();
            complete_command(&cmd)?;
            Ok(
                unsafe { std::slice::from_raw_parts(result.contents().cast::<u32>().as_ptr(), n) }
                    .to_vec(),
            )
        })
    }

    fn run_profiled_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| self.run_sized(source, entry, ComputeInput::Words(input), group_width))
    }

    fn run(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
    ) -> Result<RunProfile, MetalError> {
        self.run_sized(source, entry, input, None)
    }

    /// [`Self::run`] with an optional explicit threadgroup width; `None` keeps
    /// the default sizing.
    fn run_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        let host_start = self.begin_submission();
        self.wait(self.submit_sized(source, entry, input, group_width, None, host_start)?)
    }

    fn submit_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
        gate: Option<&ProtocolObject<dyn MTLSharedEvent>>,
        host_start: Instant,
    ) -> Result<Submission<'_>, MetalError> {
        self.submissions().check_capacity()?;
        let (pipeline, library_seconds, pipeline_seconds) =
            self.prepare_compute_pipeline(source, entry)?;

        let limit = self.pipeline_group_width_limit(&pipeline);
        let width = match group_width {
            Some(width) if (1..=limit).contains(&width) => width,
            Some(width) => {
                return Err(MetalError::new(
                    "threadgroup width",
                    format!("expected a nonzero width at most {limit}, got {width}"),
                ));
            }
            None => MAX_THREADS_PER_GROUP.min(input.len()).min(limit),
        };
        if width == 0 || input.len().div_ceil(width) > MAX_GROUPS {
            return Err(MetalError::new(
                "dispatch bounds",
                "device or pipeline would require too many groups",
            ));
        }

        let flat = matches!(input, ComputeInput::FlatWords(_));
        let output_word_count = input.len() * if flat { 4 } else { 1 };
        let byte_len = output_word_count * size_of::<u32>();
        if byte_len > self.device.maxBufferLength() {
            return Err(MetalError::new(
                "buffer bounds",
                "fixture exceeds device buffer limit",
            ));
        }
        let alloc_start = Instant::now();
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut input_buffer = match input {
            ComputeInput::Words(words)
            | ComputeInput::WordsZeroed(words)
            | ComputeInput::FlatWords(words) => Some(pool.acquire(&self.device, words)?),
            ComputeInput::SampledTexture { coords, .. } => {
                Some(pool.acquire(&self.device, coords)?)
            }
            ComputeInput::WordsImage { words, .. }
            | ComputeInput::WordsImageStore { words, .. }
            | ComputeInput::WordsSampled { words, .. } => Some(pool.acquire(&self.device, words)?),
            ComputeInput::Texture(..) => None,
        };
        let words = if flat || matches!(input, ComputeInput::WordsZeroed(_)) {
            vec![0; output_word_count]
        } else {
            vec![0xA5A5_A5A5; input.len()]
        };
        let output_buffer = match pool.acquire(&self.device, &words) {
            Ok(buffer) => buffer,
            Err(error) => {
                if let Some(input) = input_buffer.take() {
                    pool.release(input);
                }
                return Err(error);
            }
        };
        let alloc_seconds = alloc_start.elapsed().as_secs_f64();
        drop(pool);
        let mut table = self.submissions();
        if let Err(error) = table.check_capacity() {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers {
                inputs: vec![input_buffer],
                outputs: vec![output_buffer],
            }]);
            return Err(error);
        }
        let id = table.next_id;
        table.next_id = match id.checked_add(1) {
            Some(next) => next,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new("submission", "submission ids exhausted"));
            }
        };
        let encode_start = Instant::now();
        let command = match self.queue.commandBufferWithUnretainedReferences() {
            Some(command) => command,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "commandBuffer",
                    "command buffer creation failed",
                ));
            }
        };
        if let Some(gate) = gate {
            command.encodeWaitForEvent_value(gate.as_ref(), 1);
        }
        let encoder = match command.computeCommandEncoder() {
            Some(encoder) => encoder,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "computeCommandEncoder",
                    "compute encoder creation failed",
                ));
            }
        };
        encoder.setComputePipelineState(&pipeline);
        // SAFETY: All resources are live, initialized, and were allocated by
        // this device. The kernel uses one input at index zero and writes the
        // separate output buffer at index one. Both buffer offsets are zero.
        unsafe {
            match input {
                ComputeInput::Texture(texture, _) => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::SampledTexture {
                    texture, sampler, ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                }
                ComputeInput::WordsImage { texture, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::WordsImageStore { texture, fault, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::WordsSampled {
                    texture,
                    sampler,
                    fault,
                    ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::Words(..)
                | ComputeInput::WordsZeroed(..)
                | ComputeInput::FlatWords(..) => {}
            }
            if let Some(buffer) = input_buffer.as_deref() {
                encoder.setBuffer_offset_atIndex(Some(buffer), 0, 0);
            }
            encoder.setBuffer_offset_atIndex(Some(&output_buffer), 0, 1);
        }
        encoder.dispatchThreads_threadsPerThreadgroup(size(input.len()), size(width));
        encoder.endEncoding();
        let encode_seconds = encode_start.elapsed().as_secs_f64();
        let (texture, sampler, fault) = match input {
            ComputeInput::FlatWords(_) => (None, None, None),
            ComputeInput::Texture(texture, _) => (Some(texture.retain()), None, None),
            ComputeInput::SampledTexture {
                texture, sampler, ..
            } => (Some(texture.retain()), Some(sampler.retain()), None),
            ComputeInput::WordsImage { texture, .. } => (Some(texture.retain()), None, None),
            ComputeInput::WordsImageStore { texture, fault, .. } => {
                (Some(texture.retain()), None, Some(fault.retain()))
            }
            ComputeInput::WordsSampled {
                texture,
                sampler,
                fault,
                ..
            } => (
                Some(texture.retain()),
                Some(sampler.retain()),
                Some(fault.retain()),
            ),
            ComputeInput::Words(_) | ComputeInput::WordsZeroed(_) => (None, None, None),
        };
        let resources = InFlightResources {
            command,
            _pipelines: vec![pipeline],
            _inputs: vec![input_buffer],
            outputs: vec![output_buffer],
            _texture: texture,
            _sampler: sampler,
            _fault: fault,
            gate: gate.map(Message::retain),
            word_counts: vec![output_word_count],
            output_slots: Vec::new(),
        };
        let commit_start = Instant::now();
        resources.command.commit();
        let commit_seconds = commit_start.elapsed().as_secs_f64();
        table.entries.insert(
            id,
            SubmissionEntry {
                resources: Some(resources),
                result: Ok(SubmissionResult::Single(RunProfile {
                    library_seconds,
                    pipeline_seconds,
                    gpu_seconds: 0.0,
                    host_seconds: 0.0,
                    alloc_seconds,
                    encode_seconds,
                    commit_seconds,
                    wait_seconds: 0.0,
                    readback_seconds: 0.0,
                    output: words,
                })),
                host_start,
                command_count: 1,
                abandoned: false,
                waiting: false,
            },
        );
        Ok(Submission { context: self, id })
    }

    fn compile_library(
        &self,
        source: &str,
        options: &MTLCompileOptions,
    ) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, MetalError> {
        self.device
            .newLibraryWithSource_options_error(&NSString::from_str(source), Some(options))
            .map_err(|error| {
                MetalError::new(
                    "newLibraryWithSource",
                    error.localizedDescription().to_string(),
                )
            })
    }

    fn prepare_compute_pipeline(
        &self,
        source: &str,
        entry: &str,
    ) -> Result<(ComputePipeline, f64, f64), MetalError> {
        let shader_validation = std::env::var("MTL_SHADER_VALIDATION").as_deref() == Ok("1");
        // Device identity is fixed by this context. All misses use the same
        // compile options (safe math, precise functions, default language,
        // no macros) and unspecialized functions. Any configurable options
        // must become part of the key before they are used here.
        let mut cache = self
            .compute_pipelines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = cache.iter().position(|cached| {
            cached.source.as_ref() == source
                && cached.entry.as_ref() == entry
                && cached.shader_validation == shader_validation
        }) {
            let cached = cache.remove(index).expect("position in the locked cache");
            let pipeline = cached.pipeline.clone();
            cache.push_back(cached);
            return Ok((pipeline, 0.0, 0.0));
        }

        // Serialize cache misses in this context so concurrent requests for
        // one key share the same build. The submission table is unlocked here.
        let options = compile_options()?;
        let library_start = Instant::now();
        let library = self.compile_library(source, &options)?;
        let library_seconds = library_start.elapsed().as_secs_f64();
        let function = find_function(&library, entry)?;
        let pipeline_start = Instant::now();
        let pipeline = {
            let mut archive_guard = self
                .binary_archive
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(archive) = archive_guard.as_mut() {
                if archive.shader_validation() != shader_validation {
                    return Err(MetalError::new(
                        "prepare_compute_pipeline",
                        "attached binary archive validation mode does not match MTL_SHADER_VALIDATION",
                    ));
                }
                let built = archive.compile_compute_pipeline(&self.device, &function)?;
                archive.add_compute_function(&function)?;
                built
            } else {
                self.device
                    .newComputePipelineStateWithFunction_error(&function)
                    .map_err(|error| {
                        MetalError::new(
                            "newComputePipelineStateWithFunction",
                            error.localizedDescription().to_string(),
                        )
                    })?
            }
        };
        let pipeline_seconds = pipeline_start.elapsed().as_secs_f64();
        if shader_validation {
            verify_shader_validation(&pipeline)?;
        }

        // Bound owned key text to 1 MiB. A valid oversized key can run
        // uncached, so this budget does not alter source or entry validation.
        if entry.len() <= MAX_SOURCE_BYTES.saturating_sub(source.len()) {
            if cache.len() == MAX_CACHED_PIPELINES {
                cache.pop_front();
            }
            cache.push_back(CachedPipeline {
                source: source.into(),
                entry: entry.into(),
                shader_validation,
                pipeline: pipeline.clone(),
            });
        }
        Ok((pipeline, library_seconds, pipeline_seconds))
    }

    fn pipeline_group_width_limit(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    ) -> usize {
        self.device
            .maxThreadsPerThreadgroup()
            .width
            .min(pipeline.maxTotalThreadsPerThreadgroup())
    }

    pub(crate) fn run_resident_words(
        &self,
        source: &str,
        entry: &str,
        input: &ProtocolObject<dyn MTLBuffer>,
        output: &ProtocolObject<dyn MTLBuffer>,
        word_count: usize,
        residency_set: &ProtocolObject<dyn MTLResidencySet>,
    ) -> Result<(), MetalError> {
        if word_count == 0 || word_count > MAX_GRID_WORDS {
            return Err(MetalError::new(
                "grid bounds",
                format!("expected 1 to {MAX_GRID_WORDS} resident compute words"),
            ));
        }
        validate_source(source, &[entry])?;
        let required_bytes = word_count
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| MetalError::new("buffer bounds", "word count byte size overflow"))?;
        if input.length() < required_bytes || output.length() < required_bytes {
            return Err(MetalError::new(
                "buffer bounds",
                "resident input or output buffer is smaller than the dispatched word count",
            ));
        }
        let (pipeline, _, _) = self.prepare_compute_pipeline(source, entry)?;
        let width_limit = self.pipeline_group_width_limit(&pipeline);
        let group_width = word_count
            .min(MAX_THREADS_PER_GROUP)
            .min(width_limit)
            .max(1);

        autoreleasepool(|_| {
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("commandBuffer", "failed to create buffer"))?;
            if !command.respondsToSelector(sel!(useResidencySet:)) {
                return Err(MetalError::new(
                    MetalError::RESIDENCY_UNAVAILABLE,
                    "MTLCommandBuffer lacks useResidencySet:",
                ));
            }
            command.useResidencySet(residency_set);

            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "failed to create compute encoder")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: Input and output buffers stay retained on this thread until
            // complete_command waits for GPU completion; indices 0 and 1 match the
            // trusted MSL fixture ABI and neither slice aliases.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(input), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(output), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(size(word_count), size(group_width));
            encoder.endEncoding();
            complete_command(&command)
        })
    }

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
}

/// The guard bits a translated sample kernel sets in its fault word. They are
/// `xenora_shader::SAMPLE_FAULT_LOD` and `SAMPLE_FAULT_COORDINATES`; the metal
/// crate does not depend on the shader crate, so the values are repeated here
/// and pinned by the native sample tests.
const SAMPLE_FAULT_LOD: u32 = 1;
const SAMPLE_FAULT_COORDINATES: u32 = 2;

/// Refuse a dispatch whose fault word reports an out-of-domain active lane.
fn sample_domain_result(flags: u32) -> Result<(), MetalError> {
    if flags == 0 {
        return Ok(());
    }
    let mut reasons = Vec::new();
    if flags & SAMPLE_FAULT_LOD != 0 {
        reasons.push("an active lane's explicit LOD is not a whole mip level");
    }
    if flags & SAMPLE_FAULT_COORDINATES != 0 {
        reasons.push("an active lane's texture coordinate is NaN or infinite");
    }
    if flags & !(SAMPLE_FAULT_LOD | SAMPLE_FAULT_COORDINATES) != 0 {
        reasons.push("the kernel set an unknown fault bit");
    }
    Err(MetalError::new("image sample domain", reasons.join("; ")))
}

/// Refuse a dispatch whose fault word reports an out-of-domain typed store.
/// Bits 1 and 2 are pinned to `xenora_shader`'s typed-store bounds/data bits.
fn image_store_domain_result(flags: u32) -> Result<(), MetalError> {
    if flags == 0 {
        return Ok(());
    }
    let mut reasons = Vec::new();
    if flags & 1 != 0 {
        reasons.push("an active lane's typed image store is outside the resource");
    }
    if flags & 2 != 0 {
        reasons.push("an active lane's typed image store data is NaN or infinite");
    }
    if flags & !3 != 0 {
        reasons.push("the kernel set an unknown fault bit");
    }
    Err(MetalError::new("image store domain", reasons.join("; ")))
}

/// Validate the T# the synthetic input carries against a bound RGBA8 texture.
/// Returns the descriptor's last mip level for sampler validation by callers
/// that have one.
fn validate_image_resource_binding(
    input: &[u32],
    texture: &crate::texture_pipeline::MetalRgba8Texture,
) -> Result<u32, MetalError> {
    use xenora_ref::texture_sampling;

    let resource: [u32; 8] = input
        .get(0..8)
        .ok_or_else(|| {
            MetalError::new(
                "image resource descriptor",
                "input has fewer than eight descriptor words",
            )
        })?
        .try_into()
        .expect("a slice of length eight");
    let (desc, _base) = texture_sampling::parse_resource_descriptor(resource)
        .map_err(|error| MetalError::new("image resource descriptor", error.to_string()))?;
    let bound = texture.desc();
    if (desc.width, desc.height, desc.mips) != (bound.width, bound.height, bound.mips) {
        return Err(MetalError::new(
            "image resource descriptor",
            "descriptor disagrees with the bound texture width, height or mip count",
        ));
    }
    Ok(desc.mips - 1)
}

/// Validate the T# and S# the synthetic input carries against the bound texture
/// and sampler state before a translated sample runs.
///
/// The descriptor words are parsed with the `xenora-ref` reference functions so
/// the GPU path and the CPU oracle agree on what a valid descriptor is. The
/// crate graph permits the dependency (the reference crate has no dependencies
/// of its own); the shared copy alternative was not needed.
fn validate_image_binding(
    input: &[u32],
    texture: &crate::texture_pipeline::MetalRgba8Texture,
    sampler: &crate::sampler::MetalSampler,
) -> Result<(), MetalError> {
    use xenora_ref::texture_sampling;

    let last_level = validate_image_resource_binding(input, texture)?;
    let sampler_words: [u32; 4] = input
        .get(8..12)
        .ok_or_else(|| {
            MetalError::new(
                "image sampler descriptor",
                "input has fewer than twelve descriptor words",
            )
        })?
        .try_into()
        .expect("a slice of length four");
    texture_sampling::validate_sampler_descriptor(sampler_words, last_level)
        .map_err(|error| MetalError::new("image sampler descriptor", error.to_string()))?;

    let state = sampler.desc();
    let nearest = |filter: FilterMode| matches!(filter, FilterMode::Nearest);
    let clamp = |mode: AddressMode| matches!(mode, AddressMode::ClampToEdge);
    if !nearest(state.min_filter)
        || !nearest(state.mag_filter)
        || !nearest(state.mip_filter)
        || !clamp(state.address_u)
        || !clamp(state.address_v)
        || state.min_lod != 0.0
        || state.max_lod < last_level as f32
    {
        return Err(MetalError::new(
            "image sampler descriptor",
            "descriptor disagrees with the bound sampler state",
        ));
    }
    Ok(())
}

fn validate_words(source: &str, entry: &str, input: &[u32]) -> Result<(), MetalError> {
    if !(1..=MAX_GRID_WORDS).contains(&input.len()) {
        return Err(MetalError::new(
            "dispatch bounds",
            format!("expected 1..={MAX_GRID_WORDS} words, got {}", input.len()),
        ));
    }
    validate_source(source, &[entry])
}

fn validate_source(source: &str, entries: &[&str]) -> Result<(), MetalError> {
    if source.is_empty()
        || source.len() > MAX_SOURCE_BYTES
        || entries.iter().any(|entry| entry.is_empty())
    {
        return Err(MetalError::new(
            "source bounds",
            "expected nonempty entries and source of at most 64 KiB",
        ));
    }
    Ok(())
}

pub(crate) fn compile_options() -> Result<Retained<MTLCompileOptions>, MetalError> {
    let options = MTLCompileOptions::new();
    if !options.respondsToSelector(sel!(setMathMode:))
        || !options.respondsToSelector(sel!(setMathFloatingPointFunctions:))
    {
        return Err(MetalError::new(
            "MTLCompileOptions",
            "this Metal runtime lacks explicit safe and precise math options",
        ));
    }
    options.setMathMode(MTLMathMode::Safe);
    options.setMathFloatingPointFunctions(MTLMathFloatingPointFunctions::Precise);
    Ok(options)
}

pub(crate) fn find_function(
    library: &ProtocolObject<dyn MTLLibrary>,
    entry: &str,
) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, MetalError> {
    library
        .newFunctionWithName(&NSString::from_str(entry))
        .ok_or_else(|| MetalError::new("newFunctionWithName", format!("missing entry {entry}")))
}

pub(crate) fn complete_command(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
) -> Result<(), MetalError> {
    command.commit();
    wait_command(command)
}

/// Block until a committed command buffer finishes and check its status.
fn wait_command(command: &ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError> {
    command.waitUntilCompleted();
    check_command_status(command, command.status())
}

pub(crate) fn is_terminal(status: MTLCommandBufferStatus) -> bool {
    matches!(
        status,
        MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
    )
}

pub(crate) fn check_command_status(
    command: &ProtocolObject<dyn MTLCommandBuffer>,
    status: MTLCommandBufferStatus,
) -> Result<(), MetalError> {
    if status != MTLCommandBufferStatus::Completed {
        let error = command.error().map_or_else(
            || format!("unexpected command status {status:?}"),
            |error| error.localizedDescription().to_string(),
        );
        return Err(MetalError::new("waitUntilCompleted", error));
    }
    Ok(())
}

fn verify_shader_validation(
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
) -> Result<(), MetalError> {
    if !pipeline.respondsToSelector(sel!(shaderValidation)) {
        return Err(MetalError::new(
            "shaderValidation",
            "the runtime lacks the pipeline state query",
        ));
    }
    // SAFETY: The selector exists and this newly created pipeline is private
    // to the current thread. The non-atomic property is read before encoding.
    if unsafe { pipeline.shaderValidation() } != MTLShaderValidation::Enabled {
        return Err(MetalError::new(
            "shaderValidation",
            "shader validation requested but inactive for the pipeline",
        ));
    }
    Ok(())
}

fn size(width: usize) -> MTLSize {
    MTLSize {
        width,
        height: 1,
        depth: 1,
    }
}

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
        autoreleasepool(|_| {
            let mut buffers = Vec::with_capacity(inputs.len());
            for &(slot, data) in inputs {
                buffers.push((slot, self.new_buffer(data)?));
            }
            let cmd = self
                .queue
                .commandBuffer()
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
            unsafe {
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
            }
            enc.endEncoding();
            complete_command(&cmd)?;
            let mut output = Vec::new();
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
            Ok(output)
        })
    }
}
