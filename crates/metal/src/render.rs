// SPDX-License-Identifier: GPL-3.0-or-later

use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLAllocation, MTLAutoreleasedRenderPipelineReflection, MTLBinding, MTLBindingType,
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLClearColor, MTLColorWriteMask,
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCompareFunction,
    MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLFunction, MTLIndexType,
    MTLLoadAction, MTLOrigin, MTLPipelineOption, MTLPixelFormat, MTLPrimitiveType, MTLRegion,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResidencySet, MTLResidencySetDescriptor, MTLSamplerState,
    MTLShaderValidation, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};

use xenora_texture::{Bc1Subresource, Bc1Upload};

use super::{
    ComputeInput, MetalError, NativeCompute, check_command_status, compile_options,
    complete_command, find_function, validate_source,
};

const MAX_PIXELS: usize = 4096;
/// Largest triangle-list vertex count a single geometry draw may submit.
const MAX_GEOMETRY_VERTICES: u32 = 65_535;
/// Largest Metal buffer index a geometry draw may bind.
const MAX_GEOMETRY_SLOT: u8 = 30;
const PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::RGBA8Unorm;

/// One vertex or constant buffer bound by its Metal buffer index.
///
/// The caller names the bytes for each slot explicitly. The renderer does not
/// interpret the bytes; the translated shader's declared ABI does.
#[derive(Clone, Copy, Debug)]
pub struct MetalBufferStream<'a> {
    pub slot: u8,
    pub bytes: &'a [u8],
}

// PHOENIX_V37_4_NATIVE_BINDINGS
/// Explicit shader-stage resource namespace. Texture and sampler slots are
/// separate, and the same slot number can legally be used in both stages.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MetalResourceStage {
    Vertex,
    Fragment,
}

#[derive(Clone, Copy)]
pub struct MetalTextureBinding<'a> {
    pub stage: MetalResourceStage,
    pub slot: u8,
    pub texture: &'a crate::texture_pipeline::MetalRgba8Texture,
}
#[derive(Clone, Copy)]
pub struct MetalSamplerBinding<'a> {
    pub stage: MetalResourceStage,
    pub slot: u8,
    pub sampler: &'a crate::sampler::MetalSampler,
}

fn phoenix_v374_slots<I>(actual: I, expected: &[u8], label: &str) -> Result<(), MetalError>
where
    I: IntoIterator<Item = u8>,
{
    let mut actual: Vec<u8> = actual.into_iter().collect();
    actual.sort_unstable();
    if actual.iter().any(|&s| s > 31)
        || actual.windows(2).any(|p| p[0] == p[1])
        || actual != expected
    {
        return Err(MetalError::new(
            "multi-resource binding",
            format!("{label}: supplied {actual:?}, reflected {expected:?}"),
        ));
    }
    Ok(())
}

struct GeometryStreams<'a> {
    vertex: &'a [MetalBufferStream<'a>],
    constants: &'a [MetalBufferStream<'a>],
    vertex_count: u32,
}

/// Owns one draw's wrap residency set until the enclosing scope ends —
/// always after that draw's command buffer has completed (the render
/// path waits via `complete_command` before returning) — then ends the
/// set's residency claim. Drop is the keep-until-done release point:
/// residency is relinquished only off completed work, on every exit
/// path including early returns, so it can never fault in-flight GPU
/// work. `endResidency` on a set whose command never committed is
/// likewise inert.
struct WrapResidencyGuard(Option<Retained<ProtocolObject<dyn MTLResidencySet>>>);

impl Drop for WrapResidencyGuard {
    fn drop(&mut self) {
        if let Some(set) = &self.0 {
            set.endResidency();
        }
    }
}

include!("render_parts/fence.rs");

impl NativeCompute {
    /// Create a shared event on this context's Metal device.
    pub fn new_render_fence(&self, initial_value: u64) -> Result<MetalRenderFence, MetalError> {
        if initial_value == u64::MAX {
            return Err(MetalError::new("render fence", "reserved initial value"));
        }
        autoreleasepool(|_| {
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "render fence unavailable"))?;
            let wait_queue = self.device.newCommandQueue().ok_or_else(|| {
                MetalError::new("newCommandQueue", "render fence wait queue unavailable")
            })?;
            event.setSignaledValue(initial_value);
            Ok(MetalRenderFence {
                event,
                signal_queue: self.queue.clone(),
                wait_queue,
                state: Mutex::new(RenderFenceState {
                    pending_signal: None,
                    enqueued_value: initial_value,
                    failed: false,
                }),
            })
        })
    }

    /// Draw one triangle with trusted MSL into a cleared RGBA8Unorm target.
    ///
    /// The entries are ordered vertex, then fragment. Vertex slot zero holds
    /// three clip-space float4 positions. Vertex slot one holds three float4
    /// RGBA colors. The stages must restrict accesses to these inputs and
    /// the single color output. Use only trusted MSL in a process with a wall
    /// deadline. The returned bytes are tightly packed in top-to-bottom rows.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite inputs, invalid source or extent, or
    /// Metal compilation, setup or completion failure.
    pub fn render_rgba8(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
    ) -> Result<Vec<u8>, MetalError> {
        self.render_rgba8_sampled(
            source,
            entries,
            vertices,
            colors,
            [width, height],
            clear,
            None,
        )
    }

    /// Draw one offscreen triangle and return readback and GPU command time in seconds.
    /// Timing is absent if Metal supplies no usable command timestamps.
    pub fn render_rgba8_profiled(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
    ) -> Result<(Vec<u8>, Option<f64>), MetalError> {
        self.render_rgba8_internal(
            source, entries, vertices, colors, extent, clear, None, None, 1, None,
        )
        .map(|(mut pixels, gpu_time)| (pixels.remove(0), gpu_time))
    }

    /// Draw one triangle with trusted MSL and optional bound sampled texture into a cleared RGBA8Unorm target.
    ///
    /// When `sampled` is provided, the texture is bound to fragment texture slot 0 and
    /// the sampler to fragment sampler slot 0. A standalone (non-heap) sampled
    /// texture is paired with this draw's render targets in a small per-draw
    /// wrap residency set (see `render_wrap_residency_set`), attached to the
    /// draw's command buffer and released after completion; under `High`
    /// device-memory pressure the wrap set is skipped and Metal makes the
    /// resources resident on demand, exactly as without it.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite inputs, invalid source or extent, or
    /// Metal compilation, setup or completion failure.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        self.render_rgba8_internal(
            source,
            entries,
            vertices,
            colors,
            [width, height],
            clear,
            sampled.map(|(texture, sampler)| (texture.raw(), sampler)),
            None,
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Draw using a live placement texture without a staging copy. The owning
    /// heap's residency set is attached to this draw before encoding begins.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled_heap(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        texture: &crate::HeapTexture,
        sampler: &crate::MetalSampler,
    ) -> Result<Vec<u8>, MetalError> {
        let binding = texture.sample_on(self.device())?;
        if !std::ptr::eq(Retained::as_ptr(&sampler.raw().device()), self.device()) {
            return Err(MetalError::new(
                "device mismatch",
                "sampler belongs to a different Metal device",
            ));
        }
        self.render_rgba8_internal(
            source,
            entries,
            vertices,
            colors,
            extent,
            clear,
            Some((binding.texture, sampler)),
            Some(&binding.residency),
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// As [`Self::render_rgba8_sampled`], with level 0 of a BC1 upload bound
    /// natively as a `BC1_RGBA` texture to fragment texture slot 0 and the
    /// sampler to fragment sampler slot 0.
    ///
    /// # Errors
    ///
    /// As [`Self::render_rgba8_sampled`], and for an invalid BC1 level.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_sampled_bc1(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        texture: &Bc1Upload<'_>,
        sampler: &crate::sampler::MetalSampler,
    ) -> Result<Vec<u8>, MetalError> {
        let level = texture
            .subresource(0, 0)
            .map_err(|error| MetalError::new("texture subresource", format!("{error:?}")))?;
        self.validate_bc_sampled_extent(level.width, level.height, "BC1")?;
        let bc1 = self.new_bc1_texture(&level)?;
        self.render_rgba8_internal(
            source,
            entries,
            vertices,
            colors,
            extent,
            clear,
            Some((&bc1, sampler)),
            None,
            1,
            None,
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Draw one triangle into one through four contiguous RGBA8 color
    /// attachments and return each tightly packed readback in attachment order.
    /// The shader and vertex-input contract is the same as
    /// [`Self::render_rgba8`]; only the number of enabled color targets differs.
    ///
    /// # Errors
    ///
    /// As [`Self::render_rgba8`], plus an error when `target_count` is outside
    /// the bounded 1..=4 range.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rgba8_mrt(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        extent: [usize; 2],
        clear: [u8; 4],
        target_count: usize,
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        self.render_rgba8_internal(
            source,
            entries,
            vertices,
            colors,
            extent,
            clear,
            None,
            None,
            target_count,
            None,
        )
        .map(|(pixels, _)| pixels)
    }

    /// Draw a triangle list with the caller's explicit buffer bindings into a
    /// cleared RGBA8Unorm target.
    ///
    /// Vertex buffers are bound at their named vertex buffer indices and
    /// constant buffers at their named indices in both the vertex and fragment
    /// stages. Every bound stream must be a non-empty multiple of four bytes,
    /// every slot must be unique across both sets and at most 30, and the
    /// vertex count must be a nonzero multiple of three. The shader's used
    /// bindings are checked against these slots before encoding, so a shader
    /// that reads an unbound buffer is rejected instead of being given
    /// undefined data.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid binding, count or extent, or for Metal
    /// compilation, setup or completion failure.
    #[allow(clippy::too_many_arguments)]
    pub fn render_geometry_rgba8(
        &self,
        source: &str,
        entries: [&str; 2],
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        vertex_count: u32,
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        validate_geometry_streams(vertex_buffers, constant_buffers)?;
        if vertex_count == 0 || vertex_count > MAX_GEOMETRY_VERTICES || vertex_count % 3 != 0 {
            return Err(MetalError::new(
                "geometry draw",
                "expected a nonzero triangle-list vertex count",
            ));
        }
        let streams = GeometryStreams {
            vertex: vertex_buffers,
            constants: constant_buffers,
            vertex_count,
        };
        self.render_rgba8_internal(
            source,
            entries,
            &[[0.0; 4]; 3],
            &[[0.0; 4]; 3],
            [width, height],
            clear,
            sampled.map(|(texture, sampler)| (texture.raw(), sampler)),
            None,
            1,
            Some(&streams),
        )
        .map(|(mut pixels, _)| pixels.remove(0))
    }

    /// Upload one caller buffer as a shared Metal buffer of whole words.
    fn new_stream_buffer(
        &self,
        bytes: &[u8],
    ) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>, MetalError> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
            return Err(MetalError::new(
                "stream buffer",
                "empty or unaligned stream",
            ));
        }
        // SAFETY: Metal copies the entire initialized slice synchronously.
        // Native ARM64 and the guest both use little-endian stream bytes.
        unsafe {
            self.device.newBufferWithBytes_length_options(
                NonNull::from(bytes).cast(),
                bytes.len(),
                objc2_metal::MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| MetalError::new("newBufferWithBytes", "stream allocation failed"))
    }

    /// Second, small residency set pairing one standalone sampled texture
    /// with this draw's render targets (`1 + targets.len()` allocations,
    /// at most five here), for draws whose sampled texture is not already
    /// heap-resident through a caller-supplied set.
    ///
    /// Advisory only: every failure path returns `None` and the draw
    /// proceeds exactly as before (Metal makes non-heap resources
    /// resident on demand). Creation is pressure-gated rather than at
    /// any price: under `High` [`crate::device_memory::ResidencyPressure`]
    /// no new set is created/committed for the draw. When a set is
    /// built it is committed and residency requested before any command
    /// buffer attaches it, and the caller holds it in a
    /// [`WrapResidencyGuard`] until after the draw's command completes
    /// (keep-until-done) — the claim ends only off completed work,
    /// never against an in-flight command.
    fn render_wrap_residency_set(
        &self,
        sampled_texture: &ProtocolObject<dyn MTLTexture>,
        targets: &[Retained<ProtocolObject<dyn MTLTexture>>],
    ) -> Option<Retained<ProtocolObject<dyn MTLResidencySet>>> {
        if self.allocated_reading().pressure(0) == crate::device_memory::ResidencyPressure::High {
            return None;
        }
        let device = self.device();
        if !device.respondsToSelector(sel!(newResidencySetWithDescriptor:error:)) {
            return None;
        }
        autoreleasepool(|_| {
            let descriptor = MTLResidencySetDescriptor::new();
            descriptor.setLabel(Some(&NSString::from_str("xenora.render.wrap.residency")));
            // SAFETY: capacity 1 + targets.len() (bounded by the caller's
            // 1..=4 target count) exactly pre-sizes the set's arrays.
            unsafe {
                descriptor.setInitialCapacity(1 + targets.len());
            }
            let set = device
                .newResidencySetWithDescriptor_error(&descriptor)
                .ok()?;
            // `MTLTexture` conforms to `MTLAllocation` through
            // `MTLResource`; all allocations outlive the set (the sampled
            // texture is caller-retained, targets are retained by this
            // call until after completion and readback).
            let sampled_alloc: &ProtocolObject<dyn MTLAllocation> =
                ProtocolObject::from_ref(sampled_texture);
            set.addAllocation(sampled_alloc);
            for target in targets {
                let target_alloc: &ProtocolObject<dyn MTLAllocation> =
                    ProtocolObject::from_ref(&**target);
                set.addAllocation(target_alloc);
            }
            set.commit();
            set.requestResidency();
            Some(set)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rgba8_internal(
        &self,
        source: &str,
        entries: [&str; 2],
        vertices: &[[f32; 4]; 3],
        colors: &[[f32; 4]; 3],
        [width, height]: [usize; 2],
        clear: [u8; 4],
        sampled: Option<(
            &ProtocolObject<dyn MTLTexture>,
            &crate::sampler::MetalSampler,
        )>,
        residency: Option<&ProtocolObject<dyn MTLResidencySet>>,
        target_count: usize,
        geometry: Option<&GeometryStreams<'_>>,
    ) -> Result<(Vec<Vec<u8>>, Option<f64>), MetalError> {
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        if !(1..=4).contains(&target_count) {
            return Err(MetalError::new(
                "render bounds",
                "expected 1..=4 contiguous color targets",
            ));
        }
        validate_source(source, &entries)?;
        if geometry.is_none()
            && vertices
                .iter()
                .chain(colors)
                .flatten()
                .any(|value| !value.is_finite())
        {
            return Err(MetalError::new(
                "render input",
                "expected finite vertex data",
            ));
        }

        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self.compile_library(source, &options)?;
            let vertex = find_function(&library, entries[0])?;
            let fragment = find_function(&library, entries[1])?;
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&vertex));
            descriptor.setFragmentFunction(Some(&fragment));
            for index in 0..target_count {
                // SAFETY: target_count is bounded at four contiguous slots.
                unsafe {
                    descriptor
                        .colorAttachments()
                        .objectAtIndexedSubscript(index)
                }
                .setPixelFormat(PIXEL_FORMAT);
            }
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
            match geometry {
                Some(streams) => validate_geometry_render_bindings(
                    &reflection,
                    streams.vertex,
                    streams.constants,
                    sampled.is_some(),
                )?,
                None => validate_sampled_render_bindings(&reflection, sampled.is_some())?,
            }
            verify_render_validation(&pipeline)?;

            // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and
            // RGBA8Unorm is a renderable format on the selected Apple family.
            let texture_descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    PIXEL_FORMAT,
                    width,
                    height,
                    false,
                )
            };
            texture_descriptor.setStorageMode(MTLStorageMode::Shared);
            texture_descriptor.setUsage(MTLTextureUsage::RenderTarget);
            // These targets are read back with `getBytes` below (CPU
            // readback), so refuse the GPU-optimized layout: implicit
            // optimization would only make that readback pay decompression.
            texture_descriptor.setAllowGPUOptimizedContents(false);
            let textures = (0..target_count)
                .map(|_| {
                    self.device
                        .newTextureWithDescriptor(&texture_descriptor)
                        .ok_or_else(|| {
                            MetalError::new(
                                "newTextureWithDescriptor",
                                "render target allocation failed",
                            )
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let [red, green, blue, alpha] = clear.map(|value| f64::from(value) / 255.0);
            for (index, texture) in textures.iter().enumerate() {
                // SAFETY: target_count is bounded at four contiguous slots.
                let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(index) };
                attachment.setTexture(Some(texture));
                // Clear (not DontCare) load: a single triangle does not
                // provably cover every texel, and the clear color is part
                // of this API's contract. Store (not DontCare): every
                // target is read back with `getBytes` after completion.
                attachment.setLoadAction(MTLLoadAction::Clear);
                attachment.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
                attachment.setStoreAction(MTLStoreAction::Store);
            }

            let mut fixed_buffers = None;
            if geometry.is_none() {
                let positions = self.new_buffer(
                    vertices
                        .map(|vertex| vertex.map(f32::to_bits))
                        .as_flattened(),
                )?;
                let colors =
                    self.new_buffer(colors.map(|color| color.map(f32::to_bits)).as_flattened())?;
                fixed_buffers = Some((positions, colors));
            }
            let mut geometry_vertex = Vec::new();
            let mut geometry_constants = Vec::new();
            if let Some(streams) = geometry {
                for stream in streams.vertex {
                    geometry_vertex.push((stream.slot, self.new_stream_buffer(stream.bytes)?));
                }
                for stream in streams.constants {
                    geometry_constants.push((stream.slot, self.new_stream_buffer(stream.bytes)?));
                }
            }
            // Per-draw wrap set for a standalone sampled texture (heap
            // draws carry their heap set through `residency` instead).
            // Built before the command buffer exists so it is committed
            // and requested ahead of attachment; the guard holds it past
            // completion below (keep-until-done) on every exit path.
            let wrap_residency = WrapResidencyGuard(if residency.is_none() {
                sampled.and_then(|(texture, _)| self.render_wrap_residency_set(texture, &textures))
            } else {
                None
            });
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            if let Some(set) = residency {
                if !command.respondsToSelector(sel!(useResidencySet:)) {
                    return Err(MetalError::new(
                        MetalError::RESIDENCY_UNAVAILABLE,
                        "MTLCommandBuffer lacks useResidencySet:",
                    ));
                }
                command.useResidencySet(set);
            }
            // The wrap set is advisory: attach it when the command buffer
            // supports it, never fail the draw over it.
            if let Some(set) = &wrap_residency.0 {
                if command.respondsToSelector(sel!(useResidencySet:)) {
                    command.useResidencySet(set);
                }
            }
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&pipeline);
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            // SAFETY: Every buffer is allocated by this device, and the caller
            // validated that each bound stream is a non-empty multiple of four
            // bytes. A fixed draw always supplies three float4 records, and a
            // geometry draw binds only the slots the caller named.
            unsafe {
                if let Some((positions, colors)) = &fixed_buffers {
                    encoder.setVertexBuffer_offset_atIndex(Some(positions), 0, 0);
                    encoder.setVertexBuffer_offset_atIndex(Some(colors), 0, 1);
                }
                for (slot, buffer) in &geometry_vertex {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                }
                for (slot, buffer) in &geometry_constants {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                    encoder.setFragmentBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                }
                if let Some((tex, samp)) = sampled {
                    encoder.setFragmentTexture_atIndex(Some(tex), 0);
                    encoder.setFragmentSamplerState_atIndex(Some(samp.raw()), 0);
                }
                let vertex_count = geometry.map(|streams| streams.vertex_count).unwrap_or(3);
                encoder.drawPrimitives_vertexStart_vertexCount(
                    MTLPrimitiveType::Triangle,
                    0,
                    usize::try_from(vertex_count).unwrap_or(3),
                );
            }
            encoder.endEncoding();
            complete_command(&command)?;

            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            let mut output = Vec::with_capacity(target_count);
            for texture in &textures {
                let mut target = vec![0; pixels * 4];
                // SAFETY: GPU writes have completed, and the initialized output
                // allocation fits the entire shared texture with tightly packed rows.
                unsafe {
                    texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                        NonNull::from(target.as_mut_slice()).cast(),
                        width * 4,
                        region,
                        0,
                    );
                }
                output.push(target);
            }
            let gpu_start = command.GPUStartTime();
            let gpu_seconds = command.GPUEndTime() - gpu_start;
            let gpu_time = (gpu_start > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0)
                .then_some(gpu_seconds);
            Ok((output, gpu_time))
        })
    }
}

include!("render_parts/validations.rs");

include!("render_parts/depth.rs");

include!("render_parts/indexed.rs");

fn whole(width: usize, height: usize) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    }
}

include!("render_parts/blend.rs");

include!("render_parts/prepared_types.rs");

include!("render_parts/prepared_prepare.rs");
include!("render_parts/retained_queue.rs");
include!("render_parts/prepared_wrappers.rs");
include!("render_parts/prepared_impl.rs");

/// One draw in a prepared native attachment pass. The pipeline's color and
/// depth formats must match the pass; buffer bindings are checked against
/// Metal reflection. This is a bounded host API, not a console DSV contract.
pub struct PhoenixV366DepthDraw<'a> {
    pub pipeline: &'a PreparedRenderPipeline,
    pub vertex_buffers: &'a [MetalBufferStream<'a>],
    pub constants: &'a [MetalBufferStream<'a>],
    pub vertex_count: u32,
    pub depth: DepthState,
}

impl NativeCompute {
    /// Execute explicit color clear in its actual native pixel format.
    pub fn phoenix_v366_clear_color(
        &self,
        format: PreparedRenderTargetFormat,
        [w, h]: [usize; 2],
        rgba: [f32; 4],
    ) -> Result<Vec<u8>, MetalError> {
        if w == 0 || h == 0 || w > 4096 || h > 4096 || rgba.iter().any(|x| !x.is_finite()) {
            return Err(MetalError::new("V36.6 clear", "invalid extent or color"));
        }
        autoreleasepool(|_| {
            let texture = self.new_target(
                format.metal(),
                w,
                h,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&texture));
            // Clear+Store retained: the clear *is* this operation, and the
            // result is read back with `getBytes` below.
            color.setLoadAction(MTLLoadAction::Clear);
            color.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = rgba.map(f64::from);
            color.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.6 clear", "command buffer"))?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("V36.6 clear", "encoder"))?;
            encoder.endEncoding();
            complete_command(&command)?;
            let bpp = format.phoenix_v366_bpp();
            let mut output = vec![0; w * h * bpp];
            // SAFETY: shared texture, GPU completion observed, exact allocation.
            unsafe {
                texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    w * bpp,
                    whole(w, h),
                    0,
                );
            }
            Ok(output)
        })
    }

    /// Native single-sample depth pass. Color is returned in its true storage
    /// representation; D32 depth is read back through the existing compute
    /// path. D32S8 uses an actual combined attachment, with stencil testing
    /// disabled, and returns color only. No depth state is inferred from MSL.
    pub fn phoenix_v366_depth_pass(
        &self,
        extent: [usize; 2],
        format: PreparedRenderTargetFormat,
        depth_format: PreparedDepthFormat,
        clear_color: [f32; 4],
        clear_depth: f32,
        draws: &[PhoenixV366DepthDraw<'_>],
    ) -> Result<(Vec<u8>, Option<Vec<f32>>), MetalError> {
        let [w, h] = extent;
        let pixels = w
            .checked_mul(h)
            .filter(|n| *n > 0 && *n <= MAX_PIXELS)
            .ok_or_else(|| MetalError::new("V36.6 depth pass", "invalid extent"))?;
        if !matches!(
            depth_format,
            PreparedDepthFormat::Depth32Float | PreparedDepthFormat::Depth32FloatStencil8
        ) || !clear_depth.is_finite()
            || !(0.0..=1.0).contains(&clear_depth)
            || clear_color.iter().any(|x| !x.is_finite())
            || draws.is_empty()
            || draws.len() > 16
        {
            return Err(MetalError::new(
                "V36.6 depth pass",
                "invalid attachment or draw count",
            ));
        }
        for d in draws {
            let p = d.pipeline;
            validate_geometry_streams(d.vertex_buffers, d.constants)?;
            if p.color_formats.as_slice() != [format]
                || p.depth_format != depth_format
                || p.sample_count != 1
                || d.vertex_count == 0
                || d.vertex_count > MAX_GEOMETRY_VERTICES
                || !d.vertex_count.is_multiple_of(3)
                || !p.fragment_texture_slots.is_empty()
                || !p.fragment_sampler_slots.is_empty()
                || p.vertex_buffer_slots.iter().any(|slot| {
                    !d.vertex_buffers
                        .iter()
                        .chain(d.constants.iter())
                        .any(|s| s.slot == *slot)
                })
                || p.fragment_buffer_slots
                    .iter()
                    .any(|slot| !d.constants.iter().any(|s| s.slot == *slot))
            {
                return Err(MetalError::new(
                    "V36.6 depth pass",
                    "pipeline attachment or reflected binding mismatch",
                ));
            }
        }
        autoreleasepool(|_| {
            let color = self.new_target(
                format.metal(),
                w,
                h,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            // Depth32Float depth is read back below by a compute dispatch,
            // so it needs ShaderRead usage, a Store and Private backing.
            // Depth32FloatStencil8 depth/stencil is never read back (this
            // API returns `None` for it) and the texture is local to this
            // call, so it lives only inside this pass: memoryless tile memory
            // with no backing allocation, paired with the DontCare store
            // below (memoryless attachments cannot be loaded or stored).
            let depth_read_back = depth_format == PreparedDepthFormat::Depth32Float;
            let depth_usage = if depth_read_back {
                MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead
            } else {
                MTLTextureUsage::RenderTarget
            };
            let depth_storage = if depth_read_back {
                MTLStorageMode::Private
            } else {
                MTLStorageMode::Memoryless
            };
            let depth = self.new_target(depth_format.metal(), w, h, depth_storage, depth_usage)?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&color));
            // Clear+Store retained: color is read back with `getBytes` below.
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = clear_color.map(f64::from);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            // DontCare store for the stencil format skips the TBDR tile
            // writeback of a texture nothing reads afterwards; the clear
            // values still define the in-pass depth/stencil state.
            let depth_store = if depth_read_back {
                MTLStoreAction::Store
            } else {
                MTLStoreAction::DontCare
            };
            let z = pass.depthAttachment();
            z.setTexture(Some(&depth));
            z.setLoadAction(MTLLoadAction::Clear);
            z.setClearDepth(f64::from(clear_depth));
            z.setStoreAction(depth_store);
            if depth_format == PreparedDepthFormat::Depth32FloatStencil8 {
                let stencil = pass.stencilAttachment();
                stencil.setTexture(Some(&depth));
                stencil.setLoadAction(MTLLoadAction::Clear);
                stencil.setClearStencil(0);
                stencil.setStoreAction(depth_store);
            }
            // Build all fallible buffers and depth states before beginning an encoder.
            let mut jobs = Vec::with_capacity(draws.len());
            for d in draws {
                let state = self.depth_state(d.depth)?;
                let mut buffers = Vec::new();
                for (stream, is_constant) in d
                    .vertex_buffers
                    .iter()
                    .map(|s| (s, false))
                    .chain(d.constants.iter().map(|s| (s, true)))
                {
                    buffers.push((
                        stream.slot,
                        is_constant,
                        self.new_stream_buffer(stream.bytes)?,
                    ));
                }
                jobs.push((state, buffers));
            }
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("V36.6 depth pass", "command buffer"))?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| MetalError::new("V36.6 depth pass", "encoder"))?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: w as f64,
                height: h as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            for (draw, (state, buffers)) in draws.iter().zip(jobs.iter()) {
                encoder.setRenderPipelineState(&draw.pipeline.pipeline);
                encoder.setDepthStencilState(Some(state));
                for (slot, both, buffer) in buffers {
                    unsafe {
                        encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, usize::from(*slot));
                        if *both {
                            encoder.setFragmentBuffer_offset_atIndex(
                                Some(buffer),
                                0,
                                usize::from(*slot),
                            );
                        }
                    }
                }
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        draw.vertex_count as usize,
                        1,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;
            let bpp = format.phoenix_v366_bpp();
            let mut output = vec![0; pixels * bpp];
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    w * bpp,
                    whole(w, h),
                    0,
                );
            }
            let depth = if depth_format == PreparedDepthFormat::Depth32Float {
                Some(
                    self.run(
                        DEPTH_READBACK,
                        "read_depth",
                        ComputeInput::Texture(&depth, pixels),
                    )?
                    .output
                    .into_iter()
                    .map(f32::from_bits)
                    .collect(),
                )
            } else {
                None
            };
            Ok((output, depth))
        })
    }
}
