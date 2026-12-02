// SPDX-License-Identifier: GPL-3.0-or-later

//! Native Metal execution of the synthetic frame pipeline.
//!
//! Textures live in private storage and keep their contents between
//! submissions. Each submission is one command buffer: texture uploads and
//! readbacks are blits, and each render pass is one render encoder. The
//! programs are authored MSL, independent of the software reference in
//! `xenora-frame`; nothing here translates console shaders.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLIndexType, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions, MTLScissorRect,
    MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage, MTLViewport,
};
use xenora_frame::{
    BackendKind, BufferSlice, Draw, Elements, Format, FrameBackend, FrameError, Op,
    PipelineCacheStats, PipelineDesc, Program, Readback, Region, SamplerDesc, Submission,
    TextureBinding, TextureDesc, validate_op,
};

use crate::compute::{check_command_status, compile_options, is_terminal};
use crate::sampler::MetalSampler;
use crate::{MetalError, NativeCompute};

/// Default-heap buffer copies kept between submissions.
const MAX_CACHED_BUFFERS: usize = 256;
/// Sampler states kept between submissions.
const MAX_CACHED_SAMPLERS: usize = 64;

const PROGRAMS: &str = r"
#include <metal_stdlib>
using namespace metal;

struct DrawParameters { uint vertex_stride; };

struct Varyings {
    float4 position [[position]];
    float4 attribute;
};

vertex Varyings xenora_frame_vertex(
    uint vertex_id [[vertex_id]],
    const device uchar *vertices [[buffer(0)]],
    constant float4 *rows [[buffer(1)]],
    constant DrawParameters &draw [[buffer(2)]])
{
    const device packed_float4 *record = reinterpret_cast<const device packed_float4 *>(
        vertices + size_t(vertex_id) * draw.vertex_stride);
    const float4 position = float4(record[0]);
    Varyings out;
    out.position = float4(dot(rows[0], position), dot(rows[1], position),
                          dot(rows[2], position), dot(rows[3], position));
    out.attribute = float4(record[1]);
    return out;
}

fragment float4 xenora_frame_color(
    Varyings in [[stage_in]],
    constant float4 *constants [[buffer(0)]])
{
    return in.attribute * constants[0];
}

fragment float4 xenora_frame_textured(
    Varyings in [[stage_in]],
    constant float4 *constants [[buffer(0)]],
    texture2d<float> source [[texture(0)]],
    sampler point_or_linear [[sampler(0)]])
{
    const float lod = constants[1].x;
    const float2 uv = in.attribute.xy;
    const float4 texel = lod >= 0.0
        ? source.sample(point_or_linear, uv, level(lod))
        : source.sample(point_or_linear, uv);
    return texel * constants[0];
}
";

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type CommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;

struct Texture {
    desc: TextureDesc,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// The native implementation of [`FrameBackend`].
pub struct MetalFrameBackend {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    textures: HashMap<u64, Texture>,
    pipelines: HashMap<PipelineDesc, Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    /// Native copies of default-heap buffers by identity: version and bytes.
    buffers: HashMap<u64, (u64, Buffer)>,
    samplers: Vec<MetalSampler>,
    cache: PipelineCacheStats,
}

// SAFETY: The backend is used only through `&mut self`, so its queue,
// textures, buffers and pipeline states are reached by one thread at a time.
// Metal allows these retained objects to move between threads.
unsafe impl Send for MetalFrameBackend {}

fn failed(operation: &'static str) -> FrameError {
    FrameError::Backend(format!("{operation} failed"))
}

impl From<MetalError> for FrameError {
    fn from(error: MetalError) -> Self {
        Self::Backend(error.to_string())
    }
}

fn pixel_format(format: Format) -> MTLPixelFormat {
    match format {
        Format::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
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

impl MetalFrameBackend {
    /// A backend on the device of `gpu`, with its own command queue.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue or the program library cannot be built.
    pub fn new(gpu: &NativeCompute) -> Result<Self, MetalError> {
        autoreleasepool(|_| {
            let device = gpu.device().retain();
            let queue = device
                .newCommandQueue()
                .ok_or_else(|| MetalError::new("newCommandQueue", "frame queue unavailable"))?;
            let options = compile_options()?;
            let library = device
                .newLibraryWithSource_options_error(&NSString::from_str(PROGRAMS), Some(&options))
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })?;
            Ok(Self {
                device,
                queue,
                library,
                textures: HashMap::new(),
                pipelines: HashMap::new(),
                buffers: HashMap::new(),
                samplers: Vec::new(),
                cache: PipelineCacheStats::default(),
            })
        })
    }

    fn command_buffer(&self) -> Result<CommandBuffer, FrameError> {
        self.queue
            .commandBuffer()
            .ok_or_else(|| failed("commandBuffer"))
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
        // Command buffers already encoded keep their own reference.
        self.buffers.insert(id, (version, buffer.clone()));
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
    fn view(
        &self,
        binding: TextureBinding,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, FrameError> {
        let source = self.texture(binding.id)?;
        if binding.first_level == 0 && binding.levels == source.desc.mip_levels {
            return Ok(source.texture.clone());
        }
        // SAFETY: Validation bounded the level range inside the texture, and
        // a 2D view of one slice keeps the pixel format.
        unsafe {
            source
                .texture
                .newTextureViewWithPixelFormat_textureType_levels_slices(
                    pixel_format(source.desc.format),
                    MTLTextureType::Type2D,
                    NSRange::new(binding.first_level as usize, binding.levels as usize),
                    NSRange::new(0, 1),
                )
        }
        .ok_or_else(|| failed("newTextureView"))
    }

    fn pipeline(
        &mut self,
        desc: PipelineDesc,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, FrameError> {
        if let Some(pipeline) = self.pipelines.get(&desc) {
            self.cache.hits += 1;
            return Ok(pipeline.clone());
        }
        let function = |name: &str| {
            self.library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| failed("newFunctionWithName"))
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&*function("xenora_frame_vertex")?));
        let fragment = match desc.program {
            Program::Color => "xenora_frame_color",
            Program::Textured => "xenora_frame_textured",
        };
        descriptor.setFragmentFunction(Some(&*function(fragment)?));
        // SAFETY: Attachment slot zero exists on every render pipeline.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(pixel_format(desc.color_format));
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| FrameError::Backend(error.localizedDescription().to_string()))?;
        self.cache.misses += 1;
        self.pipelines.insert(desc, pipeline.clone());
        Ok(pipeline)
    }

    fn texture(&self, id: u64) -> Result<&Texture, FrameError> {
        self.textures
            .get(&id)
            .ok_or(FrameError::Invalid("unknown texture"))
    }

    /// Fill a render target, or leave an empty pass that only clears.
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
        command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| failed("renderCommandEncoderWithDescriptor"))?
            .endEncoding();
        Ok(())
    }

    fn encode_upload(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        id: u64,
        region: Region,
        bytes: &[u8],
    ) -> Result<(), FrameError> {
        let target = self.texture(id)?;
        let staging = self.new_buffer(bytes)?;
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| failed("blitCommandEncoder"))?;
        let row = region.width as usize * target.desc.format.bytes_per_texel();
        // SAFETY: Validation placed the rectangle inside its level and sized
        // the staging bytes to its tightly packed rows.
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &staging,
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
        Ok(())
    }

    fn encode_readback(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        id: u64,
        level: u32,
    ) -> Result<(Buffer, usize), FrameError> {
        let source = self.texture(id)?;
        let desc = source.desc;
        let length = desc.level_bytes(level);
        let (width, height) = desc.level_extent(level);
        let staging = self
            .device
            .newBufferWithLength_options(length, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| failed("newBufferWithLength"))?;
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| failed("blitCommandEncoder"))?;
        // SAFETY: Validation bounded the level, and the staging buffer holds
        // exactly the tightly packed rows that its whole extent produces.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &source.texture,
                0,
                level as usize,
                ORIGIN,
                size(width, height),
                &staging,
                0,
                desc.row_bytes(level),
                length,
            );
        }
        blit.endEncoding();
        Ok((staging, length))
    }

    fn encode_pass(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        color: u64,
        draws: &[Draw],
    ) -> Result<(), FrameError> {
        let (desc, texture) = {
            let target = self.texture(color)?;
            (target.desc, target.texture.clone())
        };
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: Attachment slot zero exists on every render pass.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&texture));
        attachment.setLoadAction(MTLLoadAction::Load);
        attachment.setStoreAction(MTLStoreAction::Store);
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| failed("renderCommandEncoderWithDescriptor"))?;
        let result = draws
            .iter()
            .try_for_each(|draw| self.encode_draw(&encoder, desc, draw));
        // An encoder must end even when a draw failed.
        encoder.endEncoding();
        result
    }

    fn encode_draw(
        &mut self,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        desc: TextureDesc,
        draw: &Draw,
    ) -> Result<(), FrameError> {
        let pipeline = self.pipeline(draw.pipeline)?;
        let Some(rect) = clip_rect(draw, desc) else {
            return Ok(());
        };
        let (vertices, vertex_offset) = self.bind_slice(&draw.vertices.data)?;
        let count = draw.elements.count() / 3 * 3;
        let indices = match &draw.elements {
            Elements::Range { .. } => None,
            Elements::Indexed { indices, .. } => {
                let bytes: Vec<u8> = indices
                    .iter()
                    .flat_map(|index| index.to_le_bytes())
                    .collect();
                Some(self.new_buffer(&bytes)?)
            }
        };
        let sampled = match (draw.texture, draw.sampler) {
            (Some(binding), Some(sampler)) => Some((self.view(binding)?, self.sampler(sampler)?)),
            _ => None,
        };
        encoder.setRenderPipelineState(&pipeline);
        encoder.setViewport(MTLViewport {
            originX: f64::from(draw.viewport.x),
            originY: f64::from(draw.viewport.y),
            width: f64::from(draw.viewport.width),
            height: f64::from(draw.viewport.height),
            znear: f64::from(draw.viewport.min_depth),
            zfar: f64::from(draw.viewport.max_depth),
        });
        encoder.setScissorRect(rect);
        let stride = draw.vertices.stride.to_le_bytes();
        // SAFETY: Validation bounded every vertex the draw fetches inside the
        // vertex slice and sized both constant buffers to at least 256 bytes,
        // more than the programs read. Metal copies inline bytes at once and
        // retains bound buffers until the command buffer completes.
        unsafe {
            encoder.setVertexBuffer_offset_atIndex(Some(&vertices), vertex_offset, 0);
            set_vertex_bytes(encoder, draw.vertex_constants.as_slice(), 1);
            set_vertex_bytes(encoder, &stride, 2);
            set_fragment_bytes(encoder, draw.pixel_constants.as_slice(), 0);
            if let Some((texture, sampler)) = &sampled {
                encoder.setFragmentTexture_atIndex(Some(texture), 0);
                encoder.setFragmentSamplerState_atIndex(Some(sampler.raw()), 0);
            }
            match (&draw.elements, &indices) {
                (Elements::Range { first, .. }, _) => {
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        *first as usize,
                        count as usize,
                    );
                }
                (Elements::Indexed { base_vertex, .. }, Some(buffer)) => {
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        MTLPrimitiveType::Triangle,
                        count as usize,
                        MTLIndexType::UInt32,
                        buffer,
                        0,
                        1,
                        *base_vertex as isize,
                        0,
                    );
                }
                (Elements::Indexed { .. }, None) => return Err(failed("index buffer")),
            }
        }
        Ok(())
    }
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

struct MetalSubmission {
    command: CommandBuffer,
    readbacks: Option<Vec<Staging>>,
}

// SAFETY: The submission owns its committed command buffer, which Metal lets
// another thread query and release; every use goes through `&mut self`.
unsafe impl Send for MetalSubmission {}

impl Submission for MetalSubmission {
    fn wait(&mut self, timeout: Duration) -> Result<Option<Vec<Readback>>, FrameError> {
        let started = Instant::now();
        loop {
            let status = self.command.status();
            if is_terminal(status) {
                check_command_status(&self.command, status)?;
                let readbacks = self
                    .readbacks
                    .take()
                    .ok_or(FrameError::Invalid("submission results already taken"))?;
                return Ok(Some(
                    readbacks
                        .into_iter()
                        .map(|staging| Box::new(staging) as Readback)
                        .collect(),
                ));
            }
            if started.elapsed() >= timeout {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_micros(50));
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
            if desc.render_target {
                usage |= MTLTextureUsage::RenderTarget;
            }
            descriptor.setUsage(usage);
            let texture = self
                .device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| failed("newTextureWithDescriptor"))?;
            self.textures.insert(id, Texture { desc, texture });
            // Private storage starts undefined; the contract is zero texels.
            let command = self.command_buffer()?;
            for level in 0..desc.mip_levels {
                let zeros = vec![0; desc.level_bytes(level)];
                self.encode_upload(&command, id, Region::whole(&desc, level), &zeros)?;
            }
            command.commit();
            Ok(())
        })
    }

    fn destroy_texture(&mut self, id: u64) {
        self.textures.remove(&id);
    }

    fn submit(&mut self, ops: &[Op]) -> Result<Box<dyn Submission>, FrameError> {
        for op in ops {
            validate_op(op, |id| self.textures.get(&id).map(|texture| texture.desc))?;
        }
        autoreleasepool(|_| {
            let command = self.command_buffer()?;
            let mut readbacks = Vec::new();
            for op in ops {
                match op {
                    Op::UploadTexture { id, region, bytes } => {
                        self.encode_upload(&command, *id, *region, bytes)?;
                    }
                    Op::ClearColor { id, color } => {
                        Self::encode_clear(&command, &self.texture(*id)?.texture, *color)?;
                    }
                    Op::RenderPass { color, draws } => self.encode_pass(&command, *color, draws)?,
                    Op::ReadTexture { id, level } => {
                        let (buffer, len) = self.encode_readback(&command, *id, *level)?;
                        readbacks.push(Staging { buffer, len });
                    }
                }
            }
            command.commit();
            Ok(Box::new(MetalSubmission {
                command,
                readbacks: Some(readbacks),
            }) as Box<dyn Submission>)
        })
    }

    fn pipeline_cache(&self) -> PipelineCacheStats {
        self.cache
    }
}
