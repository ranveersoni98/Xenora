// SPDX-License-Identifier: GPL-3.0-or-later

use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_metal::{
    MTLAutoreleasedRenderPipelineReflection, MTLBinding, MTLBindingType, MTLBlendFactor,
    MTLBlendOperation, MTLBuffer, MTLClearColor, MTLColorWriteMask, MTLCommandBuffer,
    MTLCommandEncoder, MTLCommandQueue, MTLCompareFunction, MTLDepthStencilDescriptor,
    MTLDepthStencilState, MTLDevice, MTLFunction, MTLIndexType, MTLLoadAction, MTLOrigin,
    MTLPipelineOption, MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResidencySet,
    MTLSamplerState, MTLShaderValidation, MTLSharedEvent, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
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

/// A GPU timeline on the render device. Signal commands use the render
/// context's queue; queue waits use a separate Metal command queue.
pub struct MetalRenderFence {
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    signal_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    wait_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    state: Mutex<RenderFenceState>,
}

struct RenderFenceState {
    pending_signal: Option<EventCommand>,
    enqueued_value: u64,
    failed: bool,
}

struct EventCommand(Retained<ProtocolObject<dyn MTLCommandBuffer>>);

// SAFETY: As with the compute submission table, committed Metal command
// buffers move between threads under exclusive access. We only query status
// and release the retained command under the pending-signal mutex.
unsafe impl Send for EventCommand {}

impl MetalRenderFence {
    /// Schedule an update after already-committed work on the render queue.
    /// At most one signal per fence remains in flight.
    pub fn signal(&self, value: u64) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            if value < state.enqueued_value || value == u64::MAX {
                return Err(MetalError::new(
                    "render fence signal",
                    "reserved or decreasing value",
                ));
            }
            if let Some(previous) = state.pending_signal.as_ref() {
                Self::finish(previous, Duration::from_secs(1))?;
            }
            let command = Self::event_command(&self.signal_queue)?;
            command
                .0
                .encodeSignalEvent_value((*self.event).as_ref(), value);
            command.0.commit();
            state.pending_signal = Some(command);
            state.enqueued_value = value;
            Ok(self.event.signaledValue())
        })
    }

    /// Read the completed shared-event value and surface a failed command.
    pub fn completed_value(&self) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            Self::retire_signal(&mut state)?;
            Ok(self.event.signaledValue())
        })
    }

    /// Wait on the host without enqueueing any GPU work.
    pub fn host_wait(&self, value: u64, timeout: Duration) -> Result<u64, MetalError> {
        let completed = self.completed_value()?;
        if completed < value {
            // Round down: a sub-millisecond budget is a poll.
            let millis = u64::try_from(timeout.min(Duration::from_secs(1)).as_millis()).unwrap();
            if millis != 0 {
                self.event.waitUntilSignaledValue_timeoutMS(value, millis);
            }
        }
        self.completed_value()
    }

    /// Encode a wait on another Metal queue once a producer has been
    /// committed. The wait value is a signal the producer scheduled with
    /// [`Self::signal`]. A value that was never enqueued is refused rather
    /// than treated as complete, because the event will not reach it on its
    /// own.
    pub fn queue_wait(&self, value: u64, timeout: Duration) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            Self::retire_signal(&mut state)?;
            if value > state.enqueued_value {
                return Err(MetalError::new(
                    "render fence",
                    "producer value has not been enqueued",
                ));
            }
            // An already-reached value is complete even with a zero budget.
            let completed = self.event.signaledValue();
            if completed >= value {
                return Ok(completed);
            }
            if timeout.is_zero() {
                return Err(MetalError::new(
                    "render fence",
                    "queue wait budget exhausted",
                ));
            }
            let command = Self::event_command(&self.wait_queue)?;
            command
                .0
                .encodeWaitForEvent_value((*self.event).as_ref(), value);
            command.0.commit();
            if let Err(error) = Self::finish(&command, timeout.min(Duration::from_secs(1))) {
                // Retire this fence permanently and release the wait buffer
                // even if the producer failed. The sentinel is never returned
                // by completed_value, and no dependent draw is submitted.
                state.failed = true;
                self.event.setSignaledValue(u64::MAX);
                return Err(error);
            }
            Self::retire_signal(&mut state)?;
            Ok(self.event.signaledValue())
        })
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, RenderFenceState>, MetalError> {
        let state = self
            .state
            .lock()
            .map_err(|_| MetalError::new("render fence", "state poisoned"))?;
        if state.failed {
            return Err(MetalError::new(
                "render fence",
                "previous queue wait failed",
            ));
        }
        Ok(state)
    }

    fn retire_signal(state: &mut RenderFenceState) -> Result<(), MetalError> {
        if let Some(command) = state.pending_signal.as_ref() {
            let status = command.0.status();
            if super::is_terminal(status) {
                check_command_status(&command.0, status)?;
                state.pending_signal = None;
            }
        }
        Ok(())
    }

    fn event_command(
        queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<EventCommand, MetalError> {
        queue
            .commandBuffer()
            .map(EventCommand)
            .ok_or_else(|| MetalError::new("render fence commandBuffer", "allocation failed"))
    }

    fn finish(command: &EventCommand, timeout: Duration) -> Result<(), MetalError> {
        let started = Instant::now();
        loop {
            let status = command.0.status();
            if super::is_terminal(status) {
                return check_command_status(&command.0, status);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(MetalError::new(
                    "render fence",
                    "event command deadline exceeded",
                ));
            }
            std::thread::sleep(remaining.min(Duration::from_micros(250)));
        }
    }
}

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
    /// the sampler to fragment sampler slot 0.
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
        self.validate_bc_extent(level.width, level.height, "BC1")?;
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
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
            .collect();
        self.new_buffer(&words)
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

/// Validate the caller's explicit buffer sets before any GPU work.
///
/// An empty stream cannot satisfy a declared constant buffer and is rejected
/// rather than bound as a zero-length allocation. Slot collisions are rejected
/// because the vertex stage shares one buffer index space between vertex and
/// constant buffers.
fn validate_geometry_streams(
    vertex: &[MetalBufferStream<'_>],
    constants: &[MetalBufferStream<'_>],
) -> Result<(), MetalError> {
    let mut slots = Vec::new();
    for stream in vertex.iter().chain(constants) {
        if stream.slot > MAX_GEOMETRY_SLOT {
            return Err(MetalError::new(
                "geometry binding",
                format!("buffer slot {} exceeds the supported range", stream.slot),
            ));
        }
        if stream.bytes.is_empty() || stream.bytes.len() % 4 != 0 {
            return Err(MetalError::new(
                "geometry binding",
                format!(
                    "buffer slot {} holds {} bytes; expected a nonzero multiple of four",
                    stream.slot,
                    stream.bytes.len()
                ),
            ));
        }
        if slots.contains(&stream.slot) {
            return Err(MetalError::new(
                "geometry binding",
                format!("buffer slot {} is bound twice", stream.slot),
            ));
        }
        slots.push(stream.slot);
    }
    Ok(())
}

/// Validate an explicit-ABI draw against the pipeline reflection.
///
/// Every used vertex binding must be a buffer the caller bound in either the
/// vertex or constant set. Every used fragment binding must be a constant
/// buffer, or the single sampled texture/sampler pair when it was supplied.
fn validate_geometry_render_bindings(
    reflection: &MTLAutoreleasedRenderPipelineReflection,
    vertex: &[MetalBufferStream<'_>],
    constants: &[MetalBufferStream<'_>],
    sampled: bool,
) -> Result<(), MetalError> {
    let bound = |bindings: &[MetalBufferStream<'_>], index| {
        bindings
            .iter()
            .any(|stream| usize::from(stream.slot) == index)
    };
    let vertex_bindings = reflection.vertexBindings();
    for index in 0..vertex_bindings.count() {
        let binding = vertex_bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        if binding.r#type() != MTLBindingType::Buffer
            || !(bound(vertex, slot) || bound(constants, slot))
        {
            return Err(MetalError::new(
                "validate render reflection",
                format!("vertex buffer {slot} is not bound by the caller"),
            ));
        }
    }
    let fragment_bindings = reflection.fragmentBindings();
    for index in 0..fragment_bindings.count() {
        let binding = fragment_bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        let supported = match binding.r#type() {
            MTLBindingType::Buffer => bound(constants, slot),
            MTLBindingType::Texture | MTLBindingType::Sampler => sampled && slot == 0,
            _ => false,
        };
        if !supported {
            return Err(MetalError::new(
                "validate render reflection",
                format!("fragment binding {slot} is not bound by the caller"),
            ));
        }
    }
    Ok(())
}

/// Validate the fixed binding contract of the bounded textured render
/// primitive against the shader reflection emitted by Metal. Vertex buffer 0
/// is positions and vertex buffer 1 is colors; fragment texture/sampler 0 are
/// available only when the caller bound them. Any other used resource is
/// rejected before encoding instead of relying on Metal validation to fault
/// or silently dropping the mismatch.
fn validate_sampled_render_bindings(
    reflection: &MTLAutoreleasedRenderPipelineReflection,
    sampled: bool,
) -> Result<(), MetalError> {
    validate_render_vertex_bindings(&reflection.vertexBindings())?;
    validate_render_fragment_bindings(&reflection.fragmentBindings(), sampled)
}

fn validate_render_vertex_bindings(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
) -> Result<(), MetalError> {
    for index in 0..bindings.count() {
        let binding = bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        if binding.r#type() != MTLBindingType::Buffer || binding.index() > 1 {
            return Err(MetalError::new(
                "validate render reflection",
                format!(
                    "vertex binding {} is outside the position/color buffer contract",
                    binding.index()
                ),
            ));
        }
    }
    Ok(())
}

fn validate_render_fragment_bindings(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    sampled: bool,
) -> Result<(), MetalError> {
    for index in 0..bindings.count() {
        let binding = bindings.objectAtIndex(index);
        if !binding.isUsed() {
            continue;
        }
        let slot = binding.index();
        let supported = match binding.r#type() {
            MTLBindingType::Texture => sampled && slot == 0,
            MTLBindingType::Sampler => sampled && slot == 0,
            _ => false,
        };
        if !supported {
            return Err(MetalError::new(
                "validate render reflection",
                format!("fragment binding {slot} is outside the bound texture/sampler contract"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn verify_render_validation(
    pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
) -> Result<(), MetalError> {
    if std::env::var("MTL_SHADER_VALIDATION").as_deref() != Ok("1") {
        return Ok(());
    }
    if !pipeline.respondsToSelector(sel!(shaderValidation)) {
        return Err(MetalError::new(
            "shaderValidation",
            "the runtime lacks the render pipeline state query",
        ));
    }
    // SAFETY: The selector exists and the newly created pipeline is private
    // to this thread. Its non-atomic property is read before encoding.
    if unsafe { pipeline.shaderValidation() } != MTLShaderValidation::Enabled {
        return Err(MetalError::new(
            "shaderValidation",
            "shader validation requested but inactive for the render pipeline",
        ));
    }
    Ok(())
}

const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float;
const MAX_DEPTH_DRAWS: usize = 16;

const DEPTH_SOURCE: &str = r"
#include <metal_stdlib>
using namespace metal;

vertex float4 depth_vertex(uint id [[vertex_id]],
                           const device float4 *positions [[buffer(0)]]) {
    return positions[id];
}

fragment float4 depth_flat(constant float4 &color [[buffer(0)]]) {
    return color;
}

fragment float4 depth_textured(float4 position [[position]],
                               texture2d<float> image [[texture(0)]],
                               constant float2 &extent [[buffer(0)]]) {
    constexpr sampler nearest(coord::normalized, filter::nearest, address::clamp_to_edge);
    return image.sample(nearest, position.xy / extent);
}
";

const DEPTH_READBACK: &str = r"
#include <metal_stdlib>
using namespace metal;
kernel void read_depth(depth2d<float, access::read> depth [[texture(0)]],
                       device uint *output [[buffer(1)]],
                       uint index [[thread_position_in_grid]]) {
    uint width = depth.get_width();
    output[index] = as_type<uint>(depth.read(uint2(index % width, index / width)));
}
";

/// Comparison of a fragment's depth against the stored depth; it passes when
/// `fragment <compare> stored` holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthCompare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl DepthCompare {
    pub(crate) fn metal(self) -> MTLCompareFunction {
        match self {
            Self::Never => MTLCompareFunction::Never,
            Self::Less => MTLCompareFunction::Less,
            Self::Equal => MTLCompareFunction::Equal,
            Self::LessEqual => MTLCompareFunction::LessEqual,
            Self::Greater => MTLCompareFunction::Greater,
            Self::NotEqual => MTLCompareFunction::NotEqual,
            Self::GreaterEqual => MTLCompareFunction::GreaterEqual,
            Self::Always => MTLCompareFunction::Always,
        }
    }
}

/// Depth test and write enable of one draw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DepthState {
    pub compare: DepthCompare,
    pub write: bool,
}

impl DepthState {
    /// No depth test and no depth write: the only state allowed without a
    /// depth attachment.
    pub const DISABLED: Self = Self {
        compare: DepthCompare::Always,
        write: false,
    };
}

/// Colour source of one depth-pass draw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthFill {
    /// A constant RGBA8 colour.
    Flat([u8; 4]),
    /// The pass's BC1 texture, sampled with nearest filtering at the pixel centre.
    Bc1Texture,
}

/// One triangle of a depth pass: three clip-space positions, colour and depth state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthDraw {
    pub positions: [[f32; 4]; 3],
    pub fill: DepthFill,
    pub depth: DepthState,
}

/// An offscreen pass of up to 16 triangles drawn in order into a cleared
/// RGBA8Unorm target with viewport depth range 0..1.
///
/// With `clear_depth`, the pass has a `Depth32Float` attachment cleared to that
/// value and stored after the pass. Without it, the pass has no depth
/// attachment and every draw must use [`DepthState::DISABLED`].
#[derive(Clone, Copy, Debug)]
pub struct DepthPass<'a> {
    pub extent: [usize; 2],
    pub clear_color: [u8; 4],
    pub clear_depth: Option<f32>,
    pub draws: &'a [DepthDraw],
    /// A validated BC1 upload whose base level of layer 0 is uploaded to a
    /// native `BC1_RGBA` texture as the original blocks, without CPU decoding.
    pub texture: Option<&'a Bc1Upload<'a>>,
}

/// Colour bytes, tightly packed top-to-bottom, and the stored depth values
/// when the pass has a depth attachment.
#[derive(Clone, Debug, PartialEq)]
pub struct DepthOutput {
    pub color: Vec<u8>,
    pub depth: Option<Vec<f32>>,
}

impl NativeCompute {
    /// Draw a depth-tested offscreen pass and read back colour and depth.
    ///
    /// Each draw sets its own depth state before drawing, so depth compare,
    /// clear and write enable act exactly as the pass describes. The stored
    /// depth is read back by a compute kernel that returns each value as
    /// the texture read gives it, without numeric conversion.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid extent, too many draws, non-finite
    /// positions, a depth state without depth attachment, a non-finite clear
    /// depth or one outside 0..=1, a textured draw without texture, unavailable
    /// BC compression (operation `supportsBCTextureCompression`), or Metal
    /// setup or execution failure.
    pub fn render_depth(&self, pass: &DepthPass<'_>) -> Result<DepthOutput, MetalError> {
        let [width, height] = pass.extent;
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        validate_depth_pass(pass)?;
        let bc1 = pass
            .texture
            .map(|upload| {
                let level = upload.subresource(0, 0).map_err(|error| {
                    MetalError::new("texture subresource", format!("{error:?}"))
                })?;
                self.validate_bc_extent(level.width, level.height, "BC1")?;
                self.new_bc1_texture(&level)
            })
            .transpose()?;

        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self.compile_library(DEPTH_SOURCE, &options)?;
            let vertex = find_function(&library, "depth_vertex")?;
            let depth_format = if pass.clear_depth.is_some() {
                DEPTH_FORMAT
            } else {
                MTLPixelFormat::Invalid
            };
            let flat = self.depth_pipeline(
                &vertex,
                &*find_function(&library, "depth_flat")?,
                depth_format,
            )?;
            let textured = self.depth_pipeline(
                &vertex,
                &*find_function(&library, "depth_textured")?,
                depth_format,
            )?;
            let color = self.new_target(
                PIXEL_FORMAT,
                width,
                height,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            let pass_descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: Slot zero is the only color attachment for this pass.
            let attachment = unsafe {
                pass_descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(0)
            };
            attachment.setTexture(Some(&color));
            attachment.setLoadAction(MTLLoadAction::Clear);
            let [red, green, blue, alpha] = pass.clear_color.map(|value| f64::from(value) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            attachment.setStoreAction(MTLStoreAction::Store);
            let depth = pass
                .clear_depth
                .map(|clear| {
                    let texture = self.new_target(
                        DEPTH_FORMAT,
                        width,
                        height,
                        MTLStorageMode::Private,
                        MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
                    )?;
                    let depth_attachment = pass_descriptor.depthAttachment();
                    depth_attachment.setTexture(Some(&texture));
                    depth_attachment.setLoadAction(MTLLoadAction::Clear);
                    depth_attachment.setClearDepth(f64::from(clear));
                    depth_attachment.setStoreAction(MTLStoreAction::Store);
                    Ok::<_, MetalError>(texture)
                })
                .transpose()?;

            // A pass without draws still clears and stores both attachments.
            let words: Vec<u32> = pass
                .draws
                .iter()
                .flat_map(|draw| draw.positions.as_flattened())
                .map(|value| value.to_bits())
                .collect();
            let positions = (!words.is_empty())
                .then(|| self.new_buffer(&words))
                .transpose()?;
            // Everything fallible is resolved before encoding starts, so an
            // error never leaves an encoder without endEncoding.
            let states = pass
                .draws
                .iter()
                .map(|draw| {
                    depth
                        .as_ref()
                        .map(|_| self.depth_state(draw.depth))
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            let extent = [width as f32, height as f32];
            for (index, (draw, state)) in pass.draws.iter().zip(&states).enumerate() {
                if let Some(state) = state {
                    encoder.setDepthStencilState(Some(state));
                }
                // SAFETY: The position buffer holds three float4s per draw and
                // the vertex stage reads only this draw's three. Fragment
                // constants are copied by Metal and match the declared types.
                // The texture, when bound, is a live BC1 texture of this device.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(positions.as_deref(), index * 48, 0);
                    match draw.fill {
                        DepthFill::Flat(rgba) => {
                            encoder.setRenderPipelineState(&flat);
                            let rgba = rgba.map(|value| f32::from(value) / 255.0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&rgba).cast(),
                                size_of_val(&rgba),
                                0,
                            );
                        }
                        DepthFill::Bc1Texture => {
                            encoder.setRenderPipelineState(&textured);
                            encoder.setFragmentTexture_atIndex(bc1.as_deref(), 0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&extent).cast(),
                                size_of_val(&extent),
                                0,
                            );
                        }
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

            let mut output = vec![0; pixels * 4];
            // SAFETY: GPU writes have completed, and the initialized output
            // allocation fits the entire shared texture with tightly packed rows.
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    width * 4,
                    whole(width, height),
                    0,
                );
            }
            let depth = depth
                .map(|texture| {
                    self.run(
                        DEPTH_READBACK,
                        "read_depth",
                        ComputeInput::Texture(&texture, pixels),
                    )
                    .map(|profile| profile.output.into_iter().map(f32::from_bits).collect())
                })
                .transpose()?;
            Ok(DepthOutput {
                color: output,
                depth,
            })
        })
    }

    fn depth_pipeline(
        &self,
        vertex: &ProtocolObject<dyn MTLFunction>,
        fragment: &ProtocolObject<dyn MTLFunction>,
        depth_format: MTLPixelFormat,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(vertex));
        descriptor.setFragmentFunction(Some(fragment));
        // SAFETY: Slot zero is the only color attachment for this pipeline.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(PIXEL_FORMAT);
        descriptor.setDepthAttachmentPixelFormat(depth_format);
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| {
                MetalError::new(
                    "newRenderPipelineStateWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            })?;
        verify_render_validation(&pipeline)?;
        Ok(pipeline)
    }

    fn depth_state(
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

    fn new_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and both
        // RGBA8Unorm and Depth32Float are renderable on every Apple GPU family.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            )
        };
        descriptor.setStorageMode(storage);
        descriptor.setUsage(usage);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "render target allocation failed",
                )
            })
    }

    fn new_bc1_texture(
        &self,
        level: &Bc1Subresource<'_>,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        let texture = self.new_target(
            MTLPixelFormat::BC1_RGBA,
            level.width,
            level.height,
            MTLStorageMode::Shared,
            MTLTextureUsage::ShaderRead,
        )?;
        // Apple documents a zero stride for a single compressed block row.
        let bytes_per_row = if level.height <= 4 {
            0
        } else {
            level.row_pitch
        };
        // SAFETY: The region spans the whole level. The level comes only from
        // `Bc1Upload::subresource`, whose layout validation guarantees that the
        // bytes hold every block row, including partial edge blocks, at this
        // block-aligned stride.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                whole(level.width, level.height),
                0,
                NonNull::from(level.bytes).cast(),
                bytes_per_row,
            );
        }
        Ok(texture)
    }
}

const MAX_INDEXED_VERTICES: usize = 1024;
const MAX_INDICES: usize = 4096;

/// An index buffer of 16- or 32-bit unsigned indices.
#[derive(Clone, Copy, Debug)]
pub enum IndexBuffer<'a> {
    U16(&'a [u16]),
    U32(&'a [u32]),
}

impl IndexBuffer<'_> {
    fn len(self) -> usize {
        match self {
            Self::U16(indices) => indices.len(),
            Self::U32(indices) => indices.len(),
        }
    }

    fn index(self, position: usize) -> u32 {
        match self {
            Self::U16(indices) => u32::from(indices[position]),
            Self::U32(indices) => indices[position],
        }
    }

    fn restart(self) -> u32 {
        match self {
            Self::U16(_) => u32::from(u16::MAX),
            Self::U32(_) => u32::MAX,
        }
    }

    fn size(self) -> usize {
        match self {
            Self::U16(_) => 2,
            Self::U32(_) => 4,
        }
    }

    /// The indices packed into little-endian words, the last one zero-padded.
    fn words(self) -> Vec<u32> {
        match self {
            Self::U16(indices) => indices
                .chunks(2)
                .map(|pair| {
                    u32::from(pair[0]) | pair.get(1).map_or(0, |&high| u32::from(high) << 16)
                })
                .collect(),
            Self::U32(indices) => indices.to_vec(),
        }
    }
}

/// One indexed triangle-list draw: `index_count` indices from `start_index`,
/// each fetching vertex `index + base_vertex`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedDraw {
    pub start_index: usize,
    pub index_count: usize,
    pub base_vertex: i32,
    pub fill: DepthFill,
}

/// An offscreen pass of up to 16 indexed draws, in order, into a cleared
/// RGBA8Unorm target without depth attachment.
#[derive(Clone, Copy, Debug)]
pub struct IndexedPass<'a> {
    pub extent: [usize; 2],
    pub clear_color: [u8; 4],
    /// Up to 1024 clip-space float4 positions.
    pub vertices: &'a [[f32; 4]],
    /// Up to 4096 indices shared by every draw.
    pub indices: IndexBuffer<'a>,
    pub draws: &'a [IndexedDraw],
    /// As [`DepthPass::texture`], for [`DepthFill::Bc1Texture`] draws.
    pub texture: Option<&'a Bc1Upload<'a>>,
}

impl NativeCompute {
    /// Draw an indexed offscreen pass and read back its colour.
    ///
    /// Each draw is one native `drawIndexedPrimitives` call on the pass's
    /// index buffer with the draw's start offset and signed base vertex, so
    /// Metal itself fetches the vertices. Every fetched vertex is checked
    /// against the vertex buffer first: out-of-range fetches and raw
    /// primitive-restart values are rejected, never left to the GPU. Base vertex needs no capability query: the
    /// Apple family 7 that [`NativeCompute::new`] requires supports it.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid extent, too many draws, vertices or
    /// indices, non-finite positions, an index count that is zero or not a
    /// multiple of 3, an index range past the buffer, a primitive-restart
    /// index, a fetched vertex outside the vertex buffer, a textured draw without texture, unavailable BC
    /// compression (operation `supportsBCTextureCompression`), or Metal setup
    /// or execution failure.
    pub fn render_indexed(&self, pass: &IndexedPass<'_>) -> Result<Vec<u8>, MetalError> {
        let [width, height] = pass.extent;
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        validate_indexed_pass(pass)?;
        let bc1 = pass
            .texture
            .map(|upload| {
                let level = upload.subresource(0, 0).map_err(|error| {
                    MetalError::new("texture subresource", format!("{error:?}"))
                })?;
                self.validate_bc_extent(level.width, level.height, "BC1")?;
                self.new_bc1_texture(&level)
            })
            .transpose()?;

        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self.compile_library(DEPTH_SOURCE, &options)?;
            let vertex = find_function(&library, "depth_vertex")?;
            let flat = self.depth_pipeline(
                &vertex,
                &*find_function(&library, "depth_flat")?,
                MTLPixelFormat::Invalid,
            )?;
            let textured = self.depth_pipeline(
                &vertex,
                &*find_function(&library, "depth_textured")?,
                MTLPixelFormat::Invalid,
            )?;
            let color = self.new_target(
                PIXEL_FORMAT,
                width,
                height,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            let pass_descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: Slot zero is the only color attachment for this pass.
            let attachment = unsafe {
                pass_descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(0)
            };
            attachment.setTexture(Some(&color));
            attachment.setLoadAction(MTLLoadAction::Clear);
            let [red, green, blue, alpha] = pass.clear_color.map(|value| f64::from(value) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            attachment.setStoreAction(MTLStoreAction::Store);
            let positions: Vec<u32> = pass
                .vertices
                .as_flattened()
                .iter()
                .map(|value| value.to_bits())
                .collect();
            let positions = self.new_buffer(&positions)?;
            let indices = self.new_buffer(&pass.indices.words())?;
            let index_type = match pass.indices {
                IndexBuffer::U16(_) => MTLIndexType::UInt16,
                IndexBuffer::U32(_) => MTLIndexType::UInt32,
            };
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            let extent = [width as f32, height as f32];
            for draw in pass.draws {
                // SAFETY: Validation proved that every index the draw reads lies
                // inside the index buffer, that the offset is a multiple of the
                // index size, and that every `index + base_vertex` names a float4
                // of the position buffer, the only memory the vertex stage reads.
                // Fragment constants are copied by Metal and match the declared
                // types. The texture, when bound, is a live BC1 texture of this
                // device; both buffers outlive the command.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&positions), 0, 0);
                    match draw.fill {
                        DepthFill::Flat(rgba) => {
                            encoder.setRenderPipelineState(&flat);
                            let rgba = rgba.map(|value| f32::from(value) / 255.0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&rgba).cast(),
                                size_of_val(&rgba),
                                0,
                            );
                        }
                        DepthFill::Bc1Texture => {
                            encoder.setRenderPipelineState(&textured);
                            encoder.setFragmentTexture_atIndex(bc1.as_deref(), 0);
                            encoder.setFragmentBytes_length_atIndex(
                                NonNull::from(&extent).cast(),
                                size_of_val(&extent),
                                0,
                            );
                        }
                    }
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        MTLPrimitiveType::Triangle,
                        draw.index_count,
                        index_type,
                        &indices,
                        draw.start_index * pass.indices.size(),
                        1,
                        draw.base_vertex as isize,
                        0,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;

            let mut output = vec![0; pixels * 4];
            // SAFETY: GPU writes have completed, and the initialized output
            // allocation fits the entire shared texture with tightly packed rows.
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    width * 4,
                    whole(width, height),
                    0,
                );
            }
            Ok(output)
        })
    }
}

fn validate_indexed_pass(pass: &IndexedPass<'_>) -> Result<(), MetalError> {
    let invalid = |reason: String| Err(MetalError::new("indexed pass", reason));
    if pass.draws.len() > MAX_DEPTH_DRAWS {
        return invalid("expected at most 16 draws".to_owned());
    }
    if !(1..=MAX_INDEXED_VERTICES).contains(&pass.vertices.len())
        || !(1..=MAX_INDICES).contains(&pass.indices.len())
    {
        return invalid("expected 1..=1024 vertices and 1..=4096 indices".to_owned());
    }
    if pass
        .vertices
        .as_flattened()
        .iter()
        .any(|value| !value.is_finite())
    {
        return Err(MetalError::new(
            "render input",
            "expected finite vertex data",
        ));
    }
    for (number, draw) in pass.draws.iter().enumerate() {
        if draw.index_count == 0 || !draw.index_count.is_multiple_of(3) {
            return invalid(format!(
                "draw {number}: index count must be a nonzero multiple of 3"
            ));
        }
        let end = draw
            .start_index
            .checked_add(draw.index_count)
            .filter(|&end| end <= pass.indices.len())
            .ok_or_else(|| {
                MetalError::new(
                    "indexed pass",
                    format!("draw {number}: index range past the index buffer"),
                )
            })?;
        for position in draw.start_index..end {
            let index = pass.indices.index(position);
            // Metal documents 0xFFFF / 0xFFFFFFFF as the primitive-restart value
            // of indexed draws without defining it for triangle lists, so the
            // raw value is rejected whatever the base vertex.
            if index == pass.indices.restart() {
                return invalid(format!(
                    "draw {number}: index {position} is the primitive-restart value"
                ));
            }
            let vertex = i64::from(index) + i64::from(draw.base_vertex);
            if !(0..pass.vertices.len() as i64).contains(&vertex) {
                return invalid(format!(
                    "draw {number}: index {position} fetches vertex {vertex} outside the vertex buffer"
                ));
            }
        }
        if draw.fill == DepthFill::Bc1Texture && pass.texture.is_none() {
            return invalid("textured draw without texture".to_owned());
        }
    }
    Ok(())
}

fn validate_depth_pass(pass: &DepthPass<'_>) -> Result<(), MetalError> {
    if pass.draws.len() > MAX_DEPTH_DRAWS {
        return Err(MetalError::new("depth pass", "expected at most 16 draws"));
    }
    if pass
        .draws
        .iter()
        .flat_map(|draw| draw.positions.as_flattened())
        .any(|value| !value.is_finite())
    {
        return Err(MetalError::new(
            "render input",
            "expected finite vertex data",
        ));
    }
    if let Some(clear) = pass.clear_depth
        && !(0.0..=1.0).contains(&clear)
    {
        return Err(MetalError::new(
            "depth pass",
            "expected a clear depth in 0..=1",
        ));
    }
    if pass.clear_depth.is_none()
        && pass
            .draws
            .iter()
            .any(|draw| draw.depth != DepthState::DISABLED)
    {
        return Err(MetalError::new(
            "depth pass",
            "a depth test or write needs a depth attachment",
        ));
    }
    if pass.texture.is_none()
        && pass
            .draws
            .iter()
            .any(|draw| draw.fill == DepthFill::Bc1Texture)
    {
        return Err(MetalError::new(
            "depth pass",
            "textured draw without texture",
        ));
    }
    Ok(())
}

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

/// A blend factor, as Metal defines it for the RGB and the alpha channel.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BlendFactor {
    Zero,
    One,
    SourceColor,
    OneMinusSourceColor,
    SourceAlpha,
    OneMinusSourceAlpha,
    DestinationColor,
    OneMinusDestinationColor,
    DestinationAlpha,
    OneMinusDestinationAlpha,
}

impl BlendFactor {
    fn metal(self) -> MTLBlendFactor {
        match self {
            Self::Zero => MTLBlendFactor::Zero,
            Self::One => MTLBlendFactor::One,
            Self::SourceColor => MTLBlendFactor::SourceColor,
            Self::OneMinusSourceColor => MTLBlendFactor::OneMinusSourceColor,
            Self::SourceAlpha => MTLBlendFactor::SourceAlpha,
            Self::OneMinusSourceAlpha => MTLBlendFactor::OneMinusSourceAlpha,
            Self::DestinationColor => MTLBlendFactor::DestinationColor,
            Self::OneMinusDestinationColor => MTLBlendFactor::OneMinusDestinationColor,
            Self::DestinationAlpha => MTLBlendFactor::DestinationAlpha,
            Self::OneMinusDestinationAlpha => MTLBlendFactor::OneMinusDestinationAlpha,
        }
    }
}

/// A blend operation combining the weighted source and destination; `Min`
/// and `Max` take the unweighted values and ignore the factors.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BlendOperation {
    Add,
    Subtract,
    ReverseSubtract,
    Min,
    Max,
}

impl BlendOperation {
    fn metal(self) -> MTLBlendOperation {
        match self {
            Self::Add => MTLBlendOperation::Add,
            Self::Subtract => MTLBlendOperation::Subtract,
            Self::ReverseSubtract => MTLBlendOperation::ReverseSubtract,
            Self::Min => MTLBlendOperation::Min,
            Self::Max => MTLBlendOperation::Max,
        }
    }
}

/// Separate RGB and alpha blend equations of one draw.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlendState {
    pub source_rgb: BlendFactor,
    pub destination_rgb: BlendFactor,
    pub rgb_operation: BlendOperation,
    pub source_alpha: BlendFactor,
    pub destination_alpha: BlendFactor,
    pub alpha_operation: BlendOperation,
}

/// The colour channels a draw writes; the others keep the stored value.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ColorWriteMask {
    pub red: bool,
    pub green: bool,
    pub blue: bool,
    pub alpha: bool,
}

impl ColorWriteMask {
    pub const ALL: Self = Self {
        red: true,
        green: true,
        blue: true,
        alpha: true,
    };

    fn metal(self) -> MTLColorWriteMask {
        [
            (self.red, MTLColorWriteMask::Red),
            (self.green, MTLColorWriteMask::Green),
            (self.blue, MTLColorWriteMask::Blue),
            (self.alpha, MTLColorWriteMask::Alpha),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(MTLColorWriteMask::None, |mask, (_, bit)| mask | bit)
    }
}

/// One flat-coloured triangle of a blend pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlendDraw {
    pub positions: [[f32; 4]; 3],
    pub color: [u8; 4],
    /// `None` disables blending: the source replaces the masked channels.
    pub blend: Option<BlendState>,
    pub write_mask: ColorWriteMask,
}

/// An offscreen pass of up to 16 triangles drawn in order into a cleared
/// RGBA8Unorm target without depth attachment.
#[derive(Clone, Copy, Debug)]
pub struct BlendPass<'a> {
    pub extent: [usize; 2],
    pub clear_color: [u8; 4],
    pub draws: &'a [BlendDraw],
}

impl NativeCompute {
    /// Draw a blended, write-masked offscreen pass and read back its colour.
    ///
    /// Blend state and write mask are pipeline state in Metal, so each draw
    /// gets its own pipeline built from exactly the draw's settings.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid extent, too many draws, non-finite
    /// positions, or Metal setup or execution failure.
    pub fn render_blend(&self, pass: &BlendPass<'_>) -> Result<Vec<u8>, MetalError> {
        let [width, height] = pass.extent;
        let pixels = width
            .checked_mul(height)
            .filter(|&count| (1..=MAX_PIXELS).contains(&count))
            .ok_or_else(|| MetalError::new("render bounds", "expected 1..=4096 pixels"))?;
        if pass.draws.len() > MAX_DEPTH_DRAWS {
            return Err(MetalError::new("blend pass", "expected at most 16 draws"));
        }
        if pass
            .draws
            .iter()
            .flat_map(|draw| draw.positions.as_flattened())
            .any(|value| !value.is_finite())
        {
            return Err(MetalError::new(
                "render input",
                "expected finite vertex data",
            ));
        }

        autoreleasepool(|_| {
            let options = compile_options()?;
            let library = self.compile_library(DEPTH_SOURCE, &options)?;
            let vertex = find_function(&library, "depth_vertex")?;
            let fragment = find_function(&library, "depth_flat")?;
            let pipelines = pass
                .draws
                .iter()
                .map(|draw| self.blend_pipeline(&vertex, &fragment, draw))
                .collect::<Result<Vec<_>, _>>()?;
            let color = self.new_target(
                PIXEL_FORMAT,
                width,
                height,
                MTLStorageMode::Shared,
                MTLTextureUsage::RenderTarget,
            )?;
            let pass_descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
            // SAFETY: Slot zero is the only color attachment for this pass.
            let attachment = unsafe {
                pass_descriptor
                    .colorAttachments()
                    .objectAtIndexedSubscript(0)
            };
            attachment.setTexture(Some(&color));
            attachment.setLoadAction(MTLLoadAction::Clear);
            let [red, green, blue, alpha] = pass.clear_color.map(|value| f64::from(value) / 255.0);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            attachment.setStoreAction(MTLStoreAction::Store);
            let words: Vec<u32> = pass
                .draws
                .iter()
                .flat_map(|draw| draw.positions.as_flattened())
                .map(|value| value.to_bits())
                .collect();
            let positions = (!words.is_empty())
                .then(|| self.new_buffer(&words))
                .transpose()?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "render command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "render encoder creation failed",
                    )
                })?;
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });
            for (index, (draw, pipeline)) in pass.draws.iter().zip(&pipelines).enumerate() {
                encoder.setRenderPipelineState(pipeline);
                let rgba = draw.color.map(|value| f32::from(value) / 255.0);
                // SAFETY: The position buffer holds three float4s per draw and
                // the vertex stage reads only this draw's three. The fragment
                // constant is copied by Metal and matches the declared float4.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(positions.as_deref(), index * 48, 0);
                    encoder.setFragmentBytes_length_atIndex(
                        NonNull::from(&rgba).cast(),
                        size_of_val(&rgba),
                        0,
                    );
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        3,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;

            let mut output = vec![0; pixels * 4];
            // SAFETY: GPU writes have completed, and the initialized output
            // allocation fits the entire shared texture with tightly packed rows.
            unsafe {
                color.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(output.as_mut_slice()).cast(),
                    width * 4,
                    whole(width, height),
                    0,
                );
            }
            Ok(output)
        })
    }

    fn blend_pipeline(
        &self,
        vertex: &ProtocolObject<dyn MTLFunction>,
        fragment: &ProtocolObject<dyn MTLFunction>,
        draw: &BlendDraw,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, MetalError> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(vertex));
        descriptor.setFragmentFunction(Some(fragment));
        // SAFETY: Slot zero is the only color attachment for this pipeline.
        let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(PIXEL_FORMAT);
        attachment.setWriteMask(draw.write_mask.metal());
        attachment.setBlendingEnabled(draw.blend.is_some());
        if let Some(blend) = draw.blend {
            attachment.setSourceRGBBlendFactor(blend.source_rgb.metal());
            attachment.setDestinationRGBBlendFactor(blend.destination_rgb.metal());
            attachment.setRgbBlendOperation(blend.rgb_operation.metal());
            attachment.setSourceAlphaBlendFactor(blend.source_alpha.metal());
            attachment.setDestinationAlphaBlendFactor(blend.destination_alpha.metal());
            attachment.setAlphaBlendOperation(blend.alpha_operation.metal());
        }
        let pipeline = self
            .device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| {
                MetalError::new(
                    "newRenderPipelineStateWithDescriptor",
                    error.localizedDescription().to_string(),
                )
            })?;
        verify_render_validation(&pipeline)?;
        Ok(pipeline)
    }
}

/// Supported render-target pixel formats for prepared native Metal pipelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreparedRenderTargetFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    Rgba16Float,
    R8Unorm,
    Rgba8Srgb,
    Bgra8Srgb,
    Rgb10A2Unorm,
    Rg11B10Float,
}

impl PreparedRenderTargetFormat {
    pub const fn phoenix_v366_bpp(self) -> usize {
        match self {
            Self::Rgba16Float => 8,
            Self::R8Unorm => 1,
            _ => 4,
        }
    }
    /// Map a documented `DXGI_FORMAT` code to a Metal render-target format.
    #[must_use]
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            28 => Some(Self::Rgba8Unorm),
            87 => Some(Self::Bgra8Unorm),
            10 => Some(Self::Rgba16Float),
            61 | 65 => Some(Self::R8Unorm),
            29 => Some(Self::Rgba8Srgb),
            91 => Some(Self::Bgra8Srgb),
            24 => Some(Self::Rgb10A2Unorm),
            26 => Some(Self::Rg11B10Float),
            _ => None,
        }
    }

    const fn metal(self) -> MTLPixelFormat {
        match self {
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            Self::Rgba16Float => MTLPixelFormat::RGBA16Float,
            Self::R8Unorm => MTLPixelFormat::R8Unorm,
            Self::Rgba8Srgb => MTLPixelFormat::RGBA8Unorm_sRGB,
            Self::Bgra8Srgb => MTLPixelFormat::BGRA8Unorm_sRGB,
            Self::Rgb10A2Unorm => MTLPixelFormat::RGB10A2Unorm,
            Self::Rg11B10Float => MTLPixelFormat::RG11B10Float,
        }
    }
}

/// Supported depth/stencil attachment formats for prepared native Metal pipelines.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreparedDepthFormat {
    None,
    Depth32Float,
    Depth24UnormStencil8,
    Depth32FloatStencil8,
}

impl PreparedDepthFormat {
    /// Map a documented `DXGI_FORMAT` code to a Metal depth/stencil format.
    #[must_use]
    pub const fn from_dxgi(format: u32) -> Option<Self> {
        match format {
            0 => Some(Self::None),
            40 => Some(Self::Depth32Float),
            45 => Some(Self::Depth24UnormStencil8),
            20 => Some(Self::Depth32FloatStencil8),
            _ => None,
        }
    }

    const fn metal(self) -> MTLPixelFormat {
        match self {
            Self::None => MTLPixelFormat::Invalid,
            Self::Depth32Float => MTLPixelFormat::Depth32Float,
            Self::Depth24UnormStencil8 => MTLPixelFormat::Depth24Unorm_Stencil8,
            Self::Depth32FloatStencil8 => MTLPixelFormat::Depth32Float_Stencil8,
        }
    }
}

/// Per-attachment blend and write-mask state for a prepared Metal pipeline.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PreparedBlendAttachment {
    pub blend: Option<BlendState>,
    pub write_mask: ColorWriteMask,
}

impl Default for PreparedBlendAttachment {
    fn default() -> Self {
        Self {
            blend: None,
            write_mask: ColorWriteMask::ALL,
        }
    }
}

/// Description used to compile, validate, and cache a native `MTLRenderPipelineState`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PreparedPipelineDesc {
    pub msl: String,
    pub entries: [String; 2],
    pub color_formats: Vec<PreparedRenderTargetFormat>,
    pub depth_format: PreparedDepthFormat,
    pub sample_count: u32,
    pub attachments: Vec<PreparedBlendAttachment>,
}

impl PreparedPipelineDesc {
    /// Construct a default single-RGBA8Unorm pipeline description for compiled MSL.
    #[must_use]
    pub fn single_rgba8(msl: String, vertex_entry: &str, fragment_entry: &str) -> Self {
        Self {
            msl,
            entries: [vertex_entry.to_string(), fragment_entry.to_string()],
            color_formats: vec![PreparedRenderTargetFormat::Rgba8Unorm],
            depth_format: PreparedDepthFormat::None,
            sample_count: 1,
            attachments: vec![PreparedBlendAttachment::default()],
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct PreparedPipelineKey {
    msl: String,
    entries: [String; 2],
    color_formats: Vec<PreparedRenderTargetFormat>,
    depth_format: PreparedDepthFormat,
    sample_count: u32,
    attachments: Vec<PreparedBlendAttachment>,
}

/// A compiled and validated native `MTLRenderPipelineState` with reflected binding slots.
pub struct PreparedRenderPipeline {
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pub color_formats: Vec<PreparedRenderTargetFormat>,
    pub depth_format: PreparedDepthFormat,
    pub sample_count: u32,
    pub vertex_buffer_slots: Vec<u8>,
    pub fragment_buffer_slots: Vec<u8>,
    pub vertex_texture_slots: Vec<u8>,
    pub vertex_sampler_slots: Vec<u8>,
    pub fragment_texture_slots: Vec<u8>,
    pub fragment_sampler_slots: Vec<u8>,
}

// SAFETY: Metal pipeline state objects are immutable once created and safe to share across threads.
unsafe impl Send for PreparedRenderPipeline {}
// SAFETY: Metal pipeline state objects are immutable once created and safe to share across threads.
unsafe impl Sync for PreparedRenderPipeline {}

impl std::fmt::Debug for PreparedRenderPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRenderPipeline")
            .field("color_formats", &self.color_formats)
            .field("depth_format", &self.depth_format)
            .field("sample_count", &self.sample_count)
            .field("vertex_buffer_slots", &self.vertex_buffer_slots)
            .field("fragment_buffer_slots", &self.fragment_buffer_slots)
            .field("fragment_texture_slots", &self.fragment_texture_slots)
            .field("fragment_sampler_slots", &self.fragment_sampler_slots)
            .finish()
    }
}

fn collect_binding_slots(
    bindings: &objc2_foundation::NSArray<ProtocolObject<dyn MTLBinding>>,
    kind: MTLBindingType,
) -> Vec<u8> {
    let mut slots = Vec::new();
    for binding in bindings {
        if binding.r#type() == kind && binding.isUsed() {
            if let Ok(slot) = u8::try_from(binding.index()) {
                slots.push(slot);
            }
        }
    }
    slots.sort_unstable();
    slots.dedup();
    slots
}

impl NativeCompute {
    /// Compile MSL, resolve entry points, build an `MTLRenderPipelineState` with
    /// reflection, and cache it by full pipeline state identity.
    pub fn prepare_render_pipeline(
        &self,
        desc: &PreparedPipelineDesc,
    ) -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
        if !(1..=8).contains(&desc.color_formats.len()) {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "expected 1..=8 color attachments",
            ));
        }
        if !desc.attachments.is_empty() && desc.attachments.len() != desc.color_formats.len() {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "attachment blend state count must match color format count",
            ));
        }
        if desc.sample_count == 0
            || !self
                .device
                .supportsTextureSampleCount(desc.sample_count as usize)
        {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                format!("unsupported sample count {}", desc.sample_count),
            ));
        }
        let entries_ref = [desc.entries[0].as_str(), desc.entries[1].as_str()];
        validate_source(&desc.msl, &entries_ref)?;

        let key = PreparedPipelineKey {
            msl: desc.msl.clone(),
            entries: desc.entries.clone(),
            color_formats: desc.color_formats.clone(),
            depth_format: desc.depth_format,
            sample_count: desc.sample_count,
            attachments: if desc.attachments.is_empty() {
                vec![PreparedBlendAttachment::default(); desc.color_formats.len()]
            } else {
                desc.attachments.clone()
            },
        };

        {
            let cache = self
                .render_pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = cache.get(&key) {
                return Ok(std::sync::Arc::clone(hit));
            }
        }

        let prepared = autoreleasepool(|_| -> Result<PreparedRenderPipeline, MetalError> {
            let options = compile_options()?;
            let library = self.compile_library(&desc.msl, &options)?;
            let vertex = find_function(&library, &desc.entries[0])?;
            let fragment = find_function(&library, &desc.entries[1])?;
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&vertex));
            descriptor.setFragmentFunction(Some(&fragment));
            descriptor.setRasterSampleCount(desc.sample_count as usize);

            for (index, format) in desc.color_formats.iter().enumerate() {
                // SAFETY: color_formats.len() is validated to be in 1..=8.
                let attachment = unsafe {
                    descriptor
                        .colorAttachments()
                        .objectAtIndexedSubscript(index)
                };
                attachment.setPixelFormat(format.metal());
                let blend_cfg = key.attachments[index];
                attachment.setWriteMask(blend_cfg.write_mask.metal());
                attachment.setBlendingEnabled(blend_cfg.blend.is_some());
                if let Some(blend) = blend_cfg.blend {
                    attachment.setSourceRGBBlendFactor(blend.source_rgb.metal());
                    attachment.setDestinationRGBBlendFactor(blend.destination_rgb.metal());
                    attachment.setRgbBlendOperation(blend.rgb_operation.metal());
                    attachment.setSourceAlphaBlendFactor(blend.source_alpha.metal());
                    attachment.setDestinationAlphaBlendFactor(blend.destination_alpha.metal());
                    attachment.setAlphaBlendOperation(blend.alpha_operation.metal());
                }
            }

            if desc.depth_format != PreparedDepthFormat::None {
                descriptor.setDepthAttachmentPixelFormat(desc.depth_format.metal());
                if matches!(
                    desc.depth_format,
                    PreparedDepthFormat::Depth24UnormStencil8
                        | PreparedDepthFormat::Depth32FloatStencil8
                ) {
                    descriptor.setStencilAttachmentPixelFormat(desc.depth_format.metal());
                }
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
            verify_render_validation(&pipeline)?;

            let vertex_buffer_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Buffer);
            let fragment_buffer_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Buffer);
            let vertex_texture_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Texture);
            let vertex_sampler_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Sampler);
            let fragment_texture_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Texture);
            let fragment_sampler_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Sampler);

            Ok(PreparedRenderPipeline {
                pipeline,
                color_formats: desc.color_formats.clone(),
                depth_format: desc.depth_format,
                sample_count: desc.sample_count,
                vertex_buffer_slots,
                fragment_buffer_slots,
                vertex_texture_slots,
                vertex_sampler_slots,
                fragment_texture_slots,
                fragment_sampler_slots,
            })
        })?;

        let arc = std::sync::Arc::new(prepared);
        let mut cache = self
            .render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache
            .entry(key)
            .or_insert_with(|| std::sync::Arc::clone(&arc));
        Ok(std::sync::Arc::clone(entry))
    }

    /// Number of cached prepared render pipelines.
    #[must_use]
    pub fn prepared_pipeline_cache_len(&self) -> usize {
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Clear all cached prepared render pipelines.
    pub fn clear_prepared_pipeline_cache(&self) {
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Draw geometry into an RGBA8Unorm target using an already-prepared native pipeline.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        [width, height]: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        self.render_prepared_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            index_buffer,
            vertex_count,
            instance_count,
            [width, height],
            clear,
            initial_pixels,
            sampled,
            None,
            false,
            None,
            None,
        )
    }

    /// Checked draw path for translated V36 shaders; the fault word is
    /// owned by the renderer, not supplied by guest memory.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        fault_slot: u8,
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36 root ABI", "short or unaligned packet"));
        }
        let declared =
            u32::from_le_bytes(root.bytes[..4].try_into().expect("checked header")) as usize;
        let expected = declared.checked_add(19).map(|n| n & !3);
        if declared == 0 || expected != Some(root.bytes.len()) {
            return Err(MetalError::new(
                "V36 root ABI",
                "declared extent disagrees with actual Metal buffer",
            ));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            index_buffer,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial_pixels,
            None,
            Some(fault_slot),
            false,
            None,
            None,
        )
    }

    /// Return native format bytes (not normalized RGBA8). Checked V36 root
    /// and fault ABI is identical to the existing RGBA8 wrapper.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline_raw_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        fault_slot: u8,
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36.6 root ABI", "invalid packet"));
        }
        let declared = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if declared == 0 || declared.checked_add(19).map(|n| n & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V36.6 root ABI", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            index_buffer,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial_pixels,
            None,
            Some(fault_slot),
            true,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v368_render_depth_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        fault_slot: u8,
        depth: &crate::resources::PhoenixV16Msaa,
        state: DepthState,
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36.8 root", "bad packet"));
        }
        let n = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if n == 0 || n.checked_add(19).map(|v| v & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V36.8 root", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            indices,
            count,
            1,
            extent,
            clear,
            initial,
            None,
            Some(fault_slot),
            true,
            Some((depth, state)),
            None,
        )
    }

    /// Same checked shader ABI, with explicit D3D12 symmetric stencil state.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v371_render_stencil_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        fault_slot: u8,
        depth: &crate::resources::PhoenixV16Msaa,
        state: DepthState,
        stencil: [u32; 7],
        reference: u32,
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V37.1 root", "bad packet"));
        }
        let n = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if n == 0 || n.checked_add(19).map(|v| v & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V37.1 root", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            indices,
            count,
            1,
            extent,
            clear,
            initial,
            None,
            Some(fault_slot),
            true,
            Some((depth, state)),
            Some((stencil, reference)),
        )
    }
    fn phoenix_v371_depth_state(
        &self,
        state: DepthState,
        stencil: [u32; 7],
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, MetalError> {
        use objc2_metal::{MTLStencilDescriptor, MTLStencilOperation as O};
        if stencil[0] == 0 {
            return self.depth_state(state);
        }
        let err = || MetalError::new("V37.1 stencil", "invalid stencil state");
        if stencil[0] != 1 || stencil[1] > 255 || stencil[2] > 255 {
            return Err(err());
        }
        let op = |n| {
            Ok(match n {
                1 => O::Keep,
                2 => O::Zero,
                3 => O::Replace,
                4 => O::IncrementClamp,
                5 => O::DecrementClamp,
                6 => O::Invert,
                7 => O::IncrementWrap,
                8 => O::DecrementWrap,
                _ => return Err(err()),
            })
        };
        let compare = match stencil[6] {
            1 => DepthCompare::Never,
            2 => DepthCompare::Less,
            3 => DepthCompare::Equal,
            4 => DepthCompare::LessEqual,
            5 => DepthCompare::Greater,
            6 => DepthCompare::NotEqual,
            7 => DepthCompare::GreaterEqual,
            8 => DepthCompare::Always,
            _ => return Err(err()),
        };
        let face = MTLStencilDescriptor::new();
        face.setStencilCompareFunction(compare.metal());
        face.setStencilFailureOperation(op(stencil[3])?);
        face.setDepthFailureOperation(op(stencil[4])?);
        face.setDepthStencilPassOperation(op(stencil[5])?);
        face.setReadMask(stencil[1]);
        face.setWriteMask(stencil[2]);
        let d = MTLDepthStencilDescriptor::new();
        d.setDepthCompareFunction(state.compare.metal());
        d.setDepthWriteEnabled(state.write);
        d.setFrontFaceStencil(Some(&face));
        d.setBackFaceStencil(Some(&face));
        self.device
            .newDepthStencilStateWithDescriptor(&d)
            .ok_or_else(|| MetalError::new("V37.1 stencil", "native state creation failed"))
    }

    /// Draw independently authored, bounds-checked translated MSL with
    /// multiple sampled resources. The caller must prove buffer extents and
    /// texture initialization before calling. Returns native format bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_resource_bindings(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
    ) -> Result<Vec<u8>, MetalError> {
        self.render_prepared_bindings_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            indices,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial,
            textures,
            samplers,
            fault_slot,
            true,
            depth,
            stencil,
        )
    }

    // Preserve the original single-sampler API for existing callers.
    #[allow(clippy::too_many_arguments)]
    fn render_prepared_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
        fault_slot: Option<u8>,
        raw_format: bool,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
    ) -> Result<Vec<u8>, MetalError> {
        let mut textures = Vec::new();
        let mut samplers = Vec::new();
        if let Some((texture, sampler)) = sampled {
            // A legacy caller may supply a pair to a pipeline that uses only
            // one of the two objects. Do not bind unused objects.
            if prepared.fragment_texture_slots.contains(&0) {
                textures.push(MetalTextureBinding {
                    stage: MetalResourceStage::Fragment,
                    slot: 0,
                    texture,
                });
            }
            if prepared.fragment_sampler_slots.contains(&0) {
                samplers.push(MetalSamplerBinding {
                    stage: MetalResourceStage::Fragment,
                    slot: 0,
                    sampler,
                });
            }
        }
        self.render_prepared_bindings_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            indices,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial,
            &textures,
            &samplers,
            fault_slot,
            raw_format,
            depth,
            stencil,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_prepared_bindings_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        [width, height]: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        raw_format: bool,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil_state: Option<([u32; 7], u32)>,
    ) -> Result<Vec<u8>, MetalError> {
        validate_geometry_streams(vertex_buffers, constant_buffers)?;
        if let Some(slot) = fault_slot {
            if slot > MAX_GEOMETRY_SLOT
                || vertex_buffers
                    .iter()
                    .chain(constant_buffers)
                    .any(|s| s.slot == slot)
                || !prepared.vertex_buffer_slots.contains(&slot)
            {
                return Err(MetalError::new(
                    "V36 fault ABI",
                    "invalid reflected fault binding",
                ));
            }
        }
        if prepared.color_formats.len() != 1
            || ((depth.is_some()
                && prepared.depth_format != PreparedDepthFormat::Depth32FloatStencil8)
                || (depth.is_none() && prepared.depth_format != PreparedDepthFormat::None))
            || prepared.sample_count != 1
            || (!raw_format && prepared.color_formats[0] != PreparedRenderTargetFormat::Rgba8Unorm)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "unsupported attachment configuration",
            ));
        }
        let format = prepared.color_formats[0];
        let bpp = format.phoenix_v366_bpp();
        if instance_count == 0 {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "instance_count must be nonzero",
            ));
        }
        if vertex_count == 0
            || vertex_count > MAX_GEOMETRY_VERTICES
            || !vertex_count.is_multiple_of(3)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "expected a nonzero triangle-list vertex count",
            ));
        }
        let limit = if fault_slot.is_some() || raw_format {
            4096usize * 4096
        } else {
            MAX_PIXELS
        }; // PHOENIX_V44_EXPLICIT_NATIVE
        let pixels = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= limit && width <= 4096 && height <= 4096)
            .ok_or_else(|| MetalError::new("render bounds", "unsupported render target extent"))?;
        if let Some(existing) = initial_pixels
            && existing.len() != pixels * bpp
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "initial_pixels length does not match viewport",
            ));
        }

        for &slot in &prepared.vertex_buffer_slots {
            let bound = vertex_buffers.iter().any(|s| s.slot == slot)
                || constant_buffers.iter().any(|s| s.slot == slot);
            if !bound && fault_slot != Some(slot) {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required vertex buffer binding at slot {slot}"),
                ));
            }
        }
        for &slot in &prepared.fragment_buffer_slots {
            let bound = constant_buffers.iter().any(|s| s.slot == slot);
            if !bound && fault_slot != Some(slot) {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required fragment constant buffer binding at slot {slot}"),
                ));
            }
        }
        for (stage, ts, ss) in [
            (
                MetalResourceStage::Vertex,
                &prepared.vertex_texture_slots,
                &prepared.vertex_sampler_slots,
            ),
            (
                MetalResourceStage::Fragment,
                &prepared.fragment_texture_slots,
                &prepared.fragment_sampler_slots,
            ),
        ] {
            phoenix_v374_slots(
                textures.iter().filter(|b| b.stage == stage).map(|b| b.slot),
                ts,
                "textures",
            )?;
            phoenix_v374_slots(
                samplers.iter().filter(|b| b.stage == stage).map(|b| b.slot),
                ss,
                "samplers",
            )?;
        }
        if stencil_state.is_some() && depth.is_none() {
            return Err(MetalError::new(
                "multi-resource binding",
                "stencil requires depth/stencil attachment",
            ));
        }

        autoreleasepool(|_| {
            // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and RGBA8Unorm is renderable.
            let texture_descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format.metal(),
                    width,
                    height,
                    false,
                )
            };
            texture_descriptor.setStorageMode(MTLStorageMode::Shared);
            texture_descriptor.setUsage(MTLTextureUsage::RenderTarget);
            let texture = self
                .device
                .newTextureWithDescriptor(&texture_descriptor)
                .ok_or_else(|| {
                    MetalError::new(
                        "newTextureWithDescriptor",
                        "render target allocation failed",
                    )
                })?;

            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let [red, green, blue, alpha] = clear.map(|value| f64::from(value) / 255.0);
            // SAFETY: Slot 0 is always present on MTLRenderPassDescriptor.
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&texture));
            if let Some(existing) = initial_pixels {
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                };
                // SAFETY: existing has length width * height * 4 and texture is RGBA8Unorm Shared.
                unsafe {
                    texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        NonNull::new(existing.as_ptr().cast_mut().cast()).expect("non-null pixels"),
                        width * bpp,
                    );
                }
                color.setLoadAction(MTLLoadAction::Load);
            } else {
                color.setLoadAction(MTLLoadAction::Clear);
                color.setClearColor(MTLClearColor {
                    red,
                    green,
                    blue,
                    alpha,
                });
            }
            color.setStoreAction(MTLStoreAction::Store);
            let zstate = if let Some((token, state)) = depth {
                let tex = token.phoenix_v368_depth_texture()?;
                if tex.width() != width || tex.height() != height {
                    return Err(MetalError::new("V36.8 DSV", "extent mismatch"));
                }
                let z = pass.depthAttachment();
                z.setTexture(Some(tex));
                z.setLoadAction(MTLLoadAction::Load);
                z.setStoreAction(MTLStoreAction::Store);
                let stencil = pass.stencilAttachment();
                stencil.setTexture(Some(tex));
                stencil.setLoadAction(MTLLoadAction::Load);
                stencil.setStoreAction(MTLStoreAction::Store);
                Some(if let Some((stencil, _)) = stencil_state {
                    self.phoenix_v371_depth_state(state, stencil)?
                } else {
                    self.depth_state(state)?
                })
            } else {
                None
            };

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&prepared.pipeline);
            if let Some(z) = zstate.as_ref() {
                encoder.setDepthStencilState(Some(z));
                if let Some((_, reference)) = stencil_state {
                    encoder.setStencilReferenceValue(reference & 255);
                }
            }
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });

            let fault_buffer = if let Some(slot) = fault_slot {
                let buffer = self.new_buffer(&[0u32])?;
                // SAFETY: slot is validated and storage is retained through completion.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, usize::from(slot));
                    encoder.setFragmentBuffer_offset_atIndex(Some(&buffer), 0, usize::from(slot));
                }
                Some(buffer)
            } else {
                None
            };
            let mut retained_buffers = Vec::new();
            for stream in vertex_buffers {
                let buffer = self.new_stream_buffer(stream.bytes)?;
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                retained_buffers.push(buffer);
            }
            for stream in constant_buffers {
                let buffer = self.new_stream_buffer(stream.bytes)?;
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setFragmentBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                retained_buffers.push(buffer);
            }
            // SAFETY: every binding matches a unique reflected slot. The
            // caller retains texture and sampler objects through completion.
            unsafe {
                for b in textures {
                    match b.stage {
                        MetalResourceStage::Vertex => encoder
                            .setVertexTexture_atIndex(Some(b.texture.raw()), usize::from(b.slot)),
                        MetalResourceStage::Fragment => encoder
                            .setFragmentTexture_atIndex(Some(b.texture.raw()), usize::from(b.slot)),
                    }
                }
                for b in samplers {
                    match b.stage {
                        MetalResourceStage::Vertex => encoder.setVertexSamplerState_atIndex(
                            Some(b.sampler.raw()),
                            usize::from(b.slot),
                        ),
                        MetalResourceStage::Fragment => encoder.setFragmentSamplerState_atIndex(
                            Some(b.sampler.raw()),
                            usize::from(b.slot),
                        ),
                    }
                }
            }

            if let Some((indices, index_count)) = index_buffer {
                if index_count == 0
                    || !index_count.is_multiple_of(3)
                    || indices.len() < index_count as usize
                {
                    return Err(MetalError::new(
                        "render_with_prepared_pipeline",
                        "invalid index buffer count",
                    ));
                }
                let ib = self.new_buffer(&indices[..index_count as usize])?;
                // SAFETY: index buffer is validated to hold at least index_count u32 indices.
                unsafe {
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount(
                        MTLPrimitiveType::Triangle,
                        index_count as usize,
                        MTLIndexType::UInt32,
                        &ib,
                        0,
                        instance_count as usize,
                    );
                }
                retained_buffers.push(ib);
            } else {
                // SAFETY: vertex_count is a nonzero multiple of 3 and instance_count > 0.
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        vertex_count as usize,
                        instance_count as usize,
                    );
                }
            }
            encoder.endEncoding();
            complete_command(&command)?;
            if let Some(buffer) = fault_buffer {
                // SAFETY: the renderer allocated one shared u32, initialized it,
                // and waited for the command buffer to complete before reading.
                let status = unsafe { buffer.contents().cast::<u32>().as_ptr().read() };
                if status != 0 {
                    return Err(MetalError::new(
                        "V36 shader execution",
                        format!("translated graphics fault bits {status:#x}"),
                    ));
                }
            }
            drop(retained_buffers);

            let mut out = vec![0u8; pixels * bpp];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            // SAFETY: out has length width * height * 4 and texture is RGBA8Unorm Shared.
            unsafe {
                texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::new(out.as_mut_ptr().cast()).expect("non-null pixel buffer"),
                    width * bpp,
                    region,
                    0,
                );
            }
            Ok(out)
        })
    }
}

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
            let depth = self.new_target(
                depth_format.metal(),
                w,
                h,
                MTLStorageMode::Private,
                MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
            )?;
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            attachment.setTexture(Some(&color));
            attachment.setLoadAction(MTLLoadAction::Clear);
            attachment.setStoreAction(MTLStoreAction::Store);
            let [red, green, blue, alpha] = clear_color.map(f64::from);
            attachment.setClearColor(MTLClearColor {
                red,
                green,
                blue,
                alpha,
            });
            let z = pass.depthAttachment();
            z.setTexture(Some(&depth));
            z.setLoadAction(MTLLoadAction::Clear);
            z.setClearDepth(f64::from(clear_depth));
            z.setStoreAction(MTLStoreAction::Store);
            if depth_format == PreparedDepthFormat::Depth32FloatStencil8 {
                let stencil = pass.stencilAttachment();
                stencil.setTexture(Some(&depth));
                stencil.setLoadAction(MTLLoadAction::Clear);
                stencil.setClearStencil(0);
                stencil.setStoreAction(MTLStoreAction::Store);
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
