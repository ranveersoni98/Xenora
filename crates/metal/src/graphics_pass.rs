// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded constant-buffer, multiple-render-target and depth render passes.
//!
//! This module is the native render primitive behind the synthetic guest
//! graphics ABI. It deliberately keeps the contract small: trusted MSL,
//! triangle draws, up to four color targets, optional Depth32Float, bounded
//! constant buffers and exact synchronous readback. It is not a general Metal
//! renderer and makes no Xbox hardware compatibility claim.

use std::ffi::c_void;
use std::ptr::{NonNull, copy_nonoverlapping};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLAutoreleasedRenderPipelineReflection, MTLBinding, MTLBindingType, MTLBuffer, MTLClearColor,
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLLoadAction, MTLOrigin,
    MTLPipelineOption, MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage, MTLViewport,
};

use super::{
    DepthState, MetalError, NativeCompute, checked_threadgroups, compile_options, complete_command,
    find_function, validate_source,
};

/// Maximum width of one bounded graphics pass.
pub const MAX_GRAPHICS_PASS_WIDTH: usize = 1920;
/// Maximum height of one bounded graphics pass.
pub const MAX_GRAPHICS_PASS_HEIGHT: usize = 1080;
/// Maximum number of simultaneous color targets.
pub const MAX_GRAPHICS_COLOR_TARGETS: usize = 4;
/// Maximum triangles in one pass.
pub const MAX_GRAPHICS_PASS_DRAWS: usize = 16;
/// Maximum constant buffers bound to each graphics stage.
pub const MAX_GRAPHICS_CONSTANT_BUFFERS: usize = 4;
/// Maximum bytes in one constant buffer.
pub const MAX_GRAPHICS_CONSTANT_BUFFER_BYTES: usize = 4096;

const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float;
const VERTEX_POSITION_SLOT: usize = 0;
const FIRST_VERTEX_CONSTANT_SLOT: usize = 1;
/// Bytes between consecutive draws in the position buffer: three float4
/// vertices.
const DRAW_POSITION_BYTES: usize = 3 * std::mem::size_of::<[f32; 4]>();

const DEPTH_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_depth(depth2d<float, access::read> depth [[texture(0)]],
                       device uint *output [[buffer(1)]],
                       constant uint2 &domain [[buffer(2)]],
                       uint index [[thread_position_in_grid]]) {
    uint width = depth.get_width();
    for (uint pixel = index; pixel < domain.x; pixel += domain.y) {
        output[pixel] = as_type<uint>(depth.read(uint2(pixel % width, pixel / width)));
    }
}
";

/// Renderable color format of one graphics-pass target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphicsColorFormat {
    /// Four normalized unsigned bytes per pixel, in red-green-blue-alpha order.
    Rgba8Unorm,
    /// Four binary16 channels per pixel. Readback returns the exact half bits.
    Rgba16Float,
}

impl GraphicsColorFormat {
    fn metal(self) -> MTLPixelFormat {
        match self {
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::Rgba16Float => MTLPixelFormat::RGBA16Float,
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8Unorm => 4,
            Self::Rgba16Float => 8,
        }
    }
}

/// One color target in a graphics pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphicsColorTarget {
    pub format: GraphicsColorFormat,
    /// Normalized floating-point clear color. Every channel must be finite.
    pub clear: [f32; 4],
}

/// One constant buffer binding. In the vertex stage, slots 1 through 4 are
/// available because slot 0 carries vertex positions. In the fragment stage,
/// slots 0 through 3 are available.
#[derive(Clone, Copy, Debug)]
pub struct ConstantBufferBinding<'a> {
    pub slot: usize,
    pub bytes: &'a [u8],
}

/// One triangle of a graphics pass. Positions are clip-space float4 values;
/// the viewport depth range is 0..1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphicsPassDraw {
    pub positions: [[f32; 4]; 3],
    pub depth: DepthState,
}

/// A bounded trusted-MSL render pass with simultaneous color targets,
/// optional depth and explicit constant-buffer bindings.
pub struct GraphicsPass<'a> {
    pub source: &'a str,
    /// Vertex then fragment entry names.
    pub entries: [&'a str; 2],
    pub width: usize,
    pub height: usize,
    /// One through four attachments. Their order is the Metal color attachment order.
    pub color_targets: &'a [GraphicsColorTarget],
    /// When present, a Depth32Float attachment cleared to this value and stored.
    pub clear_depth: Option<f32>,
    pub draws: &'a [GraphicsPassDraw],
    pub vertex_constants: &'a [ConstantBufferBinding<'a>],
    pub fragment_constants: &'a [ConstantBufferBinding<'a>],
}

/// Exact tightly packed color bytes for every target, plus stored depth.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphicsPassOutput {
    /// One tightly packed top-to-bottom image per color target. RGBA8 pixels
    /// occupy four bytes; RGBA16Float pixels occupy eight half-bit bytes.
    pub colors: Vec<Vec<u8>>,
    /// Stored depth in texel order when the pass had a depth attachment.
    pub depth: Option<Vec<f32>>,
}

impl NativeCompute {
    /// Execute one bounded graphics pass and return exact target bytes.
    ///
    /// The entries are trusted MSL. Vertex buffer slot 0 contains tightly
    /// packed float4 positions for all draws. Vertex constant buffers use
    /// slots 1 through 4 and fragment constant buffers slots 0 through 3.
    /// Every pass ends its render encoder before completion, which creates the
    /// ordering boundary relied on by the guest graphics service.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid dimensions, attachments, clear values,
    /// constant-buffer bindings, non-finite positions, invalid depth state,
    /// too many draws, or Metal compilation, setup or completion failure.
    pub fn render_graphics_pass(
        &self,
        pass: &GraphicsPass<'_>,
    ) -> Result<GraphicsPassOutput, MetalError> {
        validate_graphics_pass(pass)?;
        self.execute_graphics_pass(pass, None)
    }

    /// Draw a linked AIR program with the pass's position stream, stage
    /// constants and optional depth writes. The source identifies the exact
    /// reference program for comparisons; only the two binaries are loaded.
    pub fn render_air_graphics_pass(
        &self,
        pass: &GraphicsPass<'_>,
        program: &xenora_shader::air::graphics::Pipeline,
    ) -> Result<GraphicsPassOutput, MetalError> {
        validate_graphics_pass(pass)?;
        if pass.entries
            != [
                xenora_shader::VERTEX_ENTRY_POINT,
                xenora_shader::PIXEL_ENTRY_POINT,
            ]
            || pass.source != program.reference.msl.as_ref()
            || program.color_mask() != (1 << pass.color_targets.len()) - 1
            || (program.writes_depth() && pass.clear_depth.is_none())
            || program.streams().iter().any(|stream| {
                stream.slot != 0
                    || stream.stride != 16
                    || stream.step_rate != xenora_shader::InputRate::PerVertex
            })
        {
            return Err(MetalError::new(
                "graphics AIR pass",
                "incompatible stages, targets or position stream",
            ));
        }
        let (vs, ps) = program.stage_constants();
        for (required, bound) in [(vs, pass.vertex_constants), (ps, pass.fragment_constants)] {
            for buffer in required {
                if !bound.iter().any(|b| {
                    b.slot == usize::from(buffer.slot) && b.bytes.len() >= buffer.size as usize
                }) {
                    return Err(MetalError::new(
                        "graphics AIR pass",
                        format!("missing or short constant buffer {}", buffer.slot),
                    ));
                }
            }
        }
        self.probe_graphics_air()?;
        self.execute_graphics_pass(pass, Some(program))
    }

    fn execute_graphics_pass(
        &self,
        pass: &GraphicsPass<'_>,
        air: Option<&xenora_shader::air::graphics::Pipeline>,
    ) -> Result<GraphicsPassOutput, MetalError> {
        autoreleasepool(|_| {
            let (vertex, fragment) = if let Some(pair) = air {
                let [vs, ps] = pair.libraries();
                (
                    self.load_air_stage(vs, pass.entries[0])?,
                    self.load_air_stage(ps, pass.entries[1])?,
                )
            } else {
                let options = compile_options()?;
                let library = self.compile_library(pass.source, &options)?;
                (
                    find_function(&library, pass.entries[0])?,
                    find_function(&library, pass.entries[1])?,
                )
            };
            let pipeline = self.graphics_pipeline(pass, &vertex, &fragment)?;
            let color_textures = pass
                .color_targets
                .iter()
                .map(|target| {
                    self.graphics_target(
                        target.format.metal(),
                        pass.width,
                        pass.height,
                        MTLStorageMode::Shared,
                        MTLTextureUsage::RenderTarget,
                        // Color targets are read back with `getBytes`
                        // below: CPU readback, so refuse the GPU-optimized
                        // layout whose decompression it would pay for.
                        false,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let depth_texture = pass
                .clear_depth
                .map(|_| {
                    self.graphics_target(
                        DEPTH_FORMAT,
                        pass.width,
                        pass.height,
                        MTLStorageMode::Private,
                        MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
                        // Depth is read back by a GPU compute dispatch
                        // (`read_depth_exact`), never by the CPU directly,
                        // so it keeps the GPU-optimized layout allowed.
                        true,
                    )
                })
                .transpose()?;

            let pass_descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
            for (index, (target, texture)) in
                pass.color_targets.iter().zip(&color_textures).enumerate()
            {
                // SAFETY: The number of targets is bounded at four, which is
                // the number of attachment slots this pass uses.
                let attachment = unsafe {
                    pass_descriptor
                        .colorAttachments()
                        .objectAtIndexedSubscript(index)
                };
                attachment.setTexture(Some(texture));
                // Clear load retained: draws are individual triangles and
                // do not provably cover every texel; the clear color is
                // part of the pass contract. Store retained: every target
                // is read back with `getBytes` after completion.
                attachment.setLoadAction(MTLLoadAction::Clear);
                let [red, green, blue, alpha] = target.clear.map(f64::from);
                attachment.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
                attachment.setStoreAction(MTLStoreAction::Store);
            }
            if let (Some(clear), Some(texture)) = (pass.clear_depth, depth_texture.as_ref()) {
                let attachment = pass_descriptor.depthAttachment();
                attachment.setTexture(Some(texture));
                attachment.setLoadAction(MTLLoadAction::Clear);
                attachment.setClearDepth(f64::from(clear));
                // Store retained: `read_depth_exact` reads this texture
                // back with a compute dispatch after the pass, so its
                // contents are consumed outside the pass.
                attachment.setStoreAction(MTLStoreAction::Store);
            }

            let position_words: Vec<u32> = pass
                .draws
                .iter()
                .flat_map(|draw| draw.positions.as_flattened())
                .map(|value| value.to_bits())
                .collect();
            let positions = (!position_words.is_empty())
                .then(|| self.new_buffer(&position_words))
                .transpose()?;
            let vertex_constants = pass
                .vertex_constants
                .iter()
                .map(|binding| self.new_bytes_buffer(binding.bytes))
                .collect::<Result<Vec<_>, _>>()?;
            let fragment_constants = pass
                .fragment_constants
                .iter()
                .map(|binding| self.new_bytes_buffer(binding.bytes))
                .collect::<Result<Vec<_>, _>>()?;
            // One MTLDepthStencilState per distinct DepthState, not one per
            // draw: Apple documents depth-stencil states as persistent
            // objects to create once and reuse. `draw_depth_states` maps each
            // draw back to its shared state.
            let (draw_depth_states, distinct_depth_states) = depth_state_indices(pass.draws);
            let depth_states = if depth_texture.is_some() {
                distinct_depth_states
                    .iter()
                    .map(|state| self.graphics_depth_state(*state))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "graphics command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "graphics encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&pipeline);
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: pass.width as f64,
                height: pass.height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            // SAFETY: All buffers belong to this device and live until after
            // completion. Slots were checked for bounds and duplicates. The
            // trusted entries promise to read only the declared inputs and
            // write only declared color outputs.
            unsafe {
                for (binding, buffer) in pass.vertex_constants.iter().zip(&vertex_constants) {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, binding.slot);
                }
                for (binding, buffer) in pass.fragment_constants.iter().zip(&fragment_constants) {
                    encoder.setFragmentBuffer_offset_atIndex(Some(buffer), 0, binding.slot);
                }
                let mut bound_depth_state = None;
                // The position buffer is the same Metal object for every
                // draw; only its byte offset advances. Track the slot so a
                // full rebind happens once and later draws update the offset.
                let position_identity = positions
                    .as_deref()
                    .map_or(0, |buffer| std::ptr::from_ref(buffer).cast::<()>() as usize);
                let mut position_binding = SlotBinding::default();
                for index in 0..pass.draws.len() {
                    let state_index = draw_depth_states[index];
                    if let Some(depth_state) = depth_states.get(state_index) {
                        // Rebinding the state already in effect is a no-op
                        // for the encoder, so only set it when it changes.
                        if bound_depth_state != Some(state_index) {
                            encoder.setDepthStencilState(Some(depth_state));
                            bound_depth_state = Some(state_index);
                        }
                    }
                    let offset = index * DRAW_POSITION_BYTES;
                    match position_binding.next(position_identity, offset) {
                        BindAction::Bind => encoder.setVertexBuffer_offset_atIndex(
                            positions.as_deref(),
                            offset,
                            VERTEX_POSITION_SLOT,
                        ),
                        BindAction::UpdateOffset => {
                            encoder.setVertexBufferOffset_atIndex(offset, VERTEX_POSITION_SLOT);
                        }
                        BindAction::Skip => {}
                    }
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        3,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;

            let pixels = pass.width * pass.height;
            let colors = pass
                .color_targets
                .iter()
                .zip(&color_textures)
                .map(|(target, texture)| {
                    let bytes_per_pixel = target.format.bytes_per_pixel();
                    let mut output = vec![0; pixels * bytes_per_pixel];
                    // SAFETY: GPU writes have completed. The initialized output
                    // allocation fits the whole shared texture at this tight pitch.
                    unsafe {
                        texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                            NonNull::from(output.as_mut_slice()).cast(),
                            pass.width * bytes_per_pixel,
                            whole_region(pass.width, pass.height),
                            0,
                        );
                    }
                    output
                })
                .collect();
            let depth = depth_texture
                .map(|texture| self.read_depth_exact(&texture, pixels))
                .transpose()?;
            Ok(GraphicsPassOutput { colors, depth })
        })
    }

    /// Read every depth texel with a bounded grid-stride compute dispatch.
    /// Unlike the word-at-a-time compute fixture path, the output size is not
    /// limited to 4096 pixels, so Depth32Float readback scales to the pass's
    /// realistic 1920×1080 bound.
    fn read_depth_exact(
        &self,
        texture: &ProtocolObject<dyn MTLTexture>,
        pixels: usize,
    ) -> Result<Vec<f32>, MetalError> {
        autoreleasepool(|_| {
            let (pipeline, _, _) = self.prepare_compute_pipeline(DEPTH_READBACK, "read_depth")?;
            let byte_len = pixels
                .checked_mul(4)
                .ok_or_else(|| MetalError::new("depth readback", "output byte length overflow"))?;
            let output = self
                .device
                .newBufferWithLength_options(byte_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| {
                    MetalError::new("newBufferWithLength", "depth output allocation failed")
                })?;
            let threads = pixels.min(4096);
            let width = threads.min(64);
            Self::validate_dispatch_counts(checked_threadgroups(threads, width)?, 0, 0, 0)?;
            let domain_bytes = [pixels as u32, threads as u32]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect::<Vec<_>>();
            let domain_buffer = self.new_bytes_buffer(&domain_bytes)?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new(
                    "commandBuffer",
                    "depth readback command buffer creation failed",
                )
            })?;
            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new(
                    "computeCommandEncoder",
                    "depth readback encoder creation failed",
                )
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: The texture and buffers belong to this device and live
            // until completion. The kernel writes only pixel indices below
            // `domain.x`, whose output allocation is exactly pixels words.
            unsafe {
                encoder.setTexture_atIndex(Some(texture), 0);
                encoder.setBuffer_offset_atIndex(Some(&output), 0, 1);
                encoder.setBuffer_offset_atIndex(Some(&domain_buffer), 0, 2);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(super::size(threads), super::size(width));
            encoder.endEncoding();
            complete_command(&command)?;
            let mut words = vec![0_u32; pixels];
            // SAFETY: GPU writes are complete, the shared buffer has exactly
            // pixels words and the initialized destination has the same length.
            unsafe {
                copy_nonoverlapping(
                    output.contents().cast::<u32>().as_ptr(),
                    words.as_mut_ptr(),
                    pixels,
                );
            }
            Ok(words.into_iter().map(f32::from_bits).collect())
        })
    }

    fn graphics_pipeline(
        &self,
        pass: &GraphicsPass<'_>,
        vertex: &ProtocolObject<dyn objc2_metal::MTLFunction>,
        fragment: &ProtocolObject<dyn objc2_metal::MTLFunction>,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(vertex));
        descriptor.setFragmentFunction(Some(fragment));
        for (index, target) in pass.color_targets.iter().enumerate() {
            // SAFETY: target count is bounded at four; these slots are valid.
            unsafe {
                descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(index)
            }
            .setPixelFormat(target.format.metal());
        }
        descriptor.setDepthAttachmentPixelFormat(if pass.clear_depth.is_some() {
            DEPTH_FORMAT
        } else {
            MTLPixelFormat::Invalid
        });
        let mut reflection: Option<Retained<MTLAutoreleasedRenderPipelineReflection>> = None;
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_options_reflection_error(
                &descriptor,
                MTLPipelineOption::BindingInfo,
                Some(&mut reflection),
            )
            .map_err(|error| {
                MetalError::new(
                    "newRenderPipelineStateWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            })?;
        let reflection = reflection.ok_or_else(|| {
            MetalError::new(
                "newRenderPipelineStateWithDescriptor",
                "pipeline reflection was unavailable",
            )
        })?;
        validate_reflected_bindings(pass, &reflection)?;
        super::render::verify_render_validation(&pipeline)?;
        Ok(pipeline)
    }

    fn graphics_depth_state(
        &self,
        state: DepthState,
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, MetalError> {
        let descriptor = MTLDepthStencilDescriptor::new();
        descriptor.setDepthCompareFunction(state.compare.metal());
        descriptor.setDepthWriteEnabled(state.write);
        self.device
            .newDepthStencilStateWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newDepthStencilStateWithDescriptor",
                    "depth state creation failed",
                )
            })
    }

    fn graphics_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
        allow_gpu_optimized_contents: bool,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        // SAFETY: dimensions were checked against the bounded graphics-pass
        // contract and every format used here is renderable on Apple family 7.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            )
        };
        descriptor.setStorageMode(storage);
        descriptor.setUsage(usage);
        descriptor.setAllowGPUOptimizedContents(allow_gpu_optimized_contents);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "graphics target allocation failed",
                )
            })
    }

    fn new_bytes_buffer(
        &self,
        bytes: &[u8],
    ) -> Result<Retained<ProtocolObject<dyn objc2_metal::MTLBuffer>>, MetalError> {
        // SAFETY: Metal copies exactly bytes.len() initialized bytes before returning.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                NonNull::from(bytes).cast::<c_void>(),
                bytes.len(),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| MetalError::new("newBufferWithBytes", "constant buffer allocation failed"))
    }
}

fn validate_reflected_bindings(
    pass: &GraphicsPass<'_>,
    reflection: &MTLAutoreleasedRenderPipelineReflection,
) -> Result<(), MetalError> {
    validate_stage_bindings(&reflection.vertexBindings(), pass.vertex_constants, true)?;
    validate_stage_bindings(
        &reflection.fragmentBindings(),
        pass.fragment_constants,
        false,
    )
}

fn validate_stage_bindings(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    constants: &[ConstantBufferBinding<'_>],
    vertex: bool,
) -> Result<(), MetalError> {
    let stage = if vertex { "vertex" } else { "fragment" };
    for index in 0..bindings.count() {
        let binding = bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        if binding.r#type() != MTLBindingType::Buffer {
            return Err(MetalError::new(
                "validate pipeline reflection",
                format!("{stage} binding {} is not a buffer", binding.index()),
            ));
        }
        let slot = binding.index();
        if vertex && slot == VERTEX_POSITION_SLOT {
            continue;
        }
        if !constants.iter().any(|constant| constant.slot == slot) {
            return Err(MetalError::new(
                "validate pipeline reflection",
                format!("{stage} constant buffer slot {slot} is used but unbound"),
            ));
        }
    }
    Ok(())
}

fn validate_graphics_pass(pass: &GraphicsPass<'_>) -> Result<(), MetalError> {
    validate_source(pass.source, &pass.entries)?;
    if pass.width == 0
        || pass.width > MAX_GRAPHICS_PASS_WIDTH
        || pass.height == 0
        || pass.height > MAX_GRAPHICS_PASS_HEIGHT
    {
        return Err(MetalError::new(
            "graphics pass bounds",
            format!(
                "expected dimensions within 1..={MAX_GRAPHICS_PASS_WIDTH} by 1..={MAX_GRAPHICS_PASS_HEIGHT}"
            ),
        ));
    }
    if !(1..=MAX_GRAPHICS_COLOR_TARGETS).contains(&pass.color_targets.len()) {
        return Err(MetalError::new(
            "graphics pass bounds",
            format!("expected 1..={MAX_GRAPHICS_COLOR_TARGETS} color targets"),
        ));
    }
    if pass
        .color_targets
        .iter()
        .flat_map(|target| target.clear)
        .any(|value| !(0.0..=1.0).contains(&value))
    {
        return Err(MetalError::new(
            "graphics pass clear",
            "expected clear color channels in 0..=1",
        ));
    }
    if pass.draws.len() > MAX_GRAPHICS_PASS_DRAWS {
        return Err(MetalError::new(
            "graphics pass bounds",
            format!("expected at most {MAX_GRAPHICS_PASS_DRAWS} draws"),
        ));
    }
    if pass
        .draws
        .iter()
        .flat_map(|draw| draw.positions.as_flattened())
        .any(|value| !value.is_finite())
    {
        return Err(MetalError::new(
            "graphics pass input",
            "expected finite vertex positions",
        ));
    }
    match pass.clear_depth {
        Some(clear) if !clear.is_finite() || !(0.0..=1.0).contains(&clear) => {
            return Err(MetalError::new(
                "graphics pass clear depth",
                "expected a finite value in 0..=1",
            ));
        }
        None if pass
            .draws
            .iter()
            .any(|draw| draw.depth != DepthState::DISABLED) =>
        {
            return Err(MetalError::new(
                "graphics pass depth",
                "depth state requires a depth attachment",
            ));
        }
        _ => {}
    }
    validate_constants(
        pass.vertex_constants,
        FIRST_VERTEX_CONSTANT_SLOT,
        "vertex constant buffer",
    )?;
    validate_constants(pass.fragment_constants, 0, "fragment constant buffer")
}

fn validate_constants(
    bindings: &[ConstantBufferBinding<'_>],
    first_slot: usize,
    operation: &'static str,
) -> Result<(), MetalError> {
    if bindings.len() > MAX_GRAPHICS_CONSTANT_BUFFERS {
        return Err(MetalError::new(
            operation,
            format!("expected at most {MAX_GRAPHICS_CONSTANT_BUFFERS} buffers"),
        ));
    }
    let mut slots = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let valid_slot =
            (first_slot..first_slot + MAX_GRAPHICS_CONSTANT_BUFFERS).contains(&binding.slot);
        if !valid_slot
            || binding.bytes.is_empty()
            || binding.bytes.len() > MAX_GRAPHICS_CONSTANT_BUFFER_BYTES
        {
            return Err(MetalError::new(
                operation,
                format!(
                    "expected a unique slot and 1..={MAX_GRAPHICS_CONSTANT_BUFFER_BYTES} bytes"
                ),
            ));
        }
        if slots.contains(&binding.slot) {
            return Err(MetalError::new(operation, "duplicate constant buffer slot"));
        }
        slots.push(binding.slot);
    }
    Ok(())
}

fn whole_region(width: usize, height: usize) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    }
}

/// Maps each draw to one of the pass's distinct depth states, which are
/// returned in first-use order. Identical [`DepthState`] values share an
/// index, so a pass creates and binds one `MTLDepthStencilState` for them
/// instead of one per draw.
fn depth_state_indices(draws: &[GraphicsPassDraw]) -> (Vec<usize>, Vec<DepthState>) {
    let mut states: Vec<DepthState> = Vec::new();
    let mut indices = Vec::with_capacity(draws.len());
    for draw in draws {
        let index = match states.iter().position(|state| *state == draw.depth) {
            Some(index) => index,
            None => {
                states.push(draw.depth);
                states.len() - 1
            }
        };
        indices.push(index);
    }
    (indices, states)
}

/// The encoder call needed to make one binding slot current.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BindAction {
    /// The slot is empty or holds a different resource: bind fully.
    Bind,
    /// The same resource is bound at another offset: update the offset only.
    UpdateOffset,
    /// The same resource is bound at the same offset: nothing to do.
    Skip,
}

/// Last resource identity and byte offset bound to one encoder slot.
///
/// Resource identity is an opaque address; two equal identities must name
/// the same Metal object. Equal identities and offsets mean the encoder
/// already holds exactly the requested state, so the call can be skipped.
#[derive(Clone, Copy, Debug, Default)]
struct SlotBinding {
    last: Option<(usize, usize)>,
}

impl SlotBinding {
    /// Classifies the next binding and records it. A [`BindAction::Skip`]
    /// leaves the recorded binding unchanged because it is already current.
    fn next(&mut self, resource: usize, offset: usize) -> BindAction {
        let action = match self.last {
            Some((bound, bound_offset)) if bound == resource => {
                if bound_offset == offset {
                    BindAction::Skip
                } else {
                    BindAction::UpdateOffset
                }
            }
            _ => BindAction::Bind,
        };
        if action != BindAction::Skip {
            self.last = Some((resource, offset));
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DepthCompare;

    fn draw(depth: DepthState) -> GraphicsPassDraw {
        GraphicsPassDraw {
            positions: [[0.0; 4]; 3],
            depth,
        }
    }

    #[test]
    fn repeated_depth_states_share_one_native_state() {
        let less = DepthState {
            compare: DepthCompare::Less,
            write: true,
        };
        let draws = [
            draw(less),
            draw(less),
            draw(DepthState::DISABLED),
            draw(less),
            draw(DepthState::DISABLED),
        ];
        let (indices, states) = depth_state_indices(&draws);
        assert_eq!(indices, [0, 0, 1, 0, 1]);
        assert_eq!(states, [less, DepthState::DISABLED]);
        assert_eq!(states.len(), 2, "five draws share two distinct states");
    }

    #[test]
    fn repeated_identical_bindings_collapse_to_one_set() {
        let mut slot = SlotBinding::default();
        let actions: Vec<_> = (0..4).map(|_| slot.next(7, 0)).collect();
        assert_eq!(
            actions,
            [
                BindAction::Bind,
                BindAction::Skip,
                BindAction::Skip,
                BindAction::Skip
            ]
        );
        assert_eq!(
            actions
                .iter()
                .filter(|action| **action != BindAction::Skip)
                .count(),
            1,
            "four identical sets issue one encoder call"
        );
    }

    #[test]
    fn advancing_offset_updates_without_rebinding() {
        let mut slot = SlotBinding::default();
        let actions: Vec<_> = (0..4).map(|index| slot.next(7, index * 48)).collect();
        assert_eq!(
            actions,
            [
                BindAction::Bind,
                BindAction::UpdateOffset,
                BindAction::UpdateOffset,
                BindAction::UpdateOffset
            ]
        );
        assert_eq!(
            actions
                .iter()
                .filter(|action| **action == BindAction::Bind)
                .count(),
            1,
            "four draws need one full buffer bind"
        );
        assert!(
            !actions.contains(&BindAction::Skip),
            "a changed offset is never skipped"
        );
    }

    #[test]
    fn changed_resource_binds_every_time() {
        let mut slot = SlotBinding::default();
        let actions: Vec<_> = [7, 8, 7, 9]
            .into_iter()
            .map(|resource| slot.next(resource, 0))
            .collect();
        assert_eq!(actions, [BindAction::Bind; 4]);
    }
}
