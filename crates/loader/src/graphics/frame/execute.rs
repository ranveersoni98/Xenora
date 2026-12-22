// SPDX-License-Identifier: GPL-3.0-or-later

//! Command validation, planning and execution.
//!
//! A command is checked when it is recorded for everything that cannot change
//! before execution. Executing a list first plans it against copies of the
//! resource states and default-buffer contents, so that a failing list
//! changes nothing, then submits the plan to the backend.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use xenora_frame::{
    BufferSlice, Draw, Elements, MAX_DRAW_ELEMENTS, MAX_DRAW_INSTANCES, MAX_PASS_DRAWS,
    MAX_VERTEX_STRIDE, MIN_VERTEX_STRIDE, Op, PipelineDesc, Program, Readback, Region, SamplerDesc,
    StencilMode, Submission, TextureBinding, TextureDesc, VertexStream, validate_op,
};

use super::{
    Command, ExecutionStats, Footprint, FrameError, FrameState, HeapType, MAX_FRAME_WAIT,
    MAX_PENDING_SUBMISSIONS, Storage, TEXTURE_PITCH_ALIGNMENT, TEXTURE_PLACEMENT_ALIGNMENT, View,
};
use crate::graphics::{
    FenceOperation, GraphicsContext, GraphicsHandle, IndexFormat, ResourceStates,
};
use crate::memory::GuestMemory;

/// Longest a synchronous execution waits for its backend.
const SYNCHRONOUS_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes one plan may snapshot from guest memory.
const MAX_PLAN_BYTES: usize = 256 << 20;

/// One-draw pass vectors allocated by the current thread while planning.
/// Consecutive draws merge into one pass, so the pass vector is reused; the
/// merged-draw test checks that this happens once, not once per draw.
#[cfg(test)]
thread_local! {
    static DRAW_PASS_ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const WRITE_STATES: u32 =
    ResourceStates::RENDER_TARGET.0 | ResourceStates::COPY_DEST.0 | ResourceStates::DEPTH_WRITE.0;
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
    let mut reads = TEXTURE_READ_STATES;
    let writes = if desc.depth_stencil {
        reads |= ResourceStates::DEPTH_READ.0;
        ResourceStates::DEPTH_WRITE.0
    } else if desc.render_target {
        ResourceStates::COPY_DEST.0 | ResourceStates::RENDER_TARGET.0
    } else {
        ResourceStates::COPY_DEST.0
    };
    if valid_state(state, reads, writes) {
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

/// Depth textures are written only by passes and clears.
fn check_upload_target(state: &FrameState, footprint: Footprint) -> Result<(), FrameError> {
    if state.texture(footprint.texture)?.1.depth_stencil {
        return Err(FrameError::Invalid("copy into a depth texture"));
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
            check_upload_target(state, footprint)?;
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
            check_upload_target(state, footprint)?;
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
        Command::SetRenderTargets { color, depth } => {
            if color.is_none() && depth.is_none() {
                return Err(FrameError::Invalid("no target"));
            }
            if let Some(target) = color
                && !state.texture(target)?.1.render_target
            {
                return Err(FrameError::Invalid("texture is not a render target"));
            }
            if let Some(target) = depth
                && !state.texture(target)?.1.depth_stencil
            {
                return Err(FrameError::Invalid("texture is not a depth-stencil target"));
            }
        }
        Command::ClearRenderTarget { target, color } => {
            if !state.texture(target)?.1.render_target {
                return Err(FrameError::Invalid("texture is not a render target"));
            }
            if color.iter().any(|value| !value.is_finite()) {
                return Err(FrameError::Invalid("clear colour"));
            }
        }
        Command::ClearDepthStencil {
            target,
            depth,
            stencil,
        } => {
            let desc = state.texture(target)?.1;
            if !desc.depth_stencil
                || (depth.is_none() && stencil.is_none())
                || (stencil.is_some() && !desc.format.has_stencil())
                || depth.is_some_and(|value| !(0.0..=1.0).contains(&value))
            {
                return Err(FrameError::Invalid("depth-stencil clear"));
            }
        }
        Command::SetStencilReference(_) => {}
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
        Command::SetShaderResource { register, .. } => {
            if register > 1 {
                return Err(FrameError::Invalid("texture register"));
            }
        }
        Command::SetSampler { register, .. } => {
            if register != 0 {
                return Err(FrameError::Invalid("sampler register"));
            }
        }
        Command::SetConstantBuffer { parameter, .. } => {
            if parameter > 1 {
                return Err(FrameError::Invalid("root parameter"));
            }
        }
        Command::SetVertexBuffer {
            input,
            resource,
            offset,
            len,
            stride,
        } => {
            if input > 1
                || !(MIN_VERTEX_STRIDE..=MAX_VERTEX_STRIDE).contains(&stride)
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
            ..
        }
        | Command::DrawIndexed {
            index_count: count,
            instance_count,
            ..
        } => {
            if count > MAX_DRAW_ELEMENTS {
                return Err(FrameError::Invalid("elements in a draw"));
            }
            if instance_count > MAX_DRAW_INSTANCES {
                return Err(FrameError::Invalid("instances in a draw"));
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
    /// Every resource the list reads or writes.
    uses: HashSet<GraphicsHandle>,
}

/// A backend submission, the guest writes to apply when it completes and the
/// resources it reads or writes.
type Submitted = (
    Box<dyn Submission>,
    Vec<GuestWrite>,
    HashSet<GraphicsHandle>,
);

/// A submitted list whose completion has not been observed yet.
pub(super) struct PendingSubmission {
    pub(super) list: GraphicsHandle,
    queue: GraphicsHandle,
    fence: Option<GraphicsHandle>,
    writes_applied: bool,
    value: u64,
    submission: Box<dyn Submission>,
    writes: Vec<GuestWrite>,
    uses: HashSet<GraphicsHandle>,
}

impl PendingSubmission {
    pub(super) fn queue(&self) -> GraphicsHandle {
        self.queue
    }

    /// The fence and value the submission signals.
    pub(super) fn signal(&self) -> Option<GraphicsHandle> {
        self.fence
    }

    pub(super) fn uses(&self, resource: GraphicsHandle) -> bool {
        self.uses.contains(&resource)
    }
}

/// Bindings in force while a list is planned.
#[derive(Default)]
struct Bindings {
    color: Option<GraphicsHandle>,
    depth: Option<GraphicsHandle>,
    stencil_reference: u8,
    viewport: Option<xenora_frame::Viewport>,
    scissor: Option<xenora_frame::Scissor>,
    pipeline: Option<GraphicsHandle>,
    heap: Option<GraphicsHandle>,
    sampler_heap: Option<GraphicsHandle>,
    constants: [Option<u32>; 2],
    textures: [Option<u32>; 2],
    sampler: Option<u32>,
    vertices: Option<(GraphicsHandle, u64, u64, u32)>,
    instances: Option<(GraphicsHandle, u64, u64, u32)>,
    indices: Option<(GraphicsHandle, u64, u64, IndexFormat)>,
}

struct Planner<'a> {
    state: &'a FrameState,
    memory: &'a GuestMemory,
    version: u64,
    snapshot_bytes: usize,
    results: usize,
    /// The one-draw pass reused while consecutive draws merge, so recording a
    /// draw does not allocate a fresh vector every time.
    single_draw: Vec<Draw>,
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
        self.plan.uses.insert(handle);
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

    /// Append a draw; consecutive draws into the same targets share a pass.
    fn push_draw(
        &mut self,
        targets: (Option<u64>, Option<u64>),
        draw: Draw,
    ) -> Result<(), FrameError> {
        let single = Op::RenderPass {
            color: targets.0,
            depth: targets.1,
            draws: vec![draw],
        };
        self.validate(&single)?;
        self.plan.stats.draws += 1;
        if let Some(Op::RenderPass {
            color,
            depth,
            draws,
        }) = self.plan.ops.last_mut()
            && (*color, *depth) == targets
            && draws.len() < MAX_PASS_DRAWS
        {
            if let Op::RenderPass {
                draws: mut next, ..
            } = single
            {
                draws.append(&mut next);
            }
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

    /// The view the bound heap holds for texture register `register`, in the
    /// pixel-shader resource state.
    fn shader_resource(
        &mut self,
        bindings: &Bindings,
        register: usize,
    ) -> Result<TextureBinding, FrameError> {
        let views = bindings
            .heap
            .ok_or(FrameError::Invalid("no descriptor heap is bound"))?;
        let slot = bindings.textures[register]
            .ok_or(FrameError::Invalid("no shader resource is bound"))?;
        let View::ShaderResource {
            resource,
            first_level,
            levels,
        } = self.state.view(views, slot)?
        else {
            return Err(FrameError::Invalid("not a shader resource view"));
        };
        self.require_read(resource, ResourceStates::PIXEL_SHADER_RESOURCE)?;
        self.plan.uses.insert(resource);
        Ok(TextureBinding {
            id: resource.to_u64(),
            first_level,
            levels,
        })
    }

    fn sampler(&self, bindings: &Bindings) -> Result<SamplerDesc, FrameError> {
        let samplers = bindings
            .sampler_heap
            .ok_or(FrameError::Invalid("no sampler heap is bound"))?;
        let slot = bindings
            .sampler
            .ok_or(FrameError::Invalid("no sampler is bound"))?;
        match self.state.view(samplers, slot)? {
            View::Sampler(sampler) => Ok(sampler),
            _ => Err(FrameError::Invalid("not a sampler")),
        }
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

    /// The elements of a draw command with its instance count and first
    /// instance.
    fn elements(
        &mut self,
        bindings: &Bindings,
        command: &Command,
    ) -> Result<(Elements, u32, u32), FrameError> {
        match *command {
            Command::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                start_instance,
            } => Ok((
                Elements::Range {
                    first: start_vertex,
                    count: vertex_count,
                },
                instance_count,
                start_instance,
            )),
            Command::DrawIndexed {
                index_count,
                instance_count,
                start_index,
                base_vertex,
                start_instance,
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
                    start_instance,
                ))
            }
            _ => Err(FrameError::Invalid("not a draw")),
        }
    }

    fn stream(
        &mut self,
        bound: (GraphicsHandle, u64, u64, u32),
    ) -> Result<VertexStream, FrameError> {
        let (resource, offset, len, stride) = bound;
        self.require_read(resource, ResourceStates::VERTEX_AND_CONSTANT_BUFFER)?;
        Ok(VertexStream {
            data: self.buffer_range(resource, offset, len)?,
            stride,
        })
    }

    /// The targets a draw with `pipeline` writes, checked for their states.
    fn targets(
        &self,
        bindings: &Bindings,
        pipeline: PipelineDesc,
    ) -> Result<(Option<u64>, Option<u64>), FrameError> {
        if bindings.color.is_some() != pipeline.color_format.is_some()
            || bindings.depth.is_some() != pipeline.depth.is_some()
        {
            return Err(FrameError::Invalid(
                "the bound targets differ from the pipeline's",
            ));
        }
        if let Some(target) = bindings.color {
            self.require_write(target, ResourceStates::RENDER_TARGET)?;
        }
        if let (Some(target), Some(state)) = (bindings.depth, pipeline.depth) {
            if state.write || state.stencil == StencilMode::Replace {
                self.require_write(target, ResourceStates::DEPTH_WRITE)?;
            } else if self.resource_state(target)? != ResourceStates::DEPTH_WRITE {
                self.require_read(target, ResourceStates::DEPTH_READ)?;
            }
        }
        Ok((
            bindings.color.map(GraphicsHandle::to_u64),
            bindings.depth.map(GraphicsHandle::to_u64),
        ))
    }

    fn draw(&mut self, bindings: &Bindings, command: &Command) -> Result<(), FrameError> {
        let (elements, instance_count, start_instance) = self.elements(bindings, command)?;
        // Fewer than one triangle, or no instance, draws nothing.
        if elements.count() < 3 || instance_count == 0 {
            return Ok(());
        }
        let pipeline = bindings
            .pipeline
            .and_then(|handle| self.state.pipelines.get(&handle))
            .ok_or(FrameError::Invalid("no pipeline state is set"))?
            .desc;
        let targets = self.targets(bindings, pipeline)?;
        let viewport = bindings
            .viewport
            .ok_or(FrameError::Invalid("no viewport is set"))?;
        let bound = bindings
            .vertices
            .ok_or(FrameError::Invalid("no vertex buffer is bound"))?;
        let vertices = self.stream(bound)?;
        let instances = bindings
            .instances
            .map(|bound| self.stream(bound))
            .transpose()?;
        let (texture, sampler, occluders) = match pipeline.program {
            Program::Color => (None, None, None),
            Program::Textured => (
                Some(self.shader_resource(bindings, 0)?),
                Some(self.sampler(bindings)?),
                None,
            ),
            Program::Shadowed => (
                Some(self.shader_resource(bindings, 0)?),
                Some(self.sampler(bindings)?),
                Some(self.shader_resource(bindings, 1)?),
            ),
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
            occluders,
            instances,
            instance_count,
            start_instance,
            stencil_reference: bindings.stencil_reference,
        };
        self.push_draw(targets, draw)
    }

    fn command(&mut self, bindings: &mut Bindings, command: &Command) -> Result<(), FrameError> {
        // Objects may have been destroyed after the command was recorded.
        for resource in command.resources().into_iter().flatten() {
            self.state.resource(resource)?;
            self.plan.uses.insert(resource);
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
            Command::SetRenderTargets { color, depth } => {
                bindings.color = color;
                bindings.depth = depth;
            }
            Command::ClearDepthStencil {
                target,
                depth,
                stencil,
            } => {
                self.require_write(target, ResourceStates::DEPTH_WRITE)?;
                self.push(Op::ClearDepthStencil {
                    id: target.to_u64(),
                    depth,
                    stencil,
                })?;
            }
            Command::SetStencilReference(reference) => bindings.stencil_reference = reference,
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
            Command::SetShaderResource { register, slot } => {
                bindings.textures[register as usize] = Some(slot);
            }
            Command::SetSampler { slot, .. } => bindings.sampler = Some(slot),
            Command::SetConstantBuffer { parameter, slot } => {
                bindings.constants[parameter as usize] = Some(slot);
            }
            Command::SetVertexBuffer {
                input,
                resource,
                offset,
                len,
                stride,
            } => {
                let bound = Some((resource, offset, len, stride));
                if input == 0 {
                    bindings.vertices = bound;
                } else {
                    bindings.instances = bound;
                }
            }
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
        single_draw: Vec::new(),
        plan: Plan {
            ops: Vec::new(),
            states: HashMap::new(),
            buffers: HashMap::new(),
            writes: Vec::new(),
            stats: ExecutionStats::default(),
            uses: HashSet::new(),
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

impl GraphicsContext {
    /// Check a list for execution on a queue and plan it.
    fn plan_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<Plan, FrameError> {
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
        planned
    }

    /// Apply the queue's waits, submit a plan and commit its states and
    /// buffer contents.
    fn submit_plan(&mut self, queue: GraphicsHandle, plan: Plan) -> Result<Submitted, FrameError> {
        self.apply_queue_waits(queue, self.backend_id)?;
        let submission = self.frame.backend.submit(&plan.ops)?;
        commit(&mut self.frame, plan.states, plan.buffers);
        let total = &mut self.frame.stats;
        total.submissions += 1;
        total.passes += plan.stats.passes;
        total.draws += plan.stats.draws;
        total.bytes_uploaded += plan.stats.bytes_uploaded;
        Ok((submission, plan.writes, plan.uses))
    }

    /// `ExecuteCommandLists` with one closed list: render, apply the copies
    /// and write the readback buffers before returning. Earlier asynchronous
    /// submissions that have already completed are collected first;
    /// still-running ones stay ahead of this list and are collected, in
    /// submission order, by the wait below.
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
        // Collect only what has already finished. A full drain here would
        // idle the backend while this list is planned and submitted behind
        // it; instead, still-running submissions keep their place ahead of
        // this one in the pending queue and on the backend (which executes
        // submissions in submission order), so planning overlaps their
        // execution. The collect below still waits for everything up to and
        // including this list, applying readback writes and signaling
        // fences in order before returning. Planning before those writes
        // land is safe: snapshots read upload-heap guest pages, deferred
        // writes target readback-heap pages, and resource states and
        // default-buffer contents were committed at submission time.
        self.frame_poll(memory)?;
        let plan = self.plan_list(queue, list, memory)?;
        let (submission, writes, uses) = self.submit_plan(queue, plan)?;
        self.frame.pending.push_back(PendingSubmission {
            list,
            queue,
            fence: None,
            value: 0,
            writes_applied: false,
            submission,
            writes,
            uses,
        });
        if !self.frame_collect(memory, SYNCHRONOUS_TIMEOUT, |g| !g.frame.pending.is_empty())? {
            return Err(FrameError::Backend(
                "the submission did not complete".into(),
            ));
        }
        Ok(())
    }

    /// Execute a closed list without waiting for it, then signal `fence` with
    /// `value`. The completion, the signal and the readback writes become
    /// visible when it is collected: by [`Self::frame_poll`], a fence wait,
    /// or the next synchronous work. Upload buffers are read now.
    ///
    /// # Errors
    ///
    /// Returns an error if the list or fence does not validate, if
    /// [`MAX_PENDING_SUBMISSIONS`] submissions are still pending, or if the
    /// backend fails.
    pub fn frame_execute_async(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        fence: GraphicsHandle,
        value: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), FrameError> {
        self.check_queue_fence(queue, fence)?;
        let reserved = self
            .frame
            .pending
            .iter()
            .filter(|item| item.fence == Some(fence))
            .map(|item| item.value)
            .max()
            .unwrap_or(0)
            .max(self.fence(fence)?.last_signal);
        if value == u64::MAX || value < reserved {
            return Err(FrameError::Invalid("reserved or decreasing fence value"));
        }
        if self.frame.pending.len() >= MAX_PENDING_SUBMISSIONS {
            self.frame_poll(memory)?;
        }
        if self.frame.pending.len() >= MAX_PENDING_SUBMISSIONS {
            return Err(FrameError::OutOfMemory("pending submissions"));
        }
        let plan = self.plan_list(queue, list, memory)?;
        let (submission, writes, uses) = self.submit_plan(queue, plan)?;
        self.frame.pending.push_back(PendingSubmission {
            list,
            queue,
            fence: Some(fence),
            writes_applied: false,
            value,
            submission,
            writes,
            uses,
        });
        Ok(())
    }

    /// Asynchronous submissions not collected yet.
    pub fn frame_pending_submissions(&self) -> usize {
        self.frame.pending.len()
    }

    /// Collect pending submissions in order while `more` holds, waiting at
    /// most `timeout` in all. Returns false if the time ran out.
    fn frame_collect(
        &mut self,
        memory: &mut GuestMemory,
        timeout: Duration,
        more: impl Fn(&Self) -> bool,
    ) -> Result<bool, FrameError> {
        let started = Instant::now();
        while more(self) {
            let Some(front) = self.frame.pending.front_mut() else {
                break;
            };
            if !front.writes_applied {
                let results = match front
                    .submission
                    .wait(timeout.saturating_sub(started.elapsed()))
                {
                    Ok(Some(results)) => results,
                    Ok(None) => return Ok(false),
                    Err(error) => {
                        self.frame.pending.pop_front();
                        return Err(error.into());
                    }
                };
                let writes = std::mem::take(&mut front.writes);
                match apply_writes(writes, &results, memory) {
                    Ok(bytes) => self.frame.stats.bytes_read_back += bytes,
                    Err(error) => {
                        self.frame.pending.pop_front();
                        return Err(error);
                    }
                }
                front.writes_applied = true;
            }
            let (list, signal, value) = (front.list, front.fence, front.value);
            if let Some(fence) = signal
                && let Err(error) = self.signal_completed(fence, value)
            {
                eprintln!("[frame-submit] SENT list={list:?} signal failed: {error:?}");
                return Err(error);
            }
            self.frame.pending.pop_front();
        }
        Ok(true)
    }

    /// Signal a fence for a collected submission.
    fn signal_completed(&mut self, fence: GraphicsHandle, value: u64) -> Result<(), FrameError> {
        let timeline = self
            .fences
            .get_mut(&fence)
            .ok_or(FrameError::InvalidHandle("fence"))?;
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        // Queue-completion signaling is monotonic: a stale/collector value
        // must never rewind the recorded signal (completed-value readers
        // would then observe a fence going backwards).
        timeline.last_signal = timeline.last_signal.max(value);
        Ok(())
    }

    /// Collect the submissions that have already completed.
    ///
    /// # Errors
    ///
    /// Returns a backend or guest-memory failure of a collected submission.
    pub fn frame_poll(&mut self, memory: &mut GuestMemory) -> Result<(), FrameError> {
        self.frame_collect(memory, Duration::ZERO, |_| true)
            .map(|_| ())
    }

    /// Wait for every pending submission.
    ///
    /// # Errors
    ///
    /// Returns a failure of a submission, or an error if one does not
    /// complete in time.
    pub fn frame_drain(&mut self, memory: &mut GuestMemory) -> Result<(), FrameError> {
        if self.frame_collect(memory, SYNCHRONOUS_TIMEOUT, |_| true)? {
            Ok(())
        } else {
            Err(FrameError::Backend("a submission did not complete".into()))
        }
    }

    /// Wait for every pending submission made on `queue`, and those before
    /// them.
    ///
    /// # Errors
    ///
    /// As for [`Self::frame_drain`].
    pub fn frame_drain_queue(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
    ) -> Result<(), FrameError> {
        let waiting = move |context: &Self| context.frame.pending_on(queue);
        if self.frame_collect(memory, SYNCHRONOUS_TIMEOUT, waiting)? {
            Ok(())
        } else {
            Err(FrameError::Backend("a submission did not complete".into()))
        }
    }

    /// Block until `fence` reaches `value`, collecting the submissions that
    /// lead to it, for at most `timeout`, which may not exceed
    /// [`MAX_FRAME_WAIT`].
    ///
    /// # Errors
    ///
    /// Returns [`GraphicsError::FenceTimeout`] if the value is not reached in
    /// time.
    pub fn frame_wait_fence(
        &mut self,
        fence: GraphicsHandle,
        value: u64,
        timeout: Duration,
        memory: &mut GuestMemory,
    ) -> Result<(), FrameError> {
        self.fence(fence)?;
        if timeout > MAX_FRAME_WAIT || value == u64::MAX {
            return Err(FrameError::Invalid("fence wait value or timeout"));
        }
        let started = Instant::now();
        let reaching = move |context: &Self| {
            context
                .fence(fence)
                .is_ok_and(|timeline| timeline.last_signal < value)
                && context
                    .frame
                    .pending
                    .iter()
                    .any(|item| item.fence == Some(fence) && item.value >= value)
        };
        self.frame_collect(memory, timeout, reaching)?;
        let remaining = timeout
            .saturating_sub(started.elapsed())
            .min(crate::graphics::MAX_FENCE_WAIT);
        Ok(self.wait_for_fence(fence, value, remaining)?)
    }
}
