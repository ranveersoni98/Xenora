// SPDX-License-Identifier: GPL-3.0-or-later

//! Command validation, planning and execution.
//!
//! A command is checked when it is recorded for everything that cannot change
//! before execution. Executing a list first plans it against copies of the
//! resource states and default-buffer contents, so that a failing list
//! changes nothing, then submits the plan to the backend.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use xenora_frame::{
    BufferSlice, Draw, Elements, FrameBackend, MAX_DRAW_ELEMENTS, MAX_PASS_DRAWS,
    MAX_VERTEX_STRIDE, MIN_VERTEX_STRIDE, Op, Program, Readback, Region, SamplerDesc,
    TextureBinding, TextureDesc, VertexStream, validate_op,
};

use super::{
    Command, ExecutionStats, Footprint, FrameError, FrameState, HeapType, Storage,
    TEXTURE_PITCH_ALIGNMENT, TEXTURE_PLACEMENT_ALIGNMENT, View,
};
use crate::graphics::{GraphicsContext, GraphicsHandle, IndexFormat, ResourceStates};
use crate::memory::GuestMemory;

/// Longest a synchronous execution waits for its backend.
const SYNCHRONOUS_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes one plan may snapshot from guest memory.
const MAX_PLAN_BYTES: usize = 256 << 20;

const WRITE_STATES: u32 = ResourceStates::RENDER_TARGET.0 | ResourceStates::COPY_DEST.0;
const BUFFER_READ_STATES: u32 = ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0
    | ResourceStates::INDEX_BUFFER.0
    | ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
    | ResourceStates::COPY_SOURCE.0;
const TEXTURE_READ_STATES: u32 = ResourceStates::COPY_SOURCE.0
    | ResourceStates::PIXEL_SHADER_RESOURCE.0
    | ResourceStates::NON_PIXEL_SHADER_RESOURCE.0;

/// Whether `state` is COMMON, one write state or a set of read states that a
/// resource with the given usage accepts.
fn valid_state(state: ResourceStates, reads: u32, writes: u32) -> bool {
    let bits = state.0;
    bits == 0
        || (bits & !reads == 0)
        || (bits.is_power_of_two() && bits & writes & WRITE_STATES != 0)
}

fn valid_buffer_state(state: ResourceStates) -> bool {
    valid_state(state, BUFFER_READ_STATES, ResourceStates::COPY_DEST.0)
}

/// Check the state a texture is created in or moved to.
pub(super) fn check_texture_state(
    desc: TextureDesc,
    state: ResourceStates,
) -> Result<(), FrameError> {
    let mut writes = ResourceStates::COPY_DEST.0;
    if desc.render_target {
        writes |= ResourceStates::RENDER_TARGET.0;
    }
    if valid_state(state, TEXTURE_READ_STATES, writes) {
        Ok(())
    } else {
        Err(FrameError::Invalid("texture state"))
    }
}

fn span(offset: u64, len: u64, limit: u64) -> bool {
    offset.checked_add(len).is_some_and(|end| end <= limit)
}

/// Bytes a footprint of `region` spans in its buffer: full rows at the pitch
/// and a last row of texels only.
fn footprint_span(desc: TextureDesc, footprint: Footprint, region: Region) -> u64 {
    let row = u64::from(region.width) * desc.format.bytes_per_texel() as u64;
    u64::from(footprint.row_pitch) * u64::from(region.height - 1) + row
}

/// The whole level a footprint names.
fn footprint_level(state: &FrameState, footprint: Footprint) -> Result<Region, FrameError> {
    let (_, desc) = state.texture(footprint.texture)?;
    if footprint.level >= desc.mip_levels {
        return Err(FrameError::Invalid("mip level"));
    }
    Ok(Region::whole(&desc, footprint.level))
}

fn check_footprint(
    state: &FrameState,
    footprint: Footprint,
    region: Region,
) -> Result<(), FrameError> {
    let (_, desc) = state.texture(footprint.texture)?;
    let buffer = state.buffer(footprint.buffer)?;
    if !region.fits(&desc) {
        return Err(FrameError::Invalid("texture region"));
    }
    let row = u64::from(region.width) * desc.format.bytes_per_texel() as u64;
    if !footprint.offset.is_multiple_of(TEXTURE_PLACEMENT_ALIGNMENT)
        || !footprint.row_pitch.is_multiple_of(TEXTURE_PITCH_ALIGNMENT)
        || u64::from(footprint.row_pitch) < row
    {
        return Err(FrameError::Invalid("texture footprint alignment"));
    }
    if !span(
        footprint.offset,
        footprint_span(desc, footprint, region),
        buffer.len,
    ) {
        return Err(FrameError::Invalid("texture footprint range"));
    }
    Ok(())
}

/// The region a partial copy names.
fn copy_region(footprint: Footprint, x: u32, y: u32, width: u32, height: u32) -> Region {
    Region {
        level: footprint.level,
        x,
        y,
        width,
        height,
    }
}

/// Check a command as it is recorded into a list of `device`.
pub(super) fn check_recorded(
    state: &FrameState,
    device: GraphicsHandle,
    command: &Command,
) -> Result<(), FrameError> {
    for resource in command.resources().into_iter().flatten() {
        if state.resource(resource)?.device != device {
            return Err(FrameError::Invalid("resource of another device"));
        }
    }
    match *command {
        Command::Barrier {
            resource,
            before,
            after,
        } => {
            let entry = state.resource(resource)?;
            if entry.heap != HeapType::Default {
                return Err(FrameError::Invalid("upload and readback states are fixed"));
            }
            if before == after {
                return Err(FrameError::Invalid("barrier without a transition"));
            }
            for value in [before, after] {
                match entry.storage {
                    Storage::Texture(desc) => check_texture_state(desc, value)?,
                    _ if valid_buffer_state(value) => {}
                    _ => return Err(FrameError::Invalid("buffer state")),
                }
            }
        }
        Command::CopyBufferRegion {
            dst,
            dst_offset,
            src,
            src_offset,
            len,
        } => {
            let to = state.buffer(dst)?;
            let from = state.buffer(src)?;
            if dst == src || to.heap == HeapType::Upload || from.heap == HeapType::Readback {
                return Err(FrameError::Invalid("buffer copy direction"));
            }
            if len == 0 || !span(dst_offset, len, to.len) || !span(src_offset, len, from.len) {
                return Err(FrameError::Invalid("buffer copy range"));
            }
        }
        Command::CopyBufferToTexture(footprint) => {
            check_footprint(state, footprint, footprint_level(state, footprint)?)?;
            if state.buffer(footprint.buffer)?.heap == HeapType::Readback {
                return Err(FrameError::Invalid("texture upload from a readback buffer"));
            }
        }
        Command::CopyBufferToTextureRegion {
            footprint,
            x,
            y,
            width,
            height,
        } => {
            check_footprint(
                state,
                footprint,
                copy_region(footprint, x, y, width, height),
            )?;
            if state.buffer(footprint.buffer)?.heap == HeapType::Readback {
                return Err(FrameError::Invalid("texture upload from a readback buffer"));
            }
        }
        Command::CopyTextureToBuffer(footprint) => {
            check_footprint(state, footprint, footprint_level(state, footprint)?)?;
            if state.buffer(footprint.buffer)?.heap != HeapType::Readback {
                return Err(FrameError::Invalid("texture copies read back only"));
            }
        }
        Command::SetRenderTarget { target } | Command::ClearRenderTarget { target, .. } => {
            let (_, desc) = state.texture(target)?;
            if !desc.render_target {
                return Err(FrameError::Invalid("texture is not a render target"));
            }
            if let Command::ClearRenderTarget { color, .. } = command
                && color.iter().any(|value| !value.is_finite())
            {
                return Err(FrameError::Invalid("clear colour"));
            }
        }
        Command::SetViewport(viewport) => viewport.validate()?,
        Command::SetScissor(rect) => {
            if rect.right < rect.left || rect.bottom < rect.top {
                return Err(FrameError::Invalid("scissor rectangle"));
            }
        }
        Command::SetPipeline(pipeline) => {
            let entry = state
                .pipelines
                .get(&pipeline)
                .ok_or(FrameError::InvalidHandle("pipeline state"))?;
            if entry.device != device {
                return Err(FrameError::Invalid("pipeline of another device"));
            }
        }
        Command::SetDescriptorHeaps { views, samplers } => {
            let bound = [
                Some((views, super::ViewHeapType::CbvSrvUav)),
                samplers.map(|heap| (heap, super::ViewHeapType::Sampler)),
            ];
            for (handle, kind) in bound.into_iter().flatten() {
                let heap = state.heap(handle)?;
                if heap.device != device || heap.kind != kind {
                    return Err(FrameError::Invalid("shader-visible heap"));
                }
            }
        }
        Command::SetShaderResource { register, .. } | Command::SetSampler { register, .. } => {
            if register != 0 {
                return Err(FrameError::Invalid("shader register"));
            }
        }
        Command::SetConstantBuffer { parameter, .. } => {
            if parameter > 1 {
                return Err(FrameError::Invalid("root parameter"));
            }
        }
        Command::SetVertexBuffer {
            resource,
            offset,
            len,
            stride,
        } => {
            if !(MIN_VERTEX_STRIDE..=MAX_VERTEX_STRIDE).contains(&stride)
                || !stride.is_multiple_of(4)
                || !offset.is_multiple_of(4)
                || len == 0
                || !span(offset, len, state.buffer(resource)?.len)
            {
                return Err(FrameError::Invalid("vertex buffer view"));
            }
        }
        Command::SetIndexBuffer {
            resource,
            offset,
            len,
            format,
        } => {
            let size = format.size() as u64;
            if !offset.is_multiple_of(size)
                || len == 0
                || !len.is_multiple_of(size)
                || !span(offset, len, state.buffer(resource)?.len)
            {
                return Err(FrameError::Invalid("index buffer view"));
            }
        }
        Command::Draw {
            vertex_count: count,
            instance_count,
            start_instance,
            ..
        }
        | Command::DrawIndexed {
            index_count: count,
            instance_count,
            start_instance,
            ..
        } => {
            if count > MAX_DRAW_ELEMENTS {
                return Err(FrameError::Invalid("elements in a draw"));
            }
            if instance_count > 1 || start_instance != 0 {
                return Err(FrameError::Invalid("instanced draws"));
            }
        }
    }
    Ok(())
}

/// A deferred write into a readback buffer, applied after execution.
enum GuestWrite {
    Bytes {
        address: u64,
        bytes: Vec<u8>,
    },
    Texture {
        result: usize,
        address: u64,
        row_pitch: u64,
        row_bytes: usize,
    },
}

/// The effect of one command list, not yet applied.
struct Plan {
    ops: Vec<Op>,
    states: HashMap<GraphicsHandle, ResourceStates>,
    buffers: HashMap<GraphicsHandle, (Arc<Vec<u8>>, u64)>,
    writes: Vec<GuestWrite>,
    stats: ExecutionStats,
}

/// Bindings in force while a list is planned.
#[derive(Default)]
struct Bindings {
    target: Option<GraphicsHandle>,
    viewport: Option<xenora_frame::Viewport>,
    scissor: Option<xenora_frame::Scissor>,
    pipeline: Option<GraphicsHandle>,
    heap: Option<GraphicsHandle>,
    sampler_heap: Option<GraphicsHandle>,
    constants: [Option<u32>; 2],
    texture: Option<u32>,
    sampler: Option<u32>,
    vertices: Option<(GraphicsHandle, u64, u64, u32)>,
    indices: Option<(GraphicsHandle, u64, u64, IndexFormat)>,
}

struct Planner<'a> {
    state: &'a FrameState,
    memory: &'a GuestMemory,
    version: u64,
    snapshot_bytes: usize,
    results: usize,
    plan: Plan,
}

impl Planner<'_> {
    fn resource_state(&self, handle: GraphicsHandle) -> Result<ResourceStates, FrameError> {
        match self.plan.states.get(&handle) {
            Some(&state) => Ok(state),
            None => Ok(self.state.resource(handle)?.state),
        }
    }

    /// Require a read state: the resource may be in a set of read states that
    /// includes `flag`.
    fn require_read(&self, handle: GraphicsHandle, flag: ResourceStates) -> Result<(), FrameError> {
        let state = self.resource_state(handle)?;
        if state.0 & flag.0 != 0 && state.0 & WRITE_STATES == 0 {
            Ok(())
        } else {
            Err(FrameError::Invalid("resource is not in the read state"))
        }
    }

    fn require_write(
        &self,
        handle: GraphicsHandle,
        flag: ResourceStates,
    ) -> Result<(), FrameError> {
        if self.resource_state(handle)? == flag {
            Ok(())
        } else {
            Err(FrameError::Invalid("resource is not in the write state"))
        }
    }

    /// An immutable view of a buffer range as it stands at this command.
    fn buffer_range(
        &mut self,
        handle: GraphicsHandle,
        offset: u64,
        len: u64,
    ) -> Result<BufferSlice, FrameError> {
        let resource = self.state.buffer(handle)?;
        if !span(offset, len, resource.len) {
            return Err(FrameError::Invalid("buffer range"));
        }
        let (offset, len) = (offset as usize, len as usize);
        match &resource.storage {
            Storage::Private { bytes, version } => {
                let (bytes, version) = self
                    .plan
                    .buffers
                    .get(&handle)
                    .map_or((bytes, *version), |(bytes, version)| (bytes, *version));
                Ok(BufferSlice {
                    cache_key: Some((handle.to_u64(), version)),
                    bytes: Arc::clone(bytes),
                    offset,
                    len,
                })
            }
            Storage::Mapped { address, .. } => {
                self.snapshot_bytes = self.snapshot_bytes.saturating_add(len);
                if self.snapshot_bytes > MAX_PLAN_BYTES {
                    return Err(FrameError::OutOfMemory("upload bytes of one submission"));
                }
                let mut bytes = vec![0; len];
                self.memory
                    .read_bytes(address + offset as u64, &mut bytes)?;
                self.plan.stats.bytes_uploaded += len as u64;
                Ok(BufferSlice::snapshot(bytes))
            }
            Storage::Texture(_) => Err(FrameError::Invalid("resource is not a buffer")),
        }
    }

    /// The guest address of a range of a readback buffer, checked writable.
    fn readback_address(
        &self,
        handle: GraphicsHandle,
        offset: u64,
        len: usize,
    ) -> Result<u64, FrameError> {
        match self.state.buffer(handle)?.storage {
            Storage::Mapped { address, .. } => {
                let start = address + offset;
                self.memory.check_write(start, len)?;
                Ok(start)
            }
            _ => Err(FrameError::Invalid("not a readback buffer")),
        }
    }

    fn validate(&self, op: &Op) -> Result<(), FrameError> {
        validate_op(op, |id| {
            self.state
                .texture(GraphicsHandle::from_u64(id))
                .ok()
                .map(|(_, desc)| desc)
        })?;
        Ok(())
    }

    fn push(&mut self, op: Op) -> Result<(), FrameError> {
        self.validate(&op)?;
        self.plan.ops.push(op);
        Ok(())
    }

    /// Append a draw; consecutive draws into one target share a pass.
    fn push_draw(&mut self, target: u64, draw: Draw) -> Result<(), FrameError> {
        let single = Op::RenderPass {
            color: target,
            draws: vec![draw],
        };
        self.validate(&single)?;
        self.plan.stats.draws += 1;
        if let Some(Op::RenderPass { color, draws }) = self.plan.ops.last_mut()
            && *color == target
            && draws.len() < MAX_PASS_DRAWS
            && let Op::RenderPass {
                draws: mut next, ..
            } = single
        {
            draws.append(&mut next);
            return Ok(());
        }
        self.plan.stats.passes += 1;
        self.plan.ops.push(single);
        Ok(())
    }

    fn copy_buffer(
        &mut self,
        dst: GraphicsHandle,
        dst_offset: u64,
        src: GraphicsHandle,
        src_offset: u64,
        len: u64,
    ) -> Result<(), FrameError> {
        self.require_read(src, ResourceStates::COPY_SOURCE)?;
        self.require_write(dst, ResourceStates::COPY_DEST)?;
        let source = self.buffer_range(src, src_offset, len)?;
        let source = source.as_slice().to_vec();
        match &self.state.buffer(dst)?.storage {
            Storage::Private { bytes, version } => {
                self.version += 1;
                let next = self.version;
                let entry = self
                    .plan
                    .buffers
                    .entry(dst)
                    .or_insert_with(|| (Arc::clone(bytes), *version));
                let start = dst_offset as usize;
                Arc::make_mut(&mut entry.0)[start..start + source.len()].copy_from_slice(&source);
                entry.1 = next;
            }
            _ => {
                let address = self.readback_address(dst, dst_offset, source.len())?;
                self.plan.writes.push(GuestWrite::Bytes {
                    address,
                    bytes: source,
                });
            }
        }
        Ok(())
    }

    fn upload_texture(&mut self, footprint: Footprint, region: Region) -> Result<(), FrameError> {
        self.require_write(footprint.texture, ResourceStates::COPY_DEST)?;
        self.require_read(footprint.buffer, ResourceStates::COPY_SOURCE)?;
        let (_, desc) = self.state.texture(footprint.texture)?;
        if !region.fits(&desc) {
            return Err(FrameError::Invalid("texture region"));
        }
        let row = region.width as usize * desc.format.bytes_per_texel();
        let pitch = footprint.row_pitch as usize;
        let total = footprint_span(desc, footprint, region);
        let source = self.buffer_range(footprint.buffer, footprint.offset, total)?;
        let mut tight = Vec::with_capacity(row * region.height as usize);
        for y in 0..region.height as usize {
            tight.extend_from_slice(&source.as_slice()[y * pitch..y * pitch + row]);
        }
        self.push(Op::UploadTexture {
            id: footprint.texture.to_u64(),
            region,
            bytes: Arc::new(tight),
        })
    }

    fn read_texture(&mut self, footprint: Footprint) -> Result<(), FrameError> {
        self.require_read(footprint.texture, ResourceStates::COPY_SOURCE)?;
        let region = footprint_level(self.state, footprint)?;
        let (_, desc) = self.state.texture(footprint.texture)?;
        let row = desc.row_bytes(footprint.level);
        let pitch = u64::from(footprint.row_pitch);
        let total = footprint_span(desc, footprint, region) as usize;
        let address = self.readback_address(footprint.buffer, footprint.offset, total)?;
        self.push(Op::ReadTexture {
            id: footprint.texture.to_u64(),
            level: footprint.level,
        })?;
        self.plan.writes.push(GuestWrite::Texture {
            result: self.results,
            address,
            row_pitch: pitch,
            row_bytes: row,
        });
        self.results += 1;
        Ok(())
    }

    /// The texture and sampler of a sampling program, from the bound heaps.
    fn sampled(
        &mut self,
        bindings: &Bindings,
    ) -> Result<(TextureBinding, SamplerDesc), FrameError> {
        let views = bindings
            .heap
            .ok_or(FrameError::Invalid("no descriptor heap is bound"))?;
        let samplers = bindings
            .sampler_heap
            .ok_or(FrameError::Invalid("no sampler heap is bound"))?;
        let texture = bindings
            .texture
            .ok_or(FrameError::Invalid("no shader resource is bound"))?;
        let sampler = bindings
            .sampler
            .ok_or(FrameError::Invalid("no sampler is bound"))?;
        let View::ShaderResource {
            resource,
            first_level,
            levels,
        } = self.state.view(views, texture)?
        else {
            return Err(FrameError::Invalid("not a shader resource view"));
        };
        let View::Sampler(sampler) = self.state.view(samplers, sampler)? else {
            return Err(FrameError::Invalid("not a sampler"));
        };
        self.require_read(resource, ResourceStates::PIXEL_SHADER_RESOURCE)?;
        Ok((
            TextureBinding {
                id: resource.to_u64(),
                first_level,
                levels,
            },
            sampler,
        ))
    }

    fn constants(
        &mut self,
        bindings: &Bindings,
        parameter: usize,
    ) -> Result<BufferSlice, FrameError> {
        let heap = bindings
            .heap
            .ok_or(FrameError::Invalid("no descriptor heap is bound"))?;
        let slot = bindings.constants[parameter]
            .ok_or(FrameError::Invalid("a constant buffer is not bound"))?;
        match self.state.view(heap, slot)? {
            View::Constant {
                resource,
                offset,
                len,
            } => {
                self.require_read(resource, ResourceStates::VERTEX_AND_CONSTANT_BUFFER)?;
                self.buffer_range(resource, offset, u64::from(len))
            }
            _ => Err(FrameError::Invalid("not a constant buffer view")),
        }
    }

    fn elements(
        &mut self,
        bindings: &Bindings,
        command: &Command,
    ) -> Result<(Elements, u32), FrameError> {
        match *command {
            Command::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                ..
            } => Ok((
                Elements::Range {
                    first: start_vertex,
                    count: vertex_count,
                },
                instance_count,
            )),
            Command::DrawIndexed {
                index_count,
                instance_count,
                start_index,
                base_vertex,
                ..
            } => {
                let (resource, offset, len, format) = bindings
                    .indices
                    .ok_or(FrameError::Invalid("no index buffer is bound"))?;
                self.require_read(resource, ResourceStates::INDEX_BUFFER)?;
                let size = format.size() as u64;
                let start = u64::from(start_index) * size;
                let bytes = u64::from(index_count) * size;
                if !span(start, bytes, len) {
                    return Err(FrameError::Invalid("indices outside the index buffer view"));
                }
                let slice = self.buffer_range(resource, offset + start, bytes)?;
                let indices = match format {
                    IndexFormat::R16Uint => slice
                        .as_slice()
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u32::from(u16::from_le_bytes(*pair)))
                        .collect(),
                    IndexFormat::R32Uint => slice
                        .as_slice()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|four| u32::from_le_bytes(*four))
                        .collect(),
                };
                Ok((
                    Elements::Indexed {
                        indices: Arc::new(indices),
                        base_vertex,
                    },
                    instance_count,
                ))
            }
            _ => Err(FrameError::Invalid("not a draw")),
        }
    }

    fn draw(&mut self, bindings: &Bindings, command: &Command) -> Result<(), FrameError> {
        let (elements, instances) = self.elements(bindings, command)?;
        // Fewer than one triangle, or no instance, draws nothing.
        if elements.count() < 3 || instances == 0 {
            return Ok(());
        }
        let target = bindings
            .target
            .ok_or(FrameError::Invalid("no render target is bound"))?;
        self.require_write(target, ResourceStates::RENDER_TARGET)?;
        let viewport = bindings
            .viewport
            .ok_or(FrameError::Invalid("no viewport is set"))?;
        let pipeline = bindings
            .pipeline
            .and_then(|handle| self.state.pipelines.get(&handle))
            .ok_or(FrameError::Invalid("no pipeline state is set"))?
            .desc;
        let (resource, offset, len, stride) = bindings
            .vertices
            .ok_or(FrameError::Invalid("no vertex buffer is bound"))?;
        self.require_read(resource, ResourceStates::VERTEX_AND_CONSTANT_BUFFER)?;
        let vertices = VertexStream {
            data: self.buffer_range(resource, offset, len)?,
            stride,
        };
        let (texture, sampler) = match pipeline.program {
            Program::Color => (None, None),
            Program::Textured => {
                let (texture, sampler) = self.sampled(bindings)?;
                (Some(texture), Some(sampler))
            }
        };
        let draw = Draw {
            pipeline,
            viewport,
            scissor: bindings.scissor,
            vertices,
            elements,
            vertex_constants: self.constants(bindings, 0)?,
            pixel_constants: self.constants(bindings, 1)?,
            texture,
            sampler,
        };
        self.push_draw(target.to_u64(), draw)
    }

    fn command(&mut self, bindings: &mut Bindings, command: &Command) -> Result<(), FrameError> {
        // Objects may have been destroyed after the command was recorded.
        for resource in command.resources().into_iter().flatten() {
            self.state.resource(resource)?;
        }
        match *command {
            Command::Barrier {
                resource,
                before,
                after,
            } => {
                if self.resource_state(resource)? != before {
                    return Err(FrameError::Invalid("barrier from another state"));
                }
                self.plan.states.insert(resource, after);
            }
            Command::CopyBufferRegion {
                dst,
                dst_offset,
                src,
                src_offset,
                len,
            } => self.copy_buffer(dst, dst_offset, src, src_offset, len)?,
            Command::CopyBufferToTexture(footprint) => {
                let region = footprint_level(self.state, footprint)?;
                self.upload_texture(footprint, region)?;
            }
            Command::CopyBufferToTextureRegion {
                footprint,
                x,
                y,
                width,
                height,
            } => self.upload_texture(footprint, copy_region(footprint, x, y, width, height))?,
            Command::CopyTextureToBuffer(footprint) => self.read_texture(footprint)?,
            Command::SetRenderTarget { target } => bindings.target = Some(target),
            Command::ClearRenderTarget { target, color } => {
                self.require_write(target, ResourceStates::RENDER_TARGET)?;
                self.push(Op::ClearColor {
                    id: target.to_u64(),
                    color,
                })?;
            }
            Command::SetViewport(viewport) => bindings.viewport = Some(viewport),
            Command::SetScissor(rect) => bindings.scissor = Some(rect),
            Command::SetPipeline(pipeline) => bindings.pipeline = Some(pipeline),
            Command::SetDescriptorHeaps { views, samplers } => {
                self.state.heap(views)?;
                if let Some(samplers) = samplers {
                    self.state.heap(samplers)?;
                }
                bindings.heap = Some(views);
                bindings.sampler_heap = samplers;
            }
            Command::SetShaderResource { slot, .. } => bindings.texture = Some(slot),
            Command::SetSampler { slot, .. } => bindings.sampler = Some(slot),
            Command::SetConstantBuffer { parameter, slot } => {
                bindings.constants[parameter as usize] = Some(slot);
            }
            Command::SetVertexBuffer {
                resource,
                offset,
                len,
                stride,
            } => bindings.vertices = Some((resource, offset, len, stride)),
            Command::SetIndexBuffer {
                resource,
                offset,
                len,
                format,
            } => bindings.indices = Some((resource, offset, len, format)),
            Command::Draw { .. } | Command::DrawIndexed { .. } => self.draw(bindings, command)?,
        }
        Ok(())
    }
}

/// Plan `commands`. The returned version counter must be kept even when
/// planning fails, so that no version names two contents.
fn plan(
    state: &FrameState,
    commands: &[Command],
    memory: &GuestMemory,
) -> (Result<Plan, FrameError>, u64) {
    let mut planner = Planner {
        state,
        memory,
        version: state.version,
        snapshot_bytes: 0,
        results: 0,
        plan: Plan {
            ops: Vec::new(),
            states: HashMap::new(),
            buffers: HashMap::new(),
            writes: Vec::new(),
            stats: ExecutionStats::default(),
        },
    };
    let mut bindings = Bindings::default();
    let result = commands
        .iter()
        .try_for_each(|command| planner.command(&mut bindings, command));
    let version = planner.version;
    (result.map(|()| planner.plan), version)
}

fn apply_writes(
    writes: Vec<GuestWrite>,
    results: &[Readback],
    memory: &mut GuestMemory,
) -> Result<u64, FrameError> {
    let mut written = 0u64;
    for write in writes {
        match write {
            GuestWrite::Bytes { address, bytes } => {
                memory.write_bytes(address, &bytes)?;
                written += bytes.len() as u64;
            }
            GuestWrite::Texture {
                result,
                address,
                row_pitch,
                row_bytes,
            } => {
                let texels: &[u8] = (**results
                    .get(result)
                    .ok_or_else(|| FrameError::Backend("a readback is missing".into()))?)
                .as_ref();
                if texels.is_empty() || !texels.len().is_multiple_of(row_bytes) {
                    return Err(FrameError::Backend("a readback has the wrong size".into()));
                }
                for (row, bytes) in texels.chunks_exact(row_bytes).enumerate() {
                    memory.write_bytes(address + row as u64 * row_pitch, bytes)?;
                }
                written += texels.len() as u64;
            }
        }
    }
    Ok(written)
}

fn commit(
    state: &mut FrameState,
    states: HashMap<GraphicsHandle, ResourceStates>,
    buffers: HashMap<GraphicsHandle, (Arc<Vec<u8>>, u64)>,
) {
    for (handle, after) in states {
        if let Some(resource) = state.resources.get_mut(&handle) {
            resource.state = after;
        }
    }
    for (handle, (bytes, version)) in buffers {
        if let Some(resource) = state.resources.get_mut(&handle) {
            resource.storage = Storage::Private { bytes, version };
        }
    }
}

fn submit(backend: &mut Box<dyn FrameBackend>, ops: &[Op]) -> Result<Vec<Readback>, FrameError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let mut submission = backend.submit(ops)?;
    submission
        .wait(SYNCHRONOUS_TIMEOUT)?
        .ok_or_else(|| FrameError::Backend("the submission did not complete".into()))
}

impl GraphicsContext {
    /// `ExecuteCommandLists` with one closed list: render, apply the copies
    /// and write the readback buffers before returning.
    ///
    /// # Errors
    ///
    /// Returns an error if the list does not validate, in which case nothing
    /// changes, or if the backend fails.
    pub fn frame_execute(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &mut GuestMemory,
    ) -> Result<(), FrameError> {
        self.check_frame_backend()?;
        let device = self
            .queues
            .get(&queue)
            .ok_or(FrameError::InvalidHandle("command queue"))?
            .device;
        let entry = self
            .frame
            .lists
            .get(&list)
            .ok_or(FrameError::InvalidHandle("command list"))?;
        if entry.recording {
            return Err(FrameError::Invalid("command list is recording"));
        }
        if entry.device != device {
            return Err(FrameError::Invalid("command list of another device"));
        }
        if entry.commands.is_empty() {
            return Err(FrameError::Invalid("empty command list"));
        }
        let (planned, version) = plan(&self.frame, &entry.commands, memory);
        self.frame.version = version;
        let plan = planned?;
        self.apply_queue_waits(queue, self.backend_id)?;
        let results = submit(&mut self.frame.backend, &plan.ops)?;
        commit(&mut self.frame, plan.states, plan.buffers);
        let written = apply_writes(plan.writes, &results, memory)?;
        let total = &mut self.frame.stats;
        total.submissions += 1;
        total.passes += plan.stats.passes;
        total.draws += plan.stats.draws;
        total.bytes_uploaded += plan.stats.bytes_uploaded;
        total.bytes_read_back += written;
        Ok(())
    }
}
