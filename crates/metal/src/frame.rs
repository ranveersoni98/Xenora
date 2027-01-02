// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Metal execution of the synthetic frame pipeline.
//!
//! Textures live in private storage and keep their contents between
//! submissions. Each submission is one command buffer: texture uploads and
//! readbacks are blits, and compatible adjacent passes share an encoder. The
//! programs are authored MSL, independent of the software reference in
//! `xenora-frame`; nothing here translates console shaders.

mod history;

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBlitOption, MTLBuffer, MTLClearColor, MTLCommandBuffer,
    MTLCommandEncoder, MTLCompareFunction, MTLCompileOptions, MTLCullMode,
    MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLIndexType, MTLLibrary,
    MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLResourceOptions, MTLScissorRect, MTLSize, MTLStencilDescriptor, MTLStencilOperation,
    MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage, MTLViewport, MTLWinding,
};
use xenora_frame::{
    BackendKind, BufferSlice, CompareFunction, CullMode, DepthState, Draw, Elements, Format,
    FrameBackend, FrameError, Op, PipelineCacheStats, PipelineDesc, Program, Readback, Region,
    SamplerDesc, StencilMode, Submission, TextureBinding, TextureDesc, validate_op,
};

use crate::compute::compile_options;
use crate::sampler::MetalSampler;
use crate::timeline::{MetalTimeline, MetalTimelineQueue, MetalTimelineTicket};
use crate::{MetalError, NativeCompute};

/// Default-heap buffer copies kept between submissions.
const MAX_CACHED_BUFFERS: usize = 256;
/// Upper bound on the total bytes of cached default-heap buffer copies:
/// the count bound alone permits 256 copies of arbitrarily large slices.
const MAX_CACHED_BUFFER_BYTES: usize = 64 * 1024 * 1024;
/// Idle upload staging buffers kept for reuse. An upload checks one out per
/// blit and returns it only after that blit's command buffer completed, so a
/// buffer can never be overwritten while the GPU still reads it.
const MAX_POOLED_UPLOAD_BUFFERS: usize = 8;
/// Byte bound for the same pool: one large upload must not pin the whole
/// budget of a smaller frame.
const MAX_POOLED_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_PIPELINES: usize = 256;
/// Texture views kept between draws. A view is a distinct Metal object per
/// (texture, level range); without this cache every draw that binds a
/// subresource range allocated a new one.
const MAX_CACHED_VIEWS: usize = 256;
/// Depth-stencil states kept between submissions (finite key space, but
/// bounded like the pipeline cache so retention cannot drift).
const MAX_CACHED_DEPTH_STATES: usize = 256;
/// Sampler states kept between submissions.
const MAX_CACHED_SAMPLERS: usize = 64;

const PROGRAMS: &str = r"
#include <metal_stdlib>
using namespace metal;

struct DrawParameters { uint vertex_stride; uint instance_stride; };

struct Varyings {
    float4 position [[position]];
    float4 attribute;
    float4 tint;
    float4 light;
};

static float4 transform(constant float4 *rows, float4 value)
{
    return float4(dot(rows[0], value), dot(rows[1], value),
                  dot(rows[2], value), dot(rows[3], value));
}

// Vertex constants: matrix rows, instance step, light matrix rows. The
// instance identifier counts from zero, as SV_InstanceID does, while the
// instance record is fetched from the start instance on.
vertex Varyings xenora_frame_vertex(
    uint vertex_id [[vertex_id]],
    uint instance_id [[instance_id]],
    uint base_instance [[base_instance]],
    const device uchar *vertices [[buffer(0)]],
    constant float4 *constants [[buffer(1)]],
    constant DrawParameters &draw [[buffer(2)]],
    const device uchar *instances [[buffer(3)]])
{
    const device packed_float4 *record = reinterpret_cast<const device packed_float4 *>(
        vertices + size_t(vertex_id) * draw.vertex_stride);
    const float4 position = float4(record[0]);
    float4 offset_scale = float4(0.0, 0.0, 0.0, 1.0);
    float4 tint = float4(1.0);
    if (draw.instance_stride != 0) {
        const device packed_float4 *placed = reinterpret_cast<const device packed_float4 *>(
            instances + size_t(instance_id) * draw.instance_stride);
        offset_scale = float4(placed[0]);
        tint = float4(placed[1]);
    }
    const float sv_instance = float(instance_id - base_instance);
    const float4 local = float4(
        position.xyz * offset_scale.w + offset_scale.xyz + sv_instance * constants[4].xyz,
        position.w);
    Varyings out;
    out.position = transform(constants, local);
    out.attribute = float4(record[1]);
    out.tint = tint;
    out.light = transform(constants + 5, local);
    return out;
}

fragment float4 xenora_frame_color(
    Varyings in [[stage_in]],
    constant float4 *constants [[buffer(0)]])
{
    return in.attribute * in.tint * constants[0];
}

static float4 sampled(
    Varyings in, constant float4 *constants, texture2d<float> source, sampler chosen)
{
    const float lod = constants[1].x;
    const float2 uv = in.attribute.xy;
    const float4 texel = lod >= 0.0
        ? source.sample(chosen, uv, level(lod))
        : source.sample(chosen, uv);
    return texel * in.tint * constants[0];
}

fragment float4 xenora_frame_textured(
    Varyings in [[stage_in]],
    constant float4 *constants [[buffer(0)]],
    texture2d<float> source [[texture(0)]],
    sampler chosen [[sampler(0)]])
{
    return sampled(in, constants, source, chosen);
}

fragment float4 xenora_frame_shadowed(
    Varyings in [[stage_in]],
    constant float4 *constants [[buffer(0)]],
    texture2d<float> source [[texture(0)]],
    sampler chosen [[sampler(0)]],
    depth2d<float> occluders [[texture(1)]])
{
    float4 color = sampled(in, constants, source, chosen);
    if (in.light.w > 0.0) {
        const float3 ndc = in.light.xyz / in.light.w;
        const float2 uv = float2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
        if (all(uv >= 0.0) && all(uv < 1.0) && ndc.z >= 0.0 && ndc.z <= 1.0) {
            const uint2 extent = uint2(occluders.get_width(), occluders.get_height());
            const uint2 texel = min(uint2(uv * float2(extent)), extent - 1);
            if (!(ndc.z - constants[1].y <= occluders.read(texel))) {
                color.rgb *= constants[1].z;
            }
        }
    }
    return color;
}
";

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

// Only the shader functions and attachment formats enter the Metal descriptor.
// Culling, winding and depth/stencil tests are set separately on the encoder.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct PipelineKey {
    fragment: Option<(Program, Format)>,
    depth: Option<Format>,
}

impl From<PipelineDesc> for PipelineKey {
    fn from(desc: PipelineDesc) -> Self {
        Self {
            fragment: desc.color_format.map(|format| (desc.program, format)),
            depth: desc.depth.map(|state| state.format),
        }
    }
}

struct PipelineEntry {
    state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    last_draw: u64,
}

struct Texture {
    desc: TextureDesc,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// The native implementation of [`FrameBackend`].
pub struct MetalFrameBackend {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    /// Orders every command buffer of the backend on one shared-event
    /// timeline.
    timeline: Arc<MetalTimeline>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    textures: HashMap<u64, Texture>,
    pipelines: HashMap<PipelineKey, PipelineEntry>,
    depth_states: HashMap<DepthState, Retained<ProtocolObject<dyn MTLDepthStencilState>>>,
    /// Native copies of default-heap buffers by identity: version and bytes.
    buffers: HashMap<u64, (u64, Buffer)>,
    /// Reusable shared staging buffers for texture uploads. A buffer is
    /// checked out for a blit and returned only by the submission that owns
    /// the command buffer, after that command buffer completed.
    upload_staging: Arc<Mutex<UploadStagingPool<Buffer>>>,
    /// Texture views by (texture id, first level, level count), so repeated
    /// draws binding the same subresource range reuse one Metal object.
    views: HashMap<(u64, u32, u32), Retained<ProtocolObject<dyn MTLTexture>>>,
    view_creations: u64,
    view_hits: u64,
    samplers: Vec<MetalSampler>,
    cache: PipelineCacheStats,
    last_render_encoders: usize,
    indirect_supported: bool,
    indirect_draws: usize,
    prewarm: bool,
    history: Option<history::History>,
}

// SAFETY: The backend is used only through `&mut self`, so its textures,
// buffers and pipeline states are reached by one thread at a time; the
// timeline is itself thread safe.
// Metal allows these retained objects to move between threads.
unsafe impl Send for MetalFrameBackend {}

fn failed(operation: &'static str) -> FrameError {
    FrameError::Backend(format!("{operation} failed"))
}

/// A buffer the upload staging pool can retain and rewrite.
trait StagingBuffer {
    /// Allocated length in bytes.
    fn length(&self) -> usize;
    fn write_at(&mut self, offset: usize, bytes: &[u8]);

    fn write_upload(&mut self, bytes: &[u8]) {
        self.write_at(0, bytes);
    }
}

impl StagingBuffer for Buffer {
    fn length(&self) -> usize {
        MTLBuffer::length(&**self)
    }

    fn write_at(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset <= self.length() && bytes.len() <= self.length() - offset);
        // SAFETY: the checked range lies in exclusively checked out shared
        // storage and the source is a separate CPU allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.contents().cast::<u8>().as_ptr().add(offset),
                bytes.len(),
            );
        }
    }
}

/// Validated, packed strips with the same horizontal extent. Track byte
/// intervals relative to the top of that strip. Only emit a prefix whose
/// union has no holes: untouched rows may contain GPU-written data.
fn upload_run(ops: &[Op], id: u64, mut region: Region, row: usize) -> (Region, usize) {
    if !matches!(ops.get(1), Some(Op::UploadTexture { id: next, region: r, .. })
        if *next == id && (r.level, r.x, r.width) == (region.level, region.x, region.width))
    {
        return (region, 1);
    }
    let mut ranges = crate::ranges::Ranges::new();
    let mut count = 1;
    for (i, op) in ops.iter().take(64).enumerate() {
        let Op::UploadTexture {
            id: next,
            region: r,
            bytes,
        } = op
        else {
            break;
        };
        if *next != id || (r.level, r.x, r.width) != (region.level, region.x, region.width) {
            break;
        }
        let start = r.y as usize * row;
        ranges.insert(start, start + bytes.len(), 0);
        if let &[(from, to)] = ranges.as_slice() {
            let whole = from..to;
            // Never turn several small allocations into one oversized blit.
            if whole.len() > MAX_POOLED_UPLOAD_BYTES {
                break;
            }
            region.y = (whole.start / row) as u32;
            region.height = (whole.len() / row) as u32;
            count = i + 1;
        }
    }
    (region, count)
}

/// The final strip remains valid across reads within
/// this command buffer. Borrowing the packet keeps its immutable bytes live.
fn resting_upload(previous: &Op, next: &Op) -> bool {
    matches!((previous, next),
        (Op::UploadTexture { id, region, bytes },
         Op::UploadTexture { id: other, region: r, bytes: b })
        if id == other && region == r && Arc::ptr_eq(bytes, b))
}

fn stage_strips(buffer: &mut impl StagingBuffer, region: Region, row: usize, run: &[Op]) {
    // Preserve last-writer order even when later strips bridge earlier gaps.
    for (i, op) in run.iter().enumerate() {
        if i > 0 && resting_upload(&run[i - 1], op) {
            continue;
        }
        let Op::UploadTexture {
            region: r, bytes, ..
        } = op
        else {
            unreachable!()
        };
        buffer.write_at((r.y - region.y) as usize * row, bytes);
    }
}

/// Idle upload staging buffers, best fit by length. Contents are always
/// fully rewritten by `write_upload` before a blit reads them.
struct UploadStagingPool<T> {
    idle: Vec<T>,
    idle_bytes: usize,
    allocations: u64,
    reuses: u64,
}

impl<T> Default for UploadStagingPool<T> {
    fn default() -> Self {
        Self {
            idle: Vec::new(),
            idle_bytes: 0,
            allocations: 0,
            reuses: 0,
        }
    }
}

impl<T: StagingBuffer> UploadStagingPool<T> {
    /// Take the smallest idle buffer that covers `length`, or allocate one.
    fn checkout(
        &mut self,
        length: usize,
        allocate: impl FnOnce(usize) -> Result<T, FrameError>,
    ) -> Result<T, FrameError> {
        let best = self
            .idle
            .iter()
            .enumerate()
            .filter(|(_, buffer)| buffer.length() >= length)
            .min_by_key(|(_, buffer)| buffer.length())
            .map(|(index, _)| index);
        if let Some(index) = best {
            let buffer = self.idle.swap_remove(index);
            self.idle_bytes = self.idle_bytes.saturating_sub(buffer.length());
            self.reuses = self.reuses.saturating_add(1);
            return Ok(buffer);
        }
        self.allocations = self.allocations.saturating_add(1);
        allocate(length)
    }

    /// Keep a completed buffer for a later upload, within the pool bounds.
    fn retire(&mut self, buffer: T) {
        let bytes = buffer.length();
        if self.idle.len() >= MAX_POOLED_UPLOAD_BUFFERS
            || bytes > MAX_POOLED_UPLOAD_BYTES.saturating_sub(self.idle_bytes)
        {
            return;
        }
        self.idle_bytes += bytes;
        self.idle.push(buffer);
    }
}

/// Staging buffers checked out by one command buffer. They are returned to
/// the pool only by [`Self::retire`], which the submission calls after the
/// command buffer completed; dropping this value first merely releases them.
struct StagingRetirement<T> {
    pool: Arc<Mutex<UploadStagingPool<T>>>,
    buffers: Vec<T>,
}

// SAFETY: the buffers are retained Metal objects that may move between
// threads, and every pool access goes through the shared mutex. A buffer is
// only handed back after its command buffer completed.
unsafe impl Send for StagingRetirement<Buffer> {}

impl<T: StagingBuffer> StagingRetirement<T> {
    fn new(pool: Arc<Mutex<UploadStagingPool<T>>>) -> Self {
        Self {
            pool,
            buffers: Vec::new(),
        }
    }

    fn push(&mut self, buffer: T) {
        self.buffers.push(buffer);
    }

    /// Return every held buffer to the pool. Called only once the command
    /// buffer that used them completed.
    fn retire(&mut self) {
        if self.buffers.is_empty() {
            return;
        }
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        for buffer in self.buffers.drain(..) {
            pool.retire(buffer);
        }
    }
}

impl From<MetalError> for FrameError {
    fn from(error: MetalError) -> Self {
        Self::Backend(error.to_string())
    }
}

fn pixel_format(format: Format) -> MTLPixelFormat {
    match format {
        Format::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
        Format::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
        Format::Rgba16Float => MTLPixelFormat::RGBA16Float,
        // Metal has no A8 pixel format; the alpha byte is stored in R8.
        Format::A8Unorm => MTLPixelFormat::R8Unorm,
        Format::D32Float => MTLPixelFormat::Depth32Float,
        // Apple GPUs have no 24-bit depth format.
        Format::D24UnormS8Uint => MTLPixelFormat::Depth32Float_Stencil8,
        Format::D32FloatS8X24Uint => MTLPixelFormat::Depth32Float_Stencil8,
    }
}

fn compare_function(compare: CompareFunction) -> MTLCompareFunction {
    match compare {
        CompareFunction::Never => MTLCompareFunction::Never,
        CompareFunction::Less => MTLCompareFunction::Less,
        CompareFunction::Equal => MTLCompareFunction::Equal,
        CompareFunction::LessEqual => MTLCompareFunction::LessEqual,
        CompareFunction::Greater => MTLCompareFunction::Greater,
        CompareFunction::NotEqual => MTLCompareFunction::NotEqual,
        CompareFunction::GreaterEqual => MTLCompareFunction::GreaterEqual,
        CompareFunction::Always => MTLCompareFunction::Always,
    }
}

fn size(width: u32, height: u32) -> MTLSize {
    MTLSize {
        width: width as usize,
        height: height as usize,
        depth: 1,
    }
}

const ORIGIN: MTLOrigin = MTLOrigin { x: 0, y: 0, z: 0 };

/// The pixels a draw may touch: those whose centres lie in the viewport,
/// inside the target and the scissor rectangle.
fn clip_rect(draw: &Draw, desc: TextureDesc) -> Option<MTLScissorRect> {
    let span = |start: f32, length: f32, limit: u32| {
        let low = (f64::from(start) - 0.5).ceil() as i64;
        let high = (f64::from(start) + f64::from(length) - 0.5).ceil() as i64;
        (
            low.clamp(0, i64::from(limit)),
            high.clamp(0, i64::from(limit)),
        )
    };
    let (mut left, mut right) = span(draw.viewport.x, draw.viewport.width, desc.width);
    let (mut top, mut bottom) = span(draw.viewport.y, draw.viewport.height, desc.height);
    if let Some(rect) = draw.scissor {
        left = left.max(i64::from(rect.left));
        right = right.min(i64::from(rect.right));
        top = top.max(i64::from(rect.top));
        bottom = bottom.min(i64::from(rect.bottom));
    }
    (right > left && bottom > top).then(|| MTLScissorRect {
        x: left as usize,
        y: top as usize,
        width: (right - left) as usize,
        height: (bottom - top) as usize,
    })
}

/// Compiles one static MSL library through the process-wide hashed library
/// cache, so a second backend or presenter in this process reuses the
/// compiled `MTLLibrary` instead of recompiling identical source.
///
/// This is the warm-hit half of the existing `compile_library`
/// (`compute_parts/core_dispatch.rs`): the same content id
/// ([`crate::archive::library_cache_id`]) over the source and scalar compile
/// options, the same device-scoped in-memory LRU, and the same bounded serial
/// compile gate around a cold miss. Concurrent callers share the elected
/// leader's result. The persisted-metallib half is not
/// reachable here because its directory is derived from the attached
/// binary-archive save paths, which are private to the compute context.
pub(crate) fn compile_static_library(
    device: &ProtocolObject<dyn MTLDevice>,
    source: &str,
    options: &MTLCompileOptions,
) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, MetalError> {
    let id = crate::archive::library_options_cache_eligible(options)
        .then(|| crate::archive::library_cache_id(source, options));
    let device_registry_id = device.registryID();
    let compile = || {
        crate::archive::with_serial_library_compile(|| {
            device
                .newLibraryWithSource_options_error(&NSString::from_str(source), Some(options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })
        })
    };
    let Some(id) = id else {
        return compile();
    };
    crate::compute::resolve_hashed_library((device_registry_id, id), || {
        let library = compile()?;
        crate::archive::store_hashed_library(device_registry_id, &id, &library);
        Ok(library)
    })
}

impl MetalFrameBackend {
    /// A backend on the device of `gpu`, with its own timeline scheduler.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue or the program library cannot be built.
    pub fn new(gpu: &NativeCompute) -> Result<Self, MetalError> {
        autoreleasepool(|_| {
            let device = gpu.device().retain();
            let timeline = Arc::new(gpu.new_timeline_scheduler()?);
            let options = compile_options()?;
            let library = compile_static_library(&device, PROGRAMS, &options)?;
            Ok(Self {
                indirect_supported: device.supportsFamily(objc2_metal::MTLGPUFamily::Apple7),
                indirect_draws: 0,
                device,
                timeline,
                library,
                textures: HashMap::new(),
                pipelines: HashMap::new(),
                depth_states: HashMap::new(),
                buffers: HashMap::new(),
                upload_staging: Arc::new(Mutex::new(UploadStagingPool::default())),
                views: HashMap::new(),
                view_creations: 0,
                view_hits: 0,
                samplers: Vec::new(),
                cache: PipelineCacheStats::default(),
                last_render_encoders: 0,
                prewarm: false,
                history: None,
            })
        })
    }

    /// Encode one command buffer on the render timeline and commit it.
    fn commit<T>(
        &mut self,
        encode: impl FnOnce(&mut Self, &ProtocolObject<dyn MTLCommandBuffer>) -> Result<T, FrameError>,
    ) -> Result<(T, MetalTimelineTicket), FrameError> {
        let timeline = Arc::clone(&self.timeline);
        let mut encoded = None;
        let submission = timeline.submit(MetalTimelineQueue::Render, &[], |command| {
            let result = encode(self, command);
            let accepted = result.is_ok();
            encoded = Some(result);
            if accepted {
                Ok(())
            } else {
                Err(MetalError::new(
                    "frame encoding",
                    "the submission was refused",
                ))
            }
        });
        match (submission, encoded) {
            (Ok(submission), Some(Ok(value))) => Ok((value, submission.detach())),
            (_, Some(Err(error))) => Err(error),
            (Err(error), _) => Err(error.into()),
            (Ok(_), None) => Err(failed("frame encoding")),
        }
    }

    /// Number of render encoders in the most recent successful submission.
    pub fn last_render_encoder_count(&self) -> usize {
        self.last_render_encoders
    }

    /// Cumulative draws encoded through indirect command buffers, before commit.
    pub fn indirect_draw_count(&self) -> usize {
        self.indirect_draws
    }

    /// Compile frame pipelines at explicit creation time instead of first use.
    pub fn set_pipeline_prewarming(&mut self, enabled: bool) {
        self.prewarm = enabled;
    }

    /// Warm only descriptors used in a previous run. The private cache file
    /// contains bounded hints and never supplies executable shader content.
    pub fn use_pipeline_history(&mut self, path: std::path::PathBuf) -> std::io::Result<()> {
        self.history = Some(history::History::load(path)?);
        self.prewarm = false;
        Ok(())
    }

    fn encode_ops(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        mut ops: &[Op],
    ) -> Result<(Vec<Pending>, usize, StagingRetirement<Buffer>), FrameError> {
        let mut readbacks = Vec::new();
        let mut encoders = 0;
        let mut staging = StagingRetirement::new(Arc::clone(&self.upload_staging));
        let mut last_upload: Option<&Op> = None;
        while let Some((op, tail)) = ops.split_first() {
            if last_upload.is_some_and(|previous| resting_upload(previous, op)) {
                ops = tail;
                continue;
            }
            if !matches!(op, Op::ReadTexture { .. }) {
                last_upload = None;
            }
            // Validation forbids sampling a bound attachment. There are no
            // guest fences inside a submission, and an upload, clear, readback
            // or attachment change always ends a run. Never clone draw packets.
            //
            // A clear immediately before a pass on the same target folds into
            // that pass's load action instead of a second encoder: Apple
            // documents the clear as a write at the start of a render pass,
            // and a standalone clear pass pays for a full pass of its own.
            // Planes a depth clear does not name keep a load action.
            let mut color_clear = None;
            let mut depth_clear = None;
            // A pair of independent clears can share the next encoder in
            // either order. Require both destinations to match that pass.
            if let [
                a,
                b,
                Op::RenderPass {
                    color: Some(c),
                    depth: Some(d),
                    ..
                },
                ..,
            ] = ops
                && let (
                    Op::ClearColor {
                        id: color_id,
                        color,
                    },
                    Op::ClearDepthStencil {
                        id: depth_id,
                        depth,
                        stencil,
                    },
                ) = if matches!(a, Op::ClearColor { .. }) {
                    (a, b)
                } else {
                    (b, a)
                }
                && color_id == c
                && depth_id == d
            {
                color_clear = Some(*color);
                depth_clear = Some((*depth, *stencil));
                ops = &ops[2..];
            }
            if let (
                Op::ClearColor { id, color },
                Some(Op::RenderPass {
                    color: Some(next), ..
                }),
            ) = (op, tail.first())
                && id == next
            {
                color_clear = Some(*color);
                ops = tail;
            }
            if let [
                Op::ClearDepthStencil { id, depth, stencil },
                Op::RenderPass {
                    depth: Some(next), ..
                },
                ..,
            ] = ops
                && id == next
            {
                depth_clear = Some((*depth, *stencil));
                ops = &ops[1..];
            }
            if let Op::RenderPass { color, depth, .. } = &ops[0] {
                let mut count = 0;
                let mut end = 0;
                for candidate in ops {
                    let Op::RenderPass {
                        color: c,
                        depth: d,
                        draws,
                    } = candidate
                    else {
                        break;
                    };
                    if c != color
                        || d != depth
                        || count + draws.len() > xenora_frame::MAX_PASS_DRAWS
                    {
                        break;
                    }
                    count += draws.len();
                    end += 1;
                }
                self.encode_pass(
                    command,
                    *color,
                    *depth,
                    &ops[..end],
                    color_clear,
                    depth_clear,
                )?;
                encoders += 1;
                ops = &ops[end..];
                continue;
            }
            match op {
                Op::UploadTexture { id, region, bytes } => {
                    let row = bytes.len() / region.height as usize;
                    let (area, count) = upload_run(ops, *id, *region, row);
                    last_upload = Some(&ops[count - 1]);
                    self.encode_upload(
                        command,
                        *id,
                        area,
                        |buffer| {
                            stage_strips(buffer, area, row, &ops[..count]);
                        },
                        &mut staging,
                    )?;
                    ops = &ops[count..];
                    continue;
                }
                Op::ClearColor { id, color } => {
                    Self::encode_clear(command, &self.texture(*id)?.texture, *color)?;
                    encoders += 1;
                }
                Op::ClearDepthStencil { id, depth, stencil } => {
                    Self::encode_clear_depth(command, self.texture(*id)?, *depth, *stencil)?;
                    encoders += 1;
                }
                Op::ReadTexture { id, level } => {
                    readbacks.push(self.encode_readback(command, *id, *level)?);
                }
                Op::RenderPass { .. } => return Err(FrameError::Invalid("unbatched render pass")),
            }
            ops = tail;
        }
        Ok((readbacks, encoders, staging))
    }

    fn new_buffer(&self, bytes: &[u8]) -> Result<Buffer, FrameError> {
        let pointer = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>())
            .ok_or_else(|| failed("buffer source"))?;
        if bytes.is_empty() {
            return Err(failed("empty buffer"));
        }
        // SAFETY: `pointer` covers `bytes.len()` initialized bytes, which
        // Metal copies before returning.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                pointer,
                bytes.len(),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| failed("newBufferWithBytes"))
    }

    /// A native buffer holding a slice, and the offset of the slice in it.
    fn bind_slice(&mut self, slice: &BufferSlice) -> Result<(Buffer, usize), FrameError> {
        let Some((id, version)) = slice.cache_key else {
            return Ok((self.new_buffer(slice.as_slice())?, 0));
        };
        if let Some((held, buffer)) = self.buffers.get(&id)
            && *held == version
        {
            return Ok((buffer.clone(), slice.offset));
        }
        let buffer = self.new_buffer(&slice.bytes)?;
        if self.buffers.len() >= MAX_CACHED_BUFFERS {
            self.buffers.clear();
        }
        let bytes = buffer.length();
        if bytes <= MAX_CACHED_BUFFER_BYTES {
            // Byte budget, like the count bound above: clear instead of
            // growing past it. Recomputed from the live buffers on this
            // miss path, so it cannot desync; replacing this id frees
            // its held copy first. An oversized slice runs uncached.
            let cached: usize = self.buffers.values().map(|(_, held)| held.length()).sum();
            let replaced = self.buffers.get(&id).map_or(0, |(_, held)| held.length());
            if cached.saturating_sub(replaced).saturating_add(bytes) > MAX_CACHED_BUFFER_BYTES {
                self.buffers.clear();
            }
            // Command buffers already encoded keep their own reference.
            self.buffers.insert(id, (version, buffer.clone()));
        }
        Ok((buffer, slice.offset))
    }

    fn sampler(&mut self, desc: SamplerDesc) -> Result<MetalSampler, FrameError> {
        if let Some(held) = self.samplers.iter().find(|held| *held.desc() == desc) {
            return Ok(held.clone());
        }
        let sampler = MetalSampler::new(&self.device, desc)?;
        if self.samplers.len() >= MAX_CACHED_SAMPLERS {
            self.samplers.remove(0);
        }
        self.samplers.push(sampler.clone());
        Ok(sampler)
    }

    /// The Metal texture a binding names: the texture itself, or a view of
    /// some of its levels.
    ///
    /// Views are cached by (texture, first level, level count). The whole-texture
    /// binding is not cached: it is only a retained clone, not an allocation.
    /// A cached view retains its parent, so [`Self::destroy_texture`] drops the
    /// views with the texture.
    fn view(
        &mut self,
        binding: TextureBinding,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, FrameError> {
        let source = self.texture(binding.id)?;
        if binding.first_level == 0 && binding.levels == source.desc.mip_levels {
            return Ok(source.texture.clone());
        }
        let key = (binding.id, binding.first_level, binding.levels);
        if let Some(held) = self.views.get(&key).cloned() {
            self.view_hits = self.view_hits.saturating_add(1);
            return Ok(held);
        }
        let desc = source.desc;
        let texture = source.texture.clone();
        // SAFETY: Validation bounded the level range inside the texture, and
        // a 2D view of one slice keeps the pixel format.
        let view = unsafe {
            texture.newTextureViewWithPixelFormat_textureType_levels_slices(
                pixel_format(desc.format),
                MTLTextureType::Type2D,
                NSRange::new(binding.first_level as usize, binding.levels as usize),
                NSRange::new(0, 1),
            )
        }
        .ok_or_else(|| failed("newTextureView"))?;
        if self.views.len() >= MAX_CACHED_VIEWS {
            // Command buffers already encoded retain the textures they bind.
            self.views.clear();
        }
        self.views.insert(key, view.clone());
        self.view_creations = self.view_creations.saturating_add(1);
        Ok(view)
    }

    /// (texture views created, cached-view hits) since construction. Counters
    /// only: a hit avoids one Metal view allocation, not GPU work.
    pub fn texture_view_cache_stats(&self) -> (u64, u64) {
        (self.view_creations, self.view_hits)
    }

    /// (upload staging buffer allocations, reused upload staging checkouts)
    /// since construction. Counters only: a reuse avoids one Metal buffer
    /// allocation, not GPU work.
    pub fn upload_staging_stats(&self) -> (u64, u64) {
        let pool = self
            .upload_staging
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (pool.allocations, pool.reuses)
    }

    fn pipeline(
        &mut self,
        desc: PipelineDesc,
        preparing: bool,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, FrameError> {
        let key = PipelineKey::from(desc);
        // Unused prewarms are evicted before any state used by a draw.
        let last_draw = if preparing {
            0
        } else {
            self.cache.hits + self.cache.misses + 1
        };
        if let Some(entry) = self.pipelines.get_mut(&key) {
            self.cache.hits += 1;
            entry.last_draw = last_draw;
            return Ok(entry.state.clone());
        }
        let function = |name: &str| {
            self.library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| failed("newFunctionWithName"))
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setSupportIndirectCommandBuffers(self.indirect_supported);
        descriptor.setVertexFunction(Some(&*function("xenora_frame_vertex")?));
        if let Some(format) = desc.color_format {
            let fragment = match desc.program {
                Program::Color => "xenora_frame_color",
                Program::Textured => "xenora_frame_textured",
                Program::Shadowed => "xenora_frame_shadowed",
            };
            descriptor.setFragmentFunction(Some(&*function(fragment)?));
            // SAFETY: Attachment slot zero exists on every render pipeline.
            unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
                .setPixelFormat(pixel_format(format));
        }
        if let Some(state) = desc.depth {
            descriptor.setDepthAttachmentPixelFormat(pixel_format(state.format));
            if state.format.has_stencil() {
                descriptor.setStencilAttachmentPixelFormat(pixel_format(state.format));
            }
        }
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| FrameError::Backend(error.localizedDescription().to_string()))?;
        self.cache.misses += 1;
        if self.pipelines.len() >= MAX_CACHED_PIPELINES
            && let Some((&oldest, _)) = self
                .pipelines
                .iter()
                .min_by_key(|(_, entry)| entry.last_draw)
        {
            self.pipelines.remove(&oldest);
        }
        self.pipelines.insert(
            key,
            PipelineEntry {
                state: pipeline.clone(),
                last_draw,
            },
        );
        Ok(pipeline)
    }

    fn depth_state(
        &mut self,
        state: DepthState,
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, FrameError> {
        if let Some(held) = self.depth_states.get(&state) {
            return Ok(held.clone());
        }
        let descriptor = MTLDepthStencilDescriptor::new();
        descriptor.setDepthCompareFunction(if state.test {
            compare_function(state.compare)
        } else {
            MTLCompareFunction::Always
        });
        descriptor.setDepthWriteEnabled(state.test && state.write);
        let stencil = match state.stencil {
            StencilMode::Disabled => None,
            StencilMode::Replace => {
                Some((MTLCompareFunction::Always, MTLStencilOperation::Replace))
            }
            StencilMode::TestEqual => Some((MTLCompareFunction::Equal, MTLStencilOperation::Keep)),
        };
        if let Some((compare, pass)) = stencil {
            let face = MTLStencilDescriptor::new();
            face.setStencilCompareFunction(compare);
            face.setStencilFailureOperation(MTLStencilOperation::Keep);
            face.setDepthFailureOperation(MTLStencilOperation::Keep);
            face.setDepthStencilPassOperation(pass);
            descriptor.setFrontFaceStencil(Some(&face));
            descriptor.setBackFaceStencil(Some(&face));
        }
        let created = self
            .device
            .newDepthStencilStateWithDescriptor(&descriptor)
            .ok_or_else(|| failed("newDepthStencilState"))?;
        // Bound like the pipeline cache above: a miss recreates the
        // state, so clearing at the bound is correctness-neutral.
        if self.depth_states.len() >= MAX_CACHED_DEPTH_STATES {
            self.depth_states.clear();
        }
        self.depth_states.insert(state, created.clone());
        Ok(created)
    }

    fn texture(&self, id: u64) -> Result<&Texture, FrameError> {
        self.textures
            .get(&id)
            .ok_or(FrameError::Invalid("unknown texture"))
    }

    /// Fill a colour target with one colour in an otherwise empty pass.
    fn encode_clear(
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        texture: &ProtocolObject<dyn MTLTexture>,
        color: [f32; 4],
    ) -> Result<(), FrameError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: Attachment slot zero exists on every render pass.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(texture));
        attachment.setLoadAction(MTLLoadAction::Clear);
        let [red, green, blue, alpha] = color.map(f64::from);
        attachment.setClearColor(MTLClearColor {
            red,
            green,
            blue,
            alpha,
        });
        attachment.setStoreAction(MTLStoreAction::Store);
        Self::empty_pass(command, &pass)
    }

    /// Fill the given planes of a depth-stencil target; the other plane is
    /// preserved.
    fn encode_clear_depth(
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &Texture,
        depth: Option<f32>,
        stencil: Option<u8>,
    ) -> Result<(), FrameError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let load = |cleared: bool| {
            if cleared {
                MTLLoadAction::Clear
            } else {
                MTLLoadAction::Load
            }
        };
        let attachment = pass.depthAttachment();
        attachment.setTexture(Some(&target.texture));
        attachment.setLoadAction(load(depth.is_some()));
        attachment.setClearDepth(f64::from(depth.unwrap_or(0.0)));
        attachment.setStoreAction(MTLStoreAction::Store);
        if target.desc.format.has_stencil() {
            let attachment = pass.stencilAttachment();
            attachment.setTexture(Some(&target.texture));
            attachment.setLoadAction(load(stencil.is_some()));
            attachment.setClearStencil(u32::from(stencil.unwrap_or(0)));
            attachment.setStoreAction(MTLStoreAction::Store);
        }
        Self::empty_pass(command, &pass)
    }

    fn empty_pass(
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        pass: &MTLRenderPassDescriptor,
    ) -> Result<(), FrameError> {
        command
            .renderCommandEncoderWithDescriptor(pass)
            .ok_or_else(|| failed("renderCommandEncoderWithDescriptor"))?
            .endEncoding();
        Ok(())
    }

    fn encode_upload(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        id: u64,
        region: Region,
        fill: impl FnOnce(&mut Buffer),
        staging: &mut StagingRetirement<Buffer>,
    ) -> Result<(), FrameError> {
        let target = self.texture(id)?;
        let row = region.width as usize * target.desc.format.bytes_per_texel();
        // Check out from the pool and rewrite every byte the blit reads. The
        // buffer is not returned until this command buffer completes.
        let mut buffer = self
            .upload_staging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checkout(row * region.height as usize, |length| {
                self.device
                    .newBufferWithLength_options(length, MTLResourceOptions::StorageModeShared)
                    .ok_or_else(|| failed("newBufferWithLength"))
            })?;
        fill(&mut buffer);
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| failed("blitCommandEncoder"))?;
        // SAFETY: Validation placed the rectangle inside its level and sized
        // the staging bytes to its tightly packed rows.
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &buffer,
                0,
                row,
                row * region.height as usize,
                size(region.width, region.height),
                &target.texture,
                0,
                region.level as usize,
                MTLOrigin {
                    x: region.x as usize,
                    y: region.y as usize,
                    z: 0,
                },
            );
        }
        blit.endEncoding();
        staging.push(buffer);
        Ok(())
    }

    fn staging(&self, length: usize) -> Result<Staging, FrameError> {
        let buffer = self
            .device
            .newBufferWithLength_options(length, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| failed("newBufferWithLength"))?;
        Ok(Staging {
            buffer,
            len: length,
        })
    }

    fn encode_readback(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        id: u64,
        level: u32,
    ) -> Result<Pending, FrameError> {
        let source = self.texture(id)?;
        let desc = source.desc;
        let (width, height) = desc.level_extent(level);
        let texels = width as usize * height as usize;
        // Allocate before the encoder opens, so that a failure leaves none.
        let pending = if desc.format.has_stencil() {
            Pending::DepthStencil {
                depth: self.staging(texels * 4)?,
                stencil: self.staging(texels)?,
            }
        } else {
            Pending::Texels(self.staging(desc.level_bytes(level))?)
        };
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| failed("blitCommandEncoder"))?;
        let copy = |staging: &Staging, row: usize, option: MTLBlitOption| {
            // SAFETY: Validation bounded the level, the staging buffer holds
            // exactly `row` bytes for each of its rows, and the option names
            // a plane the format has.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                    &source.texture,
                    0,
                    level as usize,
                    ORIGIN,
                    size(width, height),
                    &staging.buffer,
                    0,
                    row,
                    row * height as usize,
                    option,
                );
            }
        };
        match &pending {
            Pending::DepthStencil { depth, stencil } => {
                copy(
                    depth,
                    width as usize * 4,
                    MTLBlitOption::DepthFromDepthStencil,
                );
                copy(
                    stencil,
                    width as usize,
                    MTLBlitOption::StencilFromDepthStencil,
                );
            }
            Pending::Texels(staging) => {
                copy(staging, desc.row_bytes(level), MTLBlitOption::None);
            }
        }
        blit.endEncoding();
        Ok(pending)
    }

    fn encode_pass(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        color: Option<u64>,
        depth: Option<u64>,
        passes: &[Op],
        clear: Option<[f32; 4]>,
        depth_clear: Option<(Option<f32>, Option<u8>)>,
    ) -> Result<(), FrameError> {
        let target = |backend: &Self, id: Option<u64>| {
            id.map(|id| {
                backend
                    .texture(id)
                    .map(|held| (held.desc, held.texture.clone()))
            })
            .transpose()
        };
        let color = target(self, color)?;
        let depth = target(self, depth)?;
        let Some(extent) = color.as_ref().or(depth.as_ref()).map(|(desc, _)| *desc) else {
            return Err(FrameError::Invalid("pass without a target"));
        };
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        if let Some((_, texture)) = &color {
            // SAFETY: Attachment slot zero exists on every render pass.
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(texture));
            if let Some(clear) = clear {
                let [red, green, blue, alpha] = clear.map(f64::from);
                attachment.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
                attachment.setLoadAction(MTLLoadAction::Clear);
            } else {
                attachment.setLoadAction(MTLLoadAction::Load);
            }
            attachment.setStoreAction(MTLStoreAction::Store);
        }
        if let Some((desc, texture)) = &depth {
            // The folded clear names the planes to overwrite; the others keep
            // whatever the target held.
            let (clear_depth, clear_stencil) = depth_clear.unwrap_or_default();
            let attachment = pass.depthAttachment();
            attachment.setTexture(Some(texture));
            if let Some(value) = clear_depth {
                attachment.setClearDepth(f64::from(value));
                attachment.setLoadAction(MTLLoadAction::Clear);
            } else {
                attachment.setLoadAction(MTLLoadAction::Load);
            }
            attachment.setStoreAction(MTLStoreAction::Store);
            if desc.format.has_stencil() {
                let attachment = pass.stencilAttachment();
                attachment.setTexture(Some(texture));
                if let Some(value) = clear_stencil {
                    attachment.setClearStencil(u32::from(value));
                    attachment.setLoadAction(MTLLoadAction::Clear);
                } else {
                    attachment.setLoadAction(MTLLoadAction::Load);
                }
                attachment.setStoreAction(MTLStoreAction::Store);
            }
        }
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| failed("renderCommandEncoderWithDescriptor"))?;
        let result = passes.iter().try_for_each(|op| {
            let Op::RenderPass { draws, .. } = op else {
                return Err(FrameError::Invalid("non-render operation in render pass"));
            };
            let mut remaining = draws.as_slice();
            while let Some(first) = remaining.first() {
                let count = if self.indirect_supported {
                    indirect_run(remaining)
                } else {
                    1
                };
                self.encode_draw(&encoder, extent, first, &remaining[1..count])?;
                remaining = &remaining[count..];
            }
            Ok(())
        });
        // An encoder must end even when a draw failed.
        encoder.endEncoding();
        result
    }

    fn encode_draw(
        &mut self,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        desc: TextureDesc,
        draw: &Draw,
        followers: &[Draw],
    ) -> Result<(), FrameError> {
        let pipeline = self.pipeline(draw.pipeline, false)?;
        let depth_state = draw
            .pipeline
            .depth
            .map(|state| self.depth_state(state))
            .transpose()?;
        let Some(rect) = clip_rect(draw, desc) else {
            return Ok(());
        };
        // Metal copies small transient streams into command storage immediately.
        // Keep versioned buffers reusable and large snapshots out of inline storage.
        let mut bind_stream = |slice: &BufferSlice, slot| -> Result<(), FrameError> {
            // SAFETY: draw validation bounds all reads in the selected stream.
            // Slots 0 and 3 are the vertex and instance byte streams.
            unsafe {
                if slice.cache_key.is_none() && (1..4096).contains(&slice.len) {
                    set_vertex_bytes(encoder, slice.as_slice(), slot);
                } else {
                    let (buffer, offset) = self.bind_slice(slice)?;
                    encoder.setVertexBuffer_offset_atIndex(Some(&buffer), offset, slot);
                }
            }
            Ok(())
        };
        bind_stream(&draw.vertices.data, 0)?;
        if let Some(stream) = &draw.instances {
            bind_stream(&stream.data, 3)?;
        }
        let count = draw.elements.count() / 3 * 3;
        let indices = match &draw.elements {
            Elements::Range { .. } => None,
            Elements::Indexed { indices, .. } => {
                // SAFETY: u32 has no padding. All words are initialized
                // and native ARM64 byte order matches Metal UInt32.
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        indices.as_ptr().cast::<u8>(),
                        std::mem::size_of_val(indices.as_slice()),
                    )
                };
                Some(self.new_buffer(bytes)?)
            }
        };
        let sampled = match (draw.texture, draw.sampler) {
            (Some(binding), Some(sampler)) => Some((self.view(binding)?, self.sampler(sampler)?)),
            _ => None,
        };
        let occluders = draw
            .occluders
            .map(|binding| self.view(binding))
            .transpose()?;
        encoder.setRenderPipelineState(&pipeline);
        if let Some(state) = &depth_state {
            encoder.setDepthStencilState(Some(state));
            encoder.setStencilReferenceValue(u32::from(draw.stencil_reference));
        }
        encoder.setCullMode(match draw.pipeline.cull {
            CullMode::None => MTLCullMode::None,
            CullMode::Front => MTLCullMode::Front,
            CullMode::Back => MTLCullMode::Back,
        });
        encoder.setFrontFacingWinding(if draw.pipeline.front_counter_clockwise {
            MTLWinding::CounterClockwise
        } else {
            MTLWinding::Clockwise
        });
        encoder.setViewport(MTLViewport {
            originX: f64::from(draw.viewport.x),
            originY: f64::from(draw.viewport.y),
            width: f64::from(draw.viewport.width),
            height: f64::from(draw.viewport.height),
            znear: f64::from(draw.viewport.min_depth),
            zfar: f64::from(draw.viewport.max_depth),
        });
        encoder.setScissorRect(rect);
        let instance_stride = draw.instances.as_ref().map_or(0, |stream| stream.stride);
        let mut parameters = [0u8; 8];
        parameters[..4].copy_from_slice(&draw.vertices.stride.to_le_bytes());
        parameters[4..].copy_from_slice(&instance_stride.to_le_bytes());
        // SAFETY: Validation bounded every vertex and instance record the
        // draw fetches inside its slice and sized both constant buffers to at
        // least 256 bytes, more than the programs read. Metal copies inline
        // bytes at once and retains bound buffers until the command buffer
        // completes.
        unsafe {
            set_vertex_bytes(encoder, draw.vertex_constants.as_slice(), 1);
            set_vertex_bytes(encoder, &parameters, 2);
            if draw.instances.is_none() {
                // A zero stride keeps the program from reading the records.
                set_vertex_bytes(encoder, &[0; 32], 3);
            }
            set_fragment_bytes(encoder, draw.pixel_constants.as_slice(), 0);
            if let Some((texture, sampler)) = &sampled {
                encoder.setFragmentTexture_atIndex(Some(texture), 0);
                encoder.setFragmentSamplerState_atIndex(Some(sampler.raw()), 0);
            }
            if let Some(texture) = &occluders {
                encoder.setFragmentTexture_atIndex(Some(texture), 1);
            }
            if !followers.is_empty() {
                replay_ranges(&self.device, encoder, draw, followers)?;
                self.indirect_draws = self.indirect_draws.saturating_add(1 + followers.len());
                return Ok(());
            }
            match (&draw.elements, &indices) {
                (Elements::Range { first, .. }, _) => {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                        MTLPrimitiveType::Triangle,
                        *first as usize,
                        count as usize,
                        draw.instance_count as usize,
                        draw.start_instance as usize,
                    );
                }
                (Elements::Indexed { base_vertex, .. }, Some(buffer)) => {
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        MTLPrimitiveType::Triangle,
                        count as usize,
                        MTLIndexType::UInt32,
                        buffer,
                        0,
                        draw.instance_count as usize,
                        *base_vertex as isize,
                        draw.start_instance as usize,
                    );
                }
                (Elements::Indexed { .. }, None) => return Err(failed("index buffer")),
            }
        }
        Ok(())
    }
}

// Shared storage identity avoids comparing arbitrarily large vertex snapshots.
// Constants are bounded and frequently captured separately for each draw.
fn indirect_run(draws: &[Draw]) -> usize {
    use crate::indirect_commands::{DEFAULT_INDIRECT_DRAW_THRESHOLD, MAX_INDIRECT_COMMANDS};
    let first = &draws[0];
    if draws.len() < DEFAULT_INDIRECT_DRAW_THRESHOLD
        || first.instances.is_some()
        || !matches!(first.elements, Elements::Range { count: 3.., .. })
    {
        return 1;
    }
    let stream = &first.vertices.data;
    let count = draws
        .iter()
        .take(MAX_INDIRECT_COMMANDS)
        .take_while(|draw| {
            let data = &draw.vertices.data;
            matches!(draw.elements, Elements::Range { count: 3.., .. })
                && draw.instances.is_none()
                && draw.pipeline == first.pipeline
                && draw.viewport == first.viewport
                && draw.scissor == first.scissor
                && draw.stencil_reference == first.stencil_reference
                && draw.texture == first.texture
                && draw.sampler == first.sampler
                && draw.occluders == first.occluders
                && draw.vertices.stride == first.vertices.stride
                && data.offset == stream.offset
                && data.len == stream.len
                && Arc::ptr_eq(&data.bytes, &stream.bytes)
                && draw.vertex_constants.as_slice() == first.vertex_constants.as_slice()
                && draw.pixel_constants.as_slice() == first.pixel_constants.as_slice()
        })
        .count();
    if count >= DEFAULT_INDIRECT_DRAW_THRESHOLD {
        count
    } else {
        1
    }
}

fn replay_ranges(
    device: &ProtocolObject<dyn MTLDevice>,
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    first: &Draw,
    followers: &[Draw],
) -> Result<(), FrameError> {
    use crate::indirect_commands::{
        IcbDescriptorBuilder, IndirectBatch, IndirectCommand, IndirectCommandTypes, replay,
    };
    let draws = followers.len() + 1;
    let descriptor = IcbDescriptorBuilder::new(draws)
        .command_types(IndirectCommandTypes::DRAW)
        .inherit_buffers(true)
        .inherit_pipeline_state(true)
        .build()
        .map_err(|_| failed("indirect draw descriptor"))?;
    let mut commands = Vec::with_capacity(draws);
    for draw in std::iter::once(first).chain(followers) {
        let Elements::Range { first, count } = draw.elements else {
            return Err(failed("indexed draw in indirect range"));
        };
        commands.push(IndirectCommand::Draw {
            vertex_start: first,
            vertex_count: count / 3 * 3,
            instance_count: draw.instance_count,
            base_instance: draw.start_instance,
        });
    }
    let batch = IndirectBatch {
        descriptor,
        commands,
        draws,
    };
    let icb = replay::allocate_icb(
        device,
        &batch.descriptor,
        MTLResourceOptions::StorageModeShared,
    )
    .ok_or_else(|| failed("newIndirectCommandBuffer"))?;
    let recorded = replay::record_batch(&icb, &batch, MTLPrimitiveType::Triangle, |_| None)
        .ok_or_else(|| failed("record indirect range"))?;
    replay::execute_icb(encoder, &icb, recorded);
    Ok(())
}

/// # Safety
///
/// `bytes` must be non-empty, at most 4096 bytes, and the slot must match the
/// program's declaration.
unsafe fn set_vertex_bytes(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    bytes: &[u8],
    slot: usize,
) {
    if let Some(pointer) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) {
        // SAFETY: The caller upholds the length and slot contract.
        unsafe { encoder.setVertexBytes_length_atIndex(pointer, bytes.len(), slot) };
    }
}

/// # Safety
///
/// As for [`set_vertex_bytes`].
unsafe fn set_fragment_bytes(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    bytes: &[u8],
    slot: usize,
) {
    if let Some(pointer) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) {
        // SAFETY: The caller upholds the length and slot contract.
        unsafe { encoder.setFragmentBytes_length_atIndex(pointer, bytes.len(), slot) };
    }
}

/// A completed readback exposed from its shared staging buffer.
struct Staging {
    buffer: Buffer,
    len: usize,
}

// SAFETY: The buffer is owned exclusively and, once handed out, is only read
// by the host after the GPU finished writing it.
unsafe impl Send for Staging {}

impl AsRef<[u8]> for Staging {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The command buffer that wrote the shared buffer completed
        // before this value was handed out, nothing writes it again, and
        // `len` is the length it was allocated with.
        unsafe {
            std::slice::from_raw_parts(self.buffer.contents().cast::<u8>().as_ptr(), self.len)
        }
    }
}

impl Staging {
    /// The staging bytes for rewriting, once the command buffer that filled
    /// them completed.
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` is exclusive access to the owned buffer, nothing
        // else writes it after completion, and `len` is the length it was
        // allocated with.
        unsafe {
            std::slice::from_raw_parts_mut(self.buffer.contents().cast::<u8>().as_ptr(), self.len)
        }
    }
}

/// A readback the command buffer is writing.
enum Pending {
    Texels(Staging),
    /// The two planes of a `D24S8` texture, combined once complete.
    DepthStencil {
        depth: Staging,
        stencil: Staging,
    },
}

/// Pack the stencil plane into the depth words of a `D24S8` readback, in
/// place: each four-byte depth texel becomes one little-endian word holding
/// the 24-bit UNORM depth and the 8-bit stencil.
///
/// Overwriting the depth staging buffer replaces the separate combined vector
/// the old `flat_map(..).collect()` allocated, and this operation itself
/// allocates nothing.
fn pack_depth_stencil(depths: &mut [u8], stencil: &[u8]) {
    let (words, _) = depths.as_chunks_mut::<4>();
    for (bytes, &stencil) in words.iter_mut().zip(stencil) {
        let depth = f64::from(f32::from_le_bytes(*bytes).clamp(0.0, 1.0));
        let unorm = (depth * 16_777_215.0).round() as u32;
        *bytes = (unorm | u32::from(stencil) << 24).to_le_bytes();
    }
}

impl Pending {
    fn finish(self) -> Readback {
        match self {
            Self::Texels(staging) => Box::new(staging),
            Self::DepthStencil { mut depth, stencil } => {
                pack_depth_stencil(depth.as_mut(), stencil.as_ref());
                Box::new(depth)
            }
        }
    }
}

/// How a newly created private texture is zeroed before its first use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitialClear {
    /// Clear the colour attachment of each mip level in a render pass.
    ColorPass,
    /// Clear the depth and stencil planes in a render pass.
    DepthPass,
    /// Upload zeroes through a staging buffer and a blit.
    Upload,
}

/// The cheapest correct zero-fill for `desc`.
///
/// A render pass clears an attachment, so it needs render-target usage;
/// sampled-only colour textures keep the zero upload. Depth-stencil textures
/// are always render targets of exactly one mip level.
fn initial_clear(desc: &TextureDesc) -> InitialClear {
    if desc.depth_stencil {
        InitialClear::DepthPass
    } else if desc.render_target {
        InitialClear::ColorPass
    } else {
        InitialClear::Upload
    }
}

/// Longest a texture waits for its initial clear.
const CREATION_TIMEOUT: Duration = Duration::from_secs(30);

struct MetalSubmission {
    timeline: Arc<MetalTimeline>,
    /// Present until the command buffer's completion is collected.
    ticket: Option<MetalTimelineTicket>,
    readbacks: Option<Vec<Pending>>,
    /// Upload staging buffers the command buffer reads; returned to the
    /// pool only after it completed.
    staging: StagingRetirement<Buffer>,
}

/// Collect `ticket`, waiting at most `timeout`; it is kept while pending.
fn collect(
    timeline: &MetalTimeline,
    ticket: &mut Option<MetalTimelineTicket>,
    timeout: Duration,
) -> Result<bool, FrameError> {
    let Some(held) = ticket.as_ref() else {
        return Ok(true);
    };
    let started = Instant::now();
    loop {
        match timeline.wait_ticket(held, timeout.saturating_sub(started.elapsed())) {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() >= timeout => return Ok(false),
            Ok(None) => {}
            Err(error) => {
                *ticket = None;
                return Err(error.into());
            }
        }
    }
    *ticket = None;
    Ok(true)
}

impl Submission for MetalSubmission {
    fn wait(&mut self, timeout: Duration) -> Result<Option<Vec<Readback>>, FrameError> {
        if self.readbacks.is_none() {
            return Err(FrameError::Invalid("submission results already taken"));
        }
        if !collect(&self.timeline, &mut self.ticket, timeout)? {
            return Ok(None);
        }
        // The command buffer completed: its upload staging buffers are idle.
        self.staging.retire();
        Ok(self
            .readbacks
            .take()
            .map(|readbacks| readbacks.into_iter().map(Pending::finish).collect()))
    }
}

impl Drop for MetalSubmission {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            self.timeline.abandon(ticket);
        }
    }
}

impl FrameBackend for MetalFrameBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::MetalNative
    }

    fn create_texture(&mut self, id: u64, desc: TextureDesc) -> Result<(), FrameError> {
        desc.validate()?;
        if self.textures.contains_key(&id) {
            return Err(FrameError::Invalid("texture identity already used"));
        }
        autoreleasepool(|_| {
            // SAFETY: Validation bounded both dimensions to the texture limit.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    pixel_format(desc.format),
                    desc.width as usize,
                    desc.height as usize,
                    false,
                )
            };
            // SAFETY: Validation bounded the level count by the full chain.
            unsafe { descriptor.setMipmapLevelCount(desc.mip_levels as usize) };
            descriptor.setStorageMode(MTLStorageMode::Private);
            let mut usage = MTLTextureUsage::ShaderRead;
            if desc.render_target || desc.depth_stencil {
                usage |= MTLTextureUsage::RenderTarget;
            }
            descriptor.setUsage(usage);
            let texture = self
                .device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| failed("newTextureWithDescriptor"))?;
            self.textures.insert(id, Texture { desc, texture });
            // Private storage starts undefined; the contract is zero texels.
            // A clear render pass writes the attachment directly, so it costs
            // one pass instead of a staging write plus a blit read and write.
            let mut staging = StagingRetirement::new(Arc::clone(&self.upload_staging));
            let (_, ticket) = self.commit(|backend, command| match initial_clear(&desc) {
                InitialClear::DepthPass => {
                    let stencil = desc.format.has_stencil().then_some(0);
                    Self::encode_clear_depth(command, backend.texture(id)?, Some(0.0), stencil)
                }
                InitialClear::ColorPass => (0..desc.mip_levels).try_for_each(|level| {
                    let target = backend.view(TextureBinding {
                        id,
                        first_level: level,
                        levels: 1,
                    })?;
                    Self::encode_clear(command, &target, [0.0; 4])
                }),
                InitialClear::Upload => (0..desc.mip_levels).try_for_each(|level| {
                    let zeros = vec![0; desc.level_bytes(level)];
                    backend.encode_upload(
                        command,
                        id,
                        Region::whole(&desc, level),
                        |buffer| buffer.write_upload(&zeros),
                        &mut staging,
                    )
                }),
            })?;
            // Later submissions follow it on the timeline; waiting here only
            // surfaces a failure to the creation that caused it.
            if collect(&self.timeline, &mut Some(ticket), CREATION_TIMEOUT)? {
                // Completed: the zero-fill staging buffers are idle again.
                staging.retire();
                Ok(())
            } else {
                Err(failed("texture initialization"))
            }
        })
    }

    fn destroy_texture(&mut self, id: u64) {
        self.textures.remove(&id);
        // A cached view retains its parent texture: drop the views with it,
        // both so the texture can actually free and so a reused id can never
        // bind a view of the destroyed one.
        self.views.retain(|&(view_id, _, _), _| view_id != id);
    }

    fn prepare_pipeline(&mut self, desc: PipelineDesc) -> Result<(), FrameError> {
        if !self.pipelines.contains_key(&PipelineKey::from(desc))
            && (self.prewarm
                || self
                    .history
                    .as_ref()
                    .is_some_and(|h| h.should_prepare(desc)))
        {
            desc.validate()?;
            autoreleasepool(|_| self.pipeline(desc, true).map(|_| ()))?;
        }
        Ok(())
    }

    fn submit(&mut self, ops: &[Op]) -> Result<Box<dyn Submission>, FrameError> {
        for op in ops {
            validate_op(op, |id| self.textures.get(&id).map(|texture| texture.desc))?;
        }
        autoreleasepool(|_| {
            let ((readbacks, encoders, staging), ticket) =
                self.commit(|backend, command| backend.encode_ops(command, ops))?;
            if let Some(history) = &mut self.history {
                for op in ops {
                    if let Op::RenderPass { draws, .. } = op {
                        for draw in draws {
                            history.record(draw.pipeline);
                        }
                    }
                }
            }
            self.last_render_encoders = encoders;
            Ok(Box::new(MetalSubmission {
                timeline: Arc::clone(&self.timeline),
                ticket: Some(ticket),
                readbacks: Some(readbacks),
                staging,
            }) as Box<dyn Submission>)
        })
    }

    fn pipeline_cache(&self) -> PipelineCacheStats {
        self.cache
    }
}

#[cfg(all(test, feature = "gpu-tests"))]
mod tests {
    use xenora_frame::{VertexStream, Viewport};

    use super::*;

    const TARGET: u64 = 1;
    const DEPTH: u64 = 2;
    const IDENTITY: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];

    fn surface(width: u32, height: u32, format: Format) -> TextureDesc {
        TextureDesc {
            width,
            height,
            mip_levels: 1,
            format,
            render_target: !format.is_depth(),
            depth_stencil: format.is_depth(),
        }
    }

    fn constants(values: &[f32]) -> BufferSlice {
        let mut bytes: Vec<u8> = values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        bytes.resize(256, 0);
        BufferSlice::snapshot(bytes)
    }

    /// A triangle that covers the whole target at clip-space depth `z`.
    fn cover(size: u32, z: f32) -> Draw {
        let corners = [
            ([-1.0f32, 1.0, z, 1.0], [1.0f32; 4]),
            ([3.0, 1.0, z, 1.0], [1.0; 4]),
            ([-1.0, -3.0, z, 1.0], [1.0; 4]),
        ];
        let mut vertices = Vec::new();
        for (position, attribute) in corners {
            vertices.extend(position.iter().flat_map(|value| value.to_le_bytes()));
            vertices.extend(attribute.iter().flat_map(|value| value.to_le_bytes()));
        }
        let mut call = Draw {
            pipeline: PipelineDesc::color(Program::Color, Format::Rgba8Unorm),
            viewport: Viewport {
                x: 0.0,
                y: 0.0,
                width: size as f32,
                height: size as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            },
            scissor: None,
            vertices: VertexStream {
                data: BufferSlice::snapshot(vertices),
                stride: 32,
            },
            elements: Elements::Range { first: 0, count: 3 },
            vertex_constants: constants(&IDENTITY),
            pixel_constants: constants(&[1.0; 4]),
            texture: None,
            sampler: None,
            occluders: None,
            instances: None,
            instance_count: 1,
            start_instance: 0,
            stencil_reference: 0,
        };
        call.pipeline.depth = Some(DepthState {
            format: Format::D32Float,
            test: true,
            write: true,
            compare: CompareFunction::Less,
            stencil: StencilMode::Disabled,
        });
        call
    }

    fn wait(backend: &mut MetalFrameBackend, ops: &[Op]) -> Vec<Readback> {
        let mut submission = backend.submit(ops).expect("submit");
        submission
            .wait(Duration::from_secs(20))
            .expect("execution")
            .expect("completion")
    }

    #[test]
    fn a_depth_clear_folds_into_the_following_pass() {
        let gpu = NativeCompute::new().expect("native Metal device");
        let mut backend = MetalFrameBackend::new(&gpu).expect("frame backend");
        let size = 16;
        backend
            .create_texture(TARGET, surface(size, size, Format::Rgba8Unorm))
            .expect("target");
        backend
            .create_texture(DEPTH, surface(size, size, Format::D32Float))
            .expect("depth");
        let results = wait(
            &mut backend,
            &[
                Op::ClearDepthStencil {
                    id: DEPTH,
                    depth: Some(1.0),
                    stencil: None,
                },
                Op::RenderPass {
                    color: Some(TARGET),
                    depth: Some(DEPTH),
                    draws: vec![cover(size, 0.5)],
                },
                Op::ReadTexture {
                    id: DEPTH,
                    level: 0,
                },
            ],
        );
        // The clear is the pass's load action, so one encoder serves both.
        assert_eq!(backend.last_render_encoder_count(), 1);
        // The clear ran before the draws: 1.0 let every pixel through the
        // less test and 0.5 replaced it. A clear after the draws would leave
        // 1.0, and no clear at all would leave the created 0.0.
        let bytes: &[u8] = AsRef::<[u8]>::as_ref(&*results[0]);
        let depths: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| f32::from_le_bytes(*word))
            .collect();
        assert!(depths.iter().all(|depth| *depth == 0.5), "{depths:?}");

        // A clear with no matching pass after it still needs its own encoder,
        // so the fold must not swallow it.
        let mut plain = cover(size, 0.5);
        plain.pipeline.depth = None;
        wait(
            &mut backend,
            &[
                Op::ClearDepthStencil {
                    id: DEPTH,
                    depth: Some(1.0),
                    stencil: None,
                },
                Op::RenderPass {
                    color: Some(TARGET),
                    depth: None,
                    draws: vec![plain],
                },
            ],
        );
        assert_eq!(backend.last_render_encoder_count(), 2);
        backend.destroy_texture(DEPTH);
        backend.destroy_texture(TARGET);
    }
}

#[cfg(test)]
mod clear_tests {
    use super::*;

    fn texture(
        mip_levels: u32,
        format: Format,
        render_target: bool,
        depth_stencil: bool,
    ) -> TextureDesc {
        TextureDesc {
            width: 8,
            height: 8,
            mip_levels,
            format,
            render_target,
            depth_stencil,
        }
    }

    /// A private colour render target is zeroed by clear passes, one per mip
    /// level, not by the staging upload plus blit.
    #[test]
    fn color_render_targets_clear_in_a_pass() {
        let target = texture(3, Format::Rgba8Unorm, true, false);
        assert_eq!(initial_clear(&target), InitialClear::ColorPass);
        assert_ne!(initial_clear(&target), InitialClear::Upload);
    }

    /// A sampled-only colour texture cannot be a render attachment, so it
    /// keeps the upload path.
    #[test]
    fn sampled_only_color_textures_upload() {
        let sampled = texture(1, Format::Rgba8Unorm, false, false);
        assert_eq!(initial_clear(&sampled), InitialClear::Upload);
    }

    /// Depth-stencil textures keep the depth clear pass.
    #[test]
    fn depth_stencil_textures_clear_depth() {
        let depth = texture(1, Format::D32Float, false, true);
        assert_eq!(initial_clear(&depth), InitialClear::DepthPass);
    }
}

#[cfg(test)]
mod readback_allocation_tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::hint::black_box;

    use super::*;

    /// Counts heap allocations per thread, like the mixer regression guard.
    struct CountingAllocator;

    thread_local! {
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    fn record() {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }

    // SAFETY: every method forwards its arguments unchanged to the system
    // allocator and adds only a per-thread counter update that allocates
    // nothing, so recording cannot recurse.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record();
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record();
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            record();
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL: CountingAllocator = CountingAllocator;

    fn counted(work: impl FnOnce()) -> usize {
        ALLOCATIONS.with(|count| count.set(0));
        work();
        ALLOCATIONS.with(Cell::get)
    }

    /// The D24S8 readback pack is the recurring host work in the frame path
    /// that can be measured without a GPU. It rewrites the depth staging
    /// buffer in place, so it must not allocate at all, and it must produce
    /// exactly the bytes the old separate combined vector held.
    #[test]
    fn frame_depth_stencil_pack_allocates_nothing() {
        let texels = 16u32 * 16;
        let mut depths: Vec<u8> = (0..texels)
            .flat_map(|texel| (texel as f32 / 512.0).to_le_bytes())
            .collect();
        let stencil: Vec<u8> = (0..texels).map(|texel| texel as u8).collect();
        // The bytes the removed `flat_map(..).collect()` produced.
        let expected: Vec<u8> = depths
            .as_chunks::<4>()
            .0
            .iter()
            .zip(&stencil)
            .flat_map(|(&bytes, &stencil)| {
                let depth = f64::from(f32::from_le_bytes(bytes).clamp(0.0, 1.0));
                let unorm = (depth * 16_777_215.0).round() as u32;
                (unorm | u32::from(stencil) << 24).to_le_bytes()
            })
            .collect();

        let measured = counted(|| {
            pack_depth_stencil(black_box(&mut depths), black_box(&stencil));
        });

        assert_eq!(depths, expected);
        assert_eq!(measured, 0, "the in-place pack must not allocate");
    }
}

#[cfg(test)]
mod upload_staging_tests {
    use super::*;

    fn strip(y: u32, rows: &[u8]) -> Op {
        Op::UploadTexture {
            id: 7,
            region: Region {
                x: 1,
                y,
                width: 1,
                height: rows.len() as u32,
                level: 0,
            },
            bytes: Arc::new(rows.iter().flat_map(|&v| [v; 4]).collect()),
        }
    }

    #[test]
    fn merged_strips_bridge_gaps_and_overwrite_in_order() {
        let ops = [
            strip(4, &[4, 5]),
            strip(2, &[2]),
            strip(3, &[3, 9]),
            strip(7, &[7]),
        ];
        let Op::UploadTexture { region, .. } = &ops[0] else {
            unreachable!()
        };
        let (area, count) = upload_run(&ops, 7, *region, 4);
        assert_eq!((area.y, area.height, count), (2, 4, 3));
        let mut buffer = FakeBuffer {
            bytes: vec![0xff; 20],
        };
        stage_strips(&mut buffer, area, 4, &ops[..count]);
        assert_eq!(
            buffer.bytes,
            [[2; 4], [3; 4], [9; 4], [5; 4], [255; 4]].concat()
        );
        assert_eq!(upload_run(&ops[..2], 7, *region, 4), (*region, 1));
        let split = [
            ops[0].clone(),
            Op::ReadTexture { id: 7, level: 0 },
            strip(6, &[6]),
        ];
        assert_eq!(upload_run(&split, 7, *region, 4), (*region, 1));
    }

    #[test]
    fn strip_plans_match_sequential_writes_for_every_four_row_order() {
        for order in 0..256usize {
            let mut expected = [0xff; 16];
            let ops: Vec<_> = (0..4)
                .map(|i| {
                    let y = (order >> (2 * i)) & 3;
                    expected[y * 4..y * 4 + 4].fill(i as u8);
                    strip(y as u32, &[i as u8])
                })
                .collect();
            let mut pending = ops.as_slice();
            let mut actual = [0xff; 16];
            while let Some(Op::UploadTexture { region, .. }) = pending.first() {
                let (area, count) = upload_run(pending, 7, *region, 4);
                let mut buffer = FakeBuffer {
                    bytes: vec![0xaa; area.height as usize * 4],
                };
                stage_strips(&mut buffer, area, 4, &pending[..count]);
                let start = area.y as usize * 4;
                actual[start..start + buffer.bytes.len()].copy_from_slice(&buffer.bytes);
                pending = &pending[count..];
            }
            assert_eq!(actual, expected, "order {order}");
        }
    }

    #[test]
    fn resting_upload_requires_same_storage_and_destination() {
        let first = strip(1, &[1]);
        assert!(resting_upload(&first, &first.clone()));
        assert!(!resting_upload(&first, &strip(1, &[2])));
        let mut moved = first.clone();
        if let Op::UploadTexture { region, .. } = &mut moved {
            region.y += 1;
        }
        assert!(!resting_upload(&first, &moved));
    }

    /// A CPU stand-in for a staging buffer. The pool bookkeeping and upload
    /// copy are the same code the Metal path runs; only the buffer object
    /// differs, so this proves reuse accounting and byte preservation
    /// without a GPU.
    struct FakeBuffer {
        bytes: Vec<u8>,
    }

    impl StagingBuffer for FakeBuffer {
        fn length(&self) -> usize {
            self.bytes.len()
        }

        fn write_at(&mut self, offset: usize, bytes: &[u8]) {
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    fn checkout(
        pool: &Arc<Mutex<UploadStagingPool<FakeBuffer>>>,
        allocations: &mut u64,
        length: usize,
    ) -> FakeBuffer {
        pool.lock()
            .unwrap()
            .checkout(length, |length| {
                *allocations += 1;
                Ok(FakeBuffer {
                    bytes: vec![0; length],
                })
            })
            .unwrap()
    }

    /// A buffer is reused only after its command completed, and a reused
    /// (possibly oversized) buffer still receives exactly the upload bytes.
    #[test]
    fn completed_uploads_reuse_staging_and_preserve_bytes() {
        let pool = Arc::new(Mutex::new(UploadStagingPool::<FakeBuffer>::default()));
        let mut allocations = 0;

        let first_payload: Vec<u8> = (0..64).map(|byte| byte as u8).collect();
        let mut first = checkout(&pool, &mut allocations, 64);
        first.write_upload(&first_payload);
        assert_eq!(&first.bytes[..first_payload.len()], &first_payload[..]);

        // The first command has not completed, so its buffer is still held
        // and the second upload must allocate a distinct one.
        let mut pending = StagingRetirement::new(Arc::clone(&pool));
        pending.push(first);
        let second_payload = [0x5A; 32];
        let mut second = checkout(&pool, &mut allocations, second_payload.len());
        second.write_upload(&second_payload);
        assert_eq!(allocations, 2);
        assert_eq!(&second.bytes[..second_payload.len()], &second_payload[..]);

        // Completion retires both; the next upload reuses instead of
        // allocating and still delivers exact bytes.
        pending.push(second);
        pending.retire();
        let mut reused = checkout(&pool, &mut allocations, 32);
        let third_payload = [0xC3; 32];
        reused.write_upload(&third_payload);
        assert_eq!(allocations, 2, "completed uploads must be reused");
        assert_eq!(&reused.bytes[..third_payload.len()], &third_payload[..]);
        let (allocated, reused_count) = {
            let pool = pool.lock().unwrap();
            (pool.allocations, pool.reuses)
        };
        assert_eq!((allocated, reused_count), (2, 1));
    }
}
