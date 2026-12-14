// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest runtime of the synthetic frame pipeline.
//!
//! Upload, default and readback heaps, constant buffer and render target
//! views, pipeline states and command lists for a guest program. Devices,
//! queues and fences are the ones of the surrounding [`GraphicsContext`].
//! Command lists are planned into [`xenora_frame::Op`]s and executed by a
//! [`FrameBackend`]; planning validates the whole list first, so a list that
//! fails changes nothing.

mod execute;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub use xenora_frame::{
    AddressMode, BackendKind, BorderColor, CONSTANT_BUFFER_ALIGNMENT, CompareFunction, CullMode,
    DepthState, FilterMode, Format, FrameBackend, MAX_CONSTANT_BUFFER_BYTES, PipelineCacheStats,
    PipelineDesc, Program, Region, SamplerDesc, Scissor, SoftwareBackend, StencilMode, TextureDesc,
    Viewport,
};

use super::{GraphicsContext, GraphicsError, GraphicsHandle, IndexFormat, ResourceStates};
use crate::memory::{GuestMemory, MemoryError};

/// Most resources alive in one context.
pub const MAX_FRAME_RESOURCES: usize = 256;
/// Largest buffer.
pub const MAX_FRAME_BUFFER_BYTES: u64 = 16 << 20;
/// Bytes all frame resources of one context may hold together.
pub const MAX_FRAME_BYTES: u64 = 128 << 20;
/// Most descriptor heaps alive in one context.
pub const MAX_FRAME_HEAPS: usize = 32;
/// Most descriptors in one heap.
pub const MAX_FRAME_DESCRIPTORS: u32 = 256;
/// Most pipeline states alive in one context.
pub const MAX_FRAME_PIPELINES: usize = 64;
/// Most command lists alive in one context.
pub const MAX_FRAME_LISTS: usize = 16;
/// Most commands one list may record.
pub const MAX_FRAME_COMMANDS: usize = 4096;
/// Most asynchronous submissions awaiting collection in one context.
pub const MAX_PENDING_SUBMISSIONS: usize = 8;
/// Longest a guest may block waiting for a fence.
pub const MAX_FRAME_WAIT: Duration = Duration::from_secs(10);
/// Row pitch alignment of a buffer that holds texels.
pub const TEXTURE_PITCH_ALIGNMENT: u32 = 256;
/// Offset alignment of a buffer that holds texels.
pub const TEXTURE_PLACEMENT_ALIGNMENT: u64 = 512;

/// `D3D12_RESOURCE_STATE_GENERIC_READ`, the fixed state of upload buffers.
pub const GENERIC_READ: ResourceStates = ResourceStates(0xac3);

/// Why a frame operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A device, queue or fence error of the surrounding context.
    Graphics(GraphicsError),
    /// A handle that names no live object of the expected kind.
    InvalidHandle(&'static str),
    /// An argument or command outside the supported subset.
    Invalid(&'static str),
    /// An object is still in use.
    Lifetime(&'static str),
    /// A resource count or byte budget is exhausted.
    OutOfMemory(&'static str),
    /// The context requires native Metal and has no native frame backend.
    NativeRequired,
    /// The backend failed.
    Backend(String),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Graphics(error) => write!(f, "{error}"),
            Self::InvalidHandle(what) => write!(f, "invalid or stale {what} handle"),
            Self::Invalid(what) => write!(f, "invalid frame operation: {what}"),
            Self::Lifetime(what) => write!(f, "frame object still in use: {what}"),
            Self::OutOfMemory(what) => write!(f, "frame budget exhausted: {what}"),
            Self::NativeRequired => write!(f, "native Metal frame backend required"),
            Self::Backend(message) => write!(f, "frame backend error: {message}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<GraphicsError> for FrameError {
    fn from(error: GraphicsError) -> Self {
        Self::Graphics(error)
    }
}

impl From<xenora_frame::FrameError> for FrameError {
    fn from(error: xenora_frame::FrameError) -> Self {
        match error {
            xenora_frame::FrameError::Invalid(what)
            | xenora_frame::FrameError::OutOfRange(what) => Self::Invalid(what),
            xenora_frame::FrameError::Backend(message) => Self::Backend(message),
        }
    }
}

impl From<MemoryError> for FrameError {
    fn from(error: MemoryError) -> Self {
        Self::Graphics(GraphicsError::Memory(error))
    }
}

/// A `D3D12_HEAP_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeapType {
    /// GPU-local; the guest cannot map it.
    Default = 1,
    /// CPU-written, GPU-read, persistently mappable.
    Upload = 2,
    /// GPU-written, CPU-read, persistently mappable.
    Readback = 3,
}

impl HeapType {
    /// The heap type a D3D12 code names.
    pub const fn from_d3d12(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Default),
            2 => Some(Self::Upload),
            3 => Some(Self::Readback),
            _ => None,
        }
    }

    /// The only state, if the heap fixes it, and otherwise the initial one.
    const fn fixed_state(self) -> Option<ResourceStates> {
        match self {
            Self::Default => None,
            Self::Upload => Some(GENERIC_READ),
            Self::Readback => Some(ResourceStates::COPY_DEST),
        }
    }
}

/// A `D3D12_DESCRIPTOR_HEAP_TYPE` the frame pipeline supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewHeapType {
    /// Constant buffer and shader resource views.
    CbvSrvUav = 0,
    /// Samplers.
    Sampler = 1,
    /// Render target views.
    Rtv = 2,
    /// Depth-stencil views.
    Dsv = 3,
}

impl ViewHeapType {
    /// The heap type a D3D12 code names.
    pub const fn from_d3d12(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::CbvSrvUav),
            1 => Some(Self::Sampler),
            2 => Some(Self::Rtv),
            3 => Some(Self::Dsv),
            _ => None,
        }
    }
}

/// Where a resource keeps its bytes.
enum Storage {
    /// A default-heap buffer. Only copies write it, and the runtime holds its
    /// bytes; the version changes with them.
    Private { bytes: Arc<Vec<u8>>, version: u64 },
    /// An upload or readback buffer: the bytes are guest pages.
    Mapped { address: u64, mappings: u32 },
    /// A default-heap texture; the backend holds its texels.
    Texture(TextureDesc),
}

struct Resource {
    device: GraphicsHandle,
    heap: HeapType,
    /// Bytes charged against the budget.
    len: u64,
    state: ResourceStates,
    storage: Storage,
}

#[derive(Clone, Copy)]
enum View {
    Constant {
        resource: GraphicsHandle,
        offset: u64,
        len: u32,
    },
    RenderTarget {
        resource: GraphicsHandle,
    },
    DepthStencil {
        resource: GraphicsHandle,
    },
    ShaderResource {
        resource: GraphicsHandle,
        first_level: u32,
        levels: u32,
    },
    Sampler(SamplerDesc),
}

struct ViewHeap {
    device: GraphicsHandle,
    kind: ViewHeapType,
    slots: Vec<Option<View>>,
}

struct Pipeline {
    device: GraphicsHandle,
    desc: PipelineDesc,
}

/// A buffer-to-texture or texture-to-buffer footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footprint {
    /// The buffer.
    pub buffer: GraphicsHandle,
    /// Byte offset of the first row, aligned to
    /// [`TEXTURE_PLACEMENT_ALIGNMENT`].
    pub offset: u64,
    /// Bytes between rows, aligned to [`TEXTURE_PITCH_ALIGNMENT`].
    pub row_pitch: u32,
    /// The texture.
    pub texture: GraphicsHandle,
    /// Mip level of the texture.
    pub level: u32,
}

/// One recorded command.
#[derive(Clone, Debug)]
pub enum Command {
    /// `ResourceBarrier` with one transition.
    Barrier {
        /// Resource.
        resource: GraphicsHandle,
        /// State it must be in.
        before: ResourceStates,
        /// State it moves to.
        after: ResourceStates,
    },
    /// `CopyBufferRegion`.
    CopyBufferRegion {
        /// Destination buffer.
        dst: GraphicsHandle,
        /// Destination offset.
        dst_offset: u64,
        /// Source buffer.
        src: GraphicsHandle,
        /// Source offset.
        src_offset: u64,
        /// Bytes.
        len: u64,
    },
    /// Copy a footprint from its buffer into its whole texture level.
    CopyBufferToTexture(Footprint),
    /// Copy a footprint of a rectangle from its buffer into that rectangle
    /// of its texture level.
    CopyBufferToTextureRegion {
        /// The footprint; its rows hold the rectangle.
        footprint: Footprint,
        /// First column.
        x: u32,
        /// First row.
        y: u32,
        /// Columns.
        width: u32,
        /// Rows.
        height: u32,
    },
    /// Copy a texture level into its footprint in a readback buffer.
    CopyTextureToBuffer(Footprint),
    /// `OMSetRenderTargets`; the views are read when the command is
    /// recorded. At least one target is given.
    SetRenderTargets {
        /// Colour target.
        color: Option<GraphicsHandle>,
        /// Depth-stencil target.
        depth: Option<GraphicsHandle>,
    },
    /// `ClearRenderTargetView`.
    ClearRenderTarget {
        /// Render target.
        target: GraphicsHandle,
        /// Linear colour.
        color: [f32; 4],
    },
    /// `ClearDepthStencilView` of the planes given.
    ClearDepthStencil {
        /// Depth-stencil target.
        target: GraphicsHandle,
        /// Depth value.
        depth: Option<f32>,
        /// Stencil value.
        stencil: Option<u8>,
    },
    /// `OMSetStencilRef`.
    SetStencilReference(u8),
    /// `RSSetViewports` with one viewport.
    SetViewport(Viewport),
    /// `RSSetScissorRects` with one rectangle.
    SetScissor(Scissor),
    /// `SetPipelineState`.
    SetPipeline(GraphicsHandle),
    /// `SetDescriptorHeaps`.
    SetDescriptorHeaps {
        /// The `CBV_SRV_UAV` heap.
        views: GraphicsHandle,
        /// The sampler heap, if the list samples.
        samplers: Option<GraphicsHandle>,
    },
    /// Bind pixel texture register t0 or t1 to a shader resource view of the
    /// bound heap, read when the list executes.
    SetShaderResource {
        /// Texture register.
        register: u32,
        /// Slot of the bound heap.
        slot: u32,
    },
    /// Bind pixel sampler register s0 to a sampler of the bound sampler heap,
    /// read when the list executes.
    SetSampler {
        /// Sampler register.
        register: u32,
        /// Slot of the bound sampler heap.
        slot: u32,
    },
    /// Bind root parameter 0 (vertex b0) or 1 (pixel b1) to a constant buffer
    /// view of the bound heap, read when the list executes.
    SetConstantBuffer {
        /// Root parameter.
        parameter: u32,
        /// Slot of the bound heap.
        slot: u32,
    },
    /// `IASetVertexBuffers` for input slot 0 (vertices) or 1 (instances).
    SetVertexBuffer {
        /// Input slot.
        input: u32,
        /// Buffer.
        resource: GraphicsHandle,
        /// Offset of the first record.
        offset: u64,
        /// Bytes in the view.
        len: u64,
        /// Bytes per record.
        stride: u32,
    },
    /// `IASetIndexBuffer`.
    SetIndexBuffer {
        /// Buffer.
        resource: GraphicsHandle,
        /// Offset of the first index.
        offset: u64,
        /// Bytes in the view.
        len: u64,
        /// Index format.
        format: IndexFormat,
    },
    /// `DrawInstanced`.
    Draw {
        /// Vertices per instance.
        vertex_count: u32,
        /// Instances.
        instance_count: u32,
        /// First vertex.
        start_vertex: u32,
        /// First instance.
        start_instance: u32,
    },
    /// `DrawIndexedInstanced`.
    DrawIndexed {
        /// Indices per instance.
        index_count: u32,
        /// Instances.
        instance_count: u32,
        /// First index.
        start_index: u32,
        /// Value added to each index.
        base_vertex: i32,
        /// First instance.
        start_instance: u32,
    },
}

impl Command {
    /// The resources a command names directly.
    fn resources(&self) -> [Option<GraphicsHandle>; 2] {
        match *self {
            Self::Barrier { resource, .. }
            | Self::SetVertexBuffer { resource, .. }
            | Self::SetIndexBuffer { resource, .. } => [Some(resource), None],
            Self::CopyBufferRegion { dst, src, .. } => [Some(dst), Some(src)],
            Self::CopyBufferToTexture(footprint)
            | Self::CopyBufferToTextureRegion { footprint, .. }
            | Self::CopyTextureToBuffer(footprint) => {
                [Some(footprint.buffer), Some(footprint.texture)]
            }
            Self::SetRenderTargets { color, depth } => [color, depth],
            Self::ClearRenderTarget { target, .. } | Self::ClearDepthStencil { target, .. } => {
                [Some(target), None]
            }
            _ => [None, None],
        }
    }
}

struct CommandList {
    device: GraphicsHandle,
    recording: bool,
    commands: Vec<Command>,
}

/// Bytes and counts of the frame resources of one context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Bytes in upload buffers.
    pub upload: u64,
    /// Bytes in readback buffers.
    pub readback: u64,
    /// Bytes in default-heap buffers.
    pub default_buffers: u64,
    /// Bytes in textures.
    pub textures: u64,
    /// The most all four held together.
    pub peak: u64,
    /// Live resources.
    pub resources: u64,
    /// Creations refused for lack of budget or guest pages.
    pub rejected: u64,
}

impl MemoryUsage {
    /// Bytes held now.
    pub fn total(&self) -> u64 {
        self.upload + self.readback + self.default_buffers + self.textures
    }
}

/// Execution counters of one context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutionStats {
    /// Command lists executed.
    pub submissions: u64,
    /// Render passes.
    pub passes: u64,
    /// Draws.
    pub draws: u64,
    /// Bytes snapshotted from upload buffers or uploaded to textures.
    pub bytes_uploaded: u64,
    /// Bytes written back to readback buffers.
    pub bytes_read_back: u64,
}

/// The frame objects of one [`GraphicsContext`].
pub(super) struct FrameState {
    resources: HashMap<GraphicsHandle, Resource>,
    heaps: HashMap<GraphicsHandle, ViewHeap>,
    pipelines: HashMap<GraphicsHandle, Pipeline>,
    lists: HashMap<GraphicsHandle, CommandList>,
    backend: Box<dyn FrameBackend>,
    memory: MemoryUsage,
    stats: ExecutionStats,
    /// The last content version handed to a default-heap buffer.
    version: u64,
    /// Asynchronous submissions in submission order.
    pending: VecDeque<execute::PendingSubmission>,
}

impl Default for FrameState {
    fn default() -> Self {
        Self {
            resources: HashMap::new(),
            heaps: HashMap::new(),
            pipelines: HashMap::new(),
            lists: HashMap::new(),
            backend: Box::new(SoftwareBackend::new()),
            memory: MemoryUsage::default(),
            stats: ExecutionStats::default(),
            version: 0,
            pending: VecDeque::new(),
        }
    }
}

impl FrameState {
    /// Whether any frame object belongs to `device`.
    pub(super) fn owns_objects_of(&self, device: GraphicsHandle) -> bool {
        self.resources.values().any(|item| item.device == device)
            || self.heaps.values().any(|item| item.device == device)
            || self.pipelines.values().any(|item| item.device == device)
            || self.lists.values().any(|item| item.device == device)
    }

    /// Whether a pending submission was made on `queue`.
    pub(super) fn pending_on(&self, queue: GraphicsHandle) -> bool {
        self.pending.iter().any(|item| item.queue() == queue)
    }

    /// Whether a pending submission will signal `fence`.
    pub(super) fn signals(&self, fence: GraphicsHandle) -> bool {
        self.pending.iter().any(|item| item.signal() == Some(fence))
    }

    fn texture(&self, handle: GraphicsHandle) -> Result<(&Resource, TextureDesc), FrameError> {
        let resource = self.resource(handle)?;
        match resource.storage {
            Storage::Texture(desc) => Ok((resource, desc)),
            _ => Err(FrameError::Invalid("resource is not a texture")),
        }
    }

    fn resource(&self, handle: GraphicsHandle) -> Result<&Resource, FrameError> {
        self.resources
            .get(&handle)
            .ok_or(FrameError::InvalidHandle("resource"))
    }

    fn buffer(&self, handle: GraphicsHandle) -> Result<&Resource, FrameError> {
        let resource = self.resource(handle)?;
        if matches!(resource.storage, Storage::Texture(_)) {
            return Err(FrameError::Invalid("resource is not a buffer"));
        }
        Ok(resource)
    }

    fn heap(&self, handle: GraphicsHandle) -> Result<&ViewHeap, FrameError> {
        self.heaps
            .get(&handle)
            .ok_or(FrameError::InvalidHandle("descriptor heap"))
    }

    fn view(&self, heap: GraphicsHandle, slot: u32) -> Result<View, FrameError> {
        self.heap(heap)?
            .slots
            .get(slot as usize)
            .copied()
            .ok_or(FrameError::Invalid("descriptor slot"))?
            .ok_or(FrameError::Invalid("empty descriptor"))
    }

    fn list(&mut self, handle: GraphicsHandle) -> Result<&mut CommandList, FrameError> {
        self.lists
            .get_mut(&handle)
            .ok_or(FrameError::InvalidHandle("command list"))
    }

    /// Whether a list that is still recording names the object.
    fn recorded(&self, matches: impl Fn(&Command) -> bool) -> bool {
        self.lists
            .values()
            .any(|list| list.recording && list.commands.iter().any(&matches))
    }

    fn charge(&mut self, heap: HeapType, texture: bool, len: u64, add: bool) {
        let counter = match (heap, texture) {
            (HeapType::Upload, _) => &mut self.memory.upload,
            (HeapType::Readback, _) => &mut self.memory.readback,
            (HeapType::Default, false) => &mut self.memory.default_buffers,
            (HeapType::Default, true) => &mut self.memory.textures,
        };
        if add {
            *counter += len;
            self.memory.resources += 1;
        } else {
            *counter -= len;
            self.memory.resources -= 1;
        }
        self.memory.peak = self.memory.peak.max(self.memory.total());
    }

    fn admit(&mut self, len: u64) -> Result<(), FrameError> {
        let refusal = if self.resources.len() >= MAX_FRAME_RESOURCES {
            Some("resource count")
        } else if len > MAX_FRAME_BYTES - self.memory.total() {
            Some("resource bytes")
        } else {
            None
        };
        match refusal {
            Some(what) => {
                self.memory.rejected += 1;
                Err(FrameError::OutOfMemory(what))
            }
            None => Ok(()),
        }
    }
}

impl GraphicsContext {
    /// Install the backend that executes frame command lists. It cannot
    /// change while the context owns frame textures.
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::Lifetime`] if a texture is alive.
    pub fn set_frame_backend(
        &mut self,
        backend: impl FrameBackend + 'static,
    ) -> Result<(), FrameError> {
        if self
            .frame
            .resources
            .values()
            .any(|resource| matches!(resource.storage, Storage::Texture(_)))
        {
            return Err(FrameError::Lifetime("textures of the previous backend"));
        }
        self.frame.backend = Box::new(backend);
        Ok(())
    }

    /// Which backend executes frame command lists.
    pub fn frame_backend_kind(&self) -> BackendKind {
        self.frame.backend.kind()
    }

    /// Refuse to run frame work on the software reference once the context
    /// has been configured for native Metal.
    fn check_frame_backend(&self) -> Result<(), FrameError> {
        if self.backend_id == super::GraphicsBackendId::MetalNative
            && self.frame.backend.kind() != BackendKind::MetalNative
        {
            return Err(FrameError::NativeRequired);
        }
        Ok(())
    }

    fn require_device(&self, device: GraphicsHandle) -> Result<(), FrameError> {
        if self.devices.contains_key(&device) {
            Ok(())
        } else {
            Err(FrameError::InvalidHandle("device"))
        }
    }

    /// Create a buffer of `len` zero bytes. Upload and readback buffers live
    /// in guest pages that [`Self::frame_map`] returns.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad device or length, or an exhausted budget.
    pub fn frame_create_buffer(
        &mut self,
        device: GraphicsHandle,
        heap: HeapType,
        len: u64,
        memory: &mut GuestMemory,
    ) -> Result<GraphicsHandle, FrameError> {
        self.require_device(device)?;
        if len == 0 || len > MAX_FRAME_BUFFER_BYTES {
            return Err(FrameError::Invalid("buffer length"));
        }
        self.frame.admit(len)?;
        let size = len as usize;
        let storage = match heap {
            HeapType::Default => Storage::Private {
                bytes: Arc::new(vec![0; size]),
                version: 0,
            },
            HeapType::Upload | HeapType::Readback => match memory.map_graphics_allocation(size) {
                Ok(address) => Storage::Mapped {
                    address,
                    mappings: 0,
                },
                Err(_) => {
                    self.frame.memory.rejected += 1;
                    return Err(FrameError::OutOfMemory("guest pages for a mapped buffer"));
                }
            },
        };
        let handle = self.allocate_handle();
        self.frame.charge(heap, false, len, true);
        self.frame.resources.insert(
            handle,
            Resource {
                device,
                heap,
                len,
                state: heap.fixed_state().unwrap_or(ResourceStates::COMMON),
                storage,
            },
        );
        Ok(handle)
    }

    /// Create a default-heap texture of zero texels in `initial` state.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad device, description or state, or an
    /// exhausted budget.
    pub fn frame_create_texture(
        &mut self,
        device: GraphicsHandle,
        desc: TextureDesc,
        initial: ResourceStates,
    ) -> Result<GraphicsHandle, FrameError> {
        self.require_device(device)?;
        self.check_frame_backend()?;
        desc.validate()?;
        execute::check_texture_state(desc, initial)?;
        let len = desc.byte_len() as u64;
        self.frame.admit(len)?;
        let handle = self.allocate_handle();
        self.frame.backend.create_texture(handle.to_u64(), desc)?;
        self.frame.charge(HeapType::Default, true, len, true);
        self.frame.resources.insert(
            handle,
            Resource {
                device,
                heap: HeapType::Default,
                len,
                state: initial,
                storage: Storage::Texture(desc),
            },
        );
        Ok(handle)
    }

    /// `Map`: the guest address of an upload or readback buffer. The address
    /// stays valid until the buffer is destroyed.
    ///
    /// # Errors
    ///
    /// Returns an error for a default-heap resource.
    pub fn frame_map(&mut self, resource: GraphicsHandle) -> Result<u64, FrameError> {
        let entry = self
            .frame
            .resources
            .get_mut(&resource)
            .ok_or(FrameError::InvalidHandle("resource"))?;
        match &mut entry.storage {
            Storage::Mapped { address, mappings } => {
                *mappings = mappings
                    .checked_add(1)
                    .ok_or(FrameError::Invalid("map count"))?;
                Ok(*address)
            }
            _ => Err(FrameError::Invalid("only upload and readback buffers map")),
        }
    }

    /// `Unmap`: balance one [`Self::frame_map`].
    ///
    /// # Errors
    ///
    /// Returns an error if the buffer is not mapped.
    pub fn frame_unmap(&mut self, resource: GraphicsHandle) -> Result<(), FrameError> {
        let entry = self
            .frame
            .resources
            .get_mut(&resource)
            .ok_or(FrameError::InvalidHandle("resource"))?;
        match &mut entry.storage {
            Storage::Mapped { mappings, .. } if *mappings > 0 => {
                *mappings -= 1;
                Ok(())
            }
            _ => Err(FrameError::Invalid("resource is not mapped")),
        }
    }

    /// Release a resource and the guest pages of a mapped buffer. Views of
    /// it become stale; a list that is still recording must not name it, and
    /// no pending submission may use it.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown or referenced resource.
    pub fn frame_destroy_resource(
        &mut self,
        resource: GraphicsHandle,
        memory: &mut GuestMemory,
    ) -> Result<(), FrameError> {
        self.frame.resource(resource)?;
        if self
            .frame
            .recorded(|command| command.resources().contains(&Some(resource)))
        {
            return Err(FrameError::Lifetime("a recording list names the resource"));
        }
        if self.frame.pending.iter().any(|item| item.uses(resource)) {
            return Err(FrameError::Lifetime(
                "a pending submission uses the resource",
            ));
        }
        let Some(entry) = self.frame.resources.remove(&resource) else {
            return Err(FrameError::InvalidHandle("resource"));
        };
        let texture = match entry.storage {
            Storage::Texture(_) => {
                self.frame.backend.destroy_texture(resource.to_u64());
                true
            }
            Storage::Mapped { address, .. } => {
                memory.release_graphics_allocation(address);
                false
            }
            Storage::Private { .. } => false,
        };
        self.frame.charge(entry.heap, texture, entry.len, false);
        Ok(())
    }

    /// Bytes and counts of the live frame resources.
    pub fn frame_memory_usage(&self) -> MemoryUsage {
        self.frame.memory
    }

    /// Execution counters.
    pub fn frame_execution_stats(&self) -> ExecutionStats {
        self.frame.stats
    }

    /// Pipeline-state cache counters of the frame backend.
    pub fn frame_pipeline_cache(&self) -> PipelineCacheStats {
        self.frame.backend.pipeline_cache()
    }

    /// `CreateDescriptorHeap`.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad device or size, or too many heaps.
    pub fn frame_create_view_heap(
        &mut self,
        device: GraphicsHandle,
        kind: ViewHeapType,
        count: u32,
    ) -> Result<GraphicsHandle, FrameError> {
        self.require_device(device)?;
        if count == 0 || count > MAX_FRAME_DESCRIPTORS {
            return Err(FrameError::Invalid("descriptor count"));
        }
        if self.frame.heaps.len() >= MAX_FRAME_HEAPS {
            return Err(FrameError::OutOfMemory("descriptor heaps"));
        }
        let handle = self.allocate_handle();
        self.frame.heaps.insert(
            handle,
            ViewHeap {
                device,
                kind,
                slots: vec![None; count as usize],
            },
        );
        Ok(handle)
    }

    /// Release a descriptor heap.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown heap or one a recording list binds.
    pub fn frame_destroy_view_heap(&mut self, heap: GraphicsHandle) -> Result<(), FrameError> {
        self.frame.heap(heap)?;
        if self.frame.recorded(|command| {
            matches!(command, Command::SetDescriptorHeaps { views, samplers }
                if *views == heap || *samplers == Some(heap))
        }) {
            return Err(FrameError::Lifetime("a recording list binds the heap"));
        }
        self.frame.heaps.remove(&heap);
        Ok(())
    }

    fn write_view(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        kind: ViewHeapType,
        view: View,
        resource_device: GraphicsHandle,
    ) -> Result<(), FrameError> {
        let entry = self
            .frame
            .heaps
            .get_mut(&heap)
            .ok_or(FrameError::InvalidHandle("descriptor heap"))?;
        if entry.kind != kind {
            return Err(FrameError::Invalid("view in a heap of another type"));
        }
        if entry.device != resource_device {
            return Err(FrameError::Invalid("view of another device's resource"));
        }
        let target = entry
            .slots
            .get_mut(slot as usize)
            .ok_or(FrameError::Invalid("descriptor slot"))?;
        *target = Some(view);
        Ok(())
    }

    /// `CreateConstantBufferView`: `len` bytes of a buffer at `offset`, both
    /// aligned to [`CONSTANT_BUFFER_ALIGNMENT`].
    ///
    /// # Errors
    ///
    /// Returns an error for a bad heap, slot, buffer or range.
    pub fn frame_create_constant_buffer_view(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        resource: GraphicsHandle,
        offset: u64,
        len: u32,
    ) -> Result<(), FrameError> {
        let buffer = self.frame.buffer(resource)?;
        if buffer.heap == HeapType::Readback {
            return Err(FrameError::Invalid("constant buffer in a readback heap"));
        }
        let alignment = CONSTANT_BUFFER_ALIGNMENT;
        if len == 0
            || len > MAX_CONSTANT_BUFFER_BYTES
            || !len.is_multiple_of(alignment)
            || !offset.is_multiple_of(u64::from(alignment))
            || offset
                .checked_add(u64::from(len))
                .is_none_or(|end| end > buffer.len)
        {
            return Err(FrameError::Invalid("constant buffer view range"));
        }
        let device = buffer.device;
        self.write_view(
            heap,
            slot,
            ViewHeapType::CbvSrvUav,
            View::Constant {
                resource,
                offset,
                len,
            },
            device,
        )
    }

    /// `CreateRenderTargetView` of a render-target texture.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad heap, slot or texture.
    pub fn frame_create_render_target_view(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        resource: GraphicsHandle,
    ) -> Result<(), FrameError> {
        let (entry, desc) = self.frame.texture(resource)?;
        if !desc.render_target {
            return Err(FrameError::Invalid("texture is not a render target"));
        }
        let device = entry.device;
        self.write_view(
            heap,
            slot,
            ViewHeapType::Rtv,
            View::RenderTarget { resource },
            device,
        )
    }

    /// `CreateShaderResourceView` of `levels` mips of a texture from
    /// `first_level`; `u32::MAX` levels takes every remaining one. The view
    /// keeps the texture's format.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad heap, slot, texture, format or level range.
    pub fn frame_create_shader_resource_view(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        resource: GraphicsHandle,
        format: Format,
        first_level: u32,
        levels: u32,
    ) -> Result<(), FrameError> {
        let (entry, desc) = self.frame.texture(resource)?;
        // Depth textures can be sampled only as 32-bit float depth.
        if format != desc.format || format == Format::D24UnormS8Uint {
            return Err(FrameError::Invalid("shader resource view format"));
        }
        let available = desc
            .mip_levels
            .checked_sub(first_level)
            .filter(|&count| count > 0)
            .ok_or(FrameError::Invalid("shader resource view levels"))?;
        let levels = if levels == u32::MAX {
            available
        } else {
            levels
        };
        if levels == 0 || levels > available {
            return Err(FrameError::Invalid("shader resource view levels"));
        }
        let device = entry.device;
        self.write_view(
            heap,
            slot,
            ViewHeapType::CbvSrvUav,
            View::ShaderResource {
                resource,
                first_level,
                levels,
            },
            device,
        )
    }

    /// `CreateSampler` into a sampler heap slot.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad heap, slot or descriptor.
    pub fn frame_create_sampler(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        desc: SamplerDesc,
    ) -> Result<(), FrameError> {
        if desc.validate().is_err() || desc.explicit_mip.is_some() {
            return Err(FrameError::Invalid("sampler"));
        }
        let device = self.frame.heap(heap)?.device;
        self.write_view(
            heap,
            slot,
            ViewHeapType::Sampler,
            View::Sampler(desc),
            device,
        )
    }

    /// `CreateDepthStencilView` of a depth-stencil texture.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad heap, slot or texture.
    pub fn frame_create_depth_stencil_view(
        &mut self,
        heap: GraphicsHandle,
        slot: u32,
        resource: GraphicsHandle,
    ) -> Result<(), FrameError> {
        let (entry, desc) = self.frame.texture(resource)?;
        if !desc.depth_stencil {
            return Err(FrameError::Invalid("texture is not a depth-stencil target"));
        }
        let device = entry.device;
        self.write_view(
            heap,
            slot,
            ViewHeapType::Dsv,
            View::DepthStencil { resource },
            device,
        )
    }

    /// The depth-stencil target a view names, read when a command is
    /// recorded.
    ///
    /// # Errors
    ///
    /// Returns an error unless the slot holds a depth-stencil view.
    pub fn frame_depth_target(
        &self,
        heap: GraphicsHandle,
        slot: u32,
    ) -> Result<GraphicsHandle, FrameError> {
        match self.frame.view(heap, slot)? {
            View::DepthStencil { resource } => Ok(resource),
            _ => Err(FrameError::Invalid("not a depth-stencil view")),
        }
    }

    /// The render target a view names, read when a command is recorded.
    ///
    /// # Errors
    ///
    /// Returns an error unless the slot holds a render target view.
    pub fn frame_render_target(
        &self,
        heap: GraphicsHandle,
        slot: u32,
    ) -> Result<GraphicsHandle, FrameError> {
        match self.frame.view(heap, slot)? {
            View::RenderTarget { resource } => Ok(resource),
            _ => Err(FrameError::Invalid("not a render target view")),
        }
    }

    /// `CreateGraphicsPipelineState` for one of the fixed programs.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad device or too many pipeline states.
    pub fn frame_create_pipeline(
        &mut self,
        device: GraphicsHandle,
        desc: PipelineDesc,
    ) -> Result<GraphicsHandle, FrameError> {
        self.require_device(device)?;
        desc.validate()?;
        if self.frame.pipelines.len() >= MAX_FRAME_PIPELINES {
            return Err(FrameError::OutOfMemory("pipeline states"));
        }
        self.frame.backend.prepare_pipeline(desc)?;
        let handle = self.allocate_handle();
        self.frame
            .pipelines
            .insert(handle, Pipeline { device, desc });
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        Ok(handle)
    }

    /// Release a pipeline state.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown state or one a recording list binds.
    pub fn frame_destroy_pipeline(&mut self, pipeline: GraphicsHandle) -> Result<(), FrameError> {
        if !self.frame.pipelines.contains_key(&pipeline) {
            return Err(FrameError::InvalidHandle("pipeline state"));
        }
        if self.frame.recorded(
            |command| matches!(command, Command::SetPipeline(bound) if *bound == pipeline),
        ) {
            return Err(FrameError::Lifetime("a recording list binds the pipeline"));
        }
        self.frame.pipelines.remove(&pipeline);
        Ok(())
    }

    /// Create a direct command list, open for recording.
    ///
    /// # Errors
    ///
    /// Returns an error for a bad device or too many lists.
    pub fn frame_create_command_list(
        &mut self,
        device: GraphicsHandle,
    ) -> Result<GraphicsHandle, FrameError> {
        self.require_device(device)?;
        if self.frame.lists.len() >= MAX_FRAME_LISTS {
            return Err(FrameError::OutOfMemory("command lists"));
        }
        let handle = self.allocate_handle();
        self.frame.lists.insert(
            handle,
            CommandList {
                device,
                recording: true,
                commands: Vec::new(),
            },
        );
        Ok(handle)
    }

    /// Append a command to a recording list. Handles and ranges that cannot
    /// change before execution are checked now; states are checked when the
    /// list executes.
    ///
    /// # Errors
    ///
    /// Returns an error for a closed or full list or a bad command.
    pub fn frame_record(
        &mut self,
        list: GraphicsHandle,
        command: Command,
    ) -> Result<(), FrameError> {
        let device = {
            let entry = self.frame.list(list)?;
            if !entry.recording {
                return Err(FrameError::Invalid("command list is closed"));
            }
            if entry.commands.len() >= MAX_FRAME_COMMANDS {
                return Err(FrameError::OutOfMemory("commands in a list"));
            }
            entry.device
        };
        execute::check_recorded(&self.frame, device, &command)?;
        self.frame.list(list)?.commands.push(command);
        Ok(())
    }

    /// `Close`.
    ///
    /// # Errors
    ///
    /// Returns an error if the list is not recording.
    pub fn frame_close_command_list(&mut self, list: GraphicsHandle) -> Result<(), FrameError> {
        let entry = self.frame.list(list)?;
        if !entry.recording {
            return Err(FrameError::Invalid("command list is closed"));
        }
        entry.recording = false;
        Ok(())
    }

    /// `Reset`: empty a closed list and record again.
    ///
    /// # Errors
    ///
    /// Returns an error if the list is still recording.
    pub fn frame_reset_command_list(&mut self, list: GraphicsHandle) -> Result<(), FrameError> {
        if self.frame.pending.iter().any(|item| item.list == list) {
            return Err(FrameError::Lifetime("submission has not retired"));
        }
        let entry = self.frame.list(list)?;
        if entry.recording {
            return Err(FrameError::Lifetime("command list is recording"));
        }
        entry.commands.clear();
        entry.recording = true;
        Ok(())
    }

    /// Release a closed command list.
    ///
    /// # Errors
    ///
    /// Returns an error if the list is still recording.
    pub fn frame_destroy_command_list(&mut self, list: GraphicsHandle) -> Result<(), FrameError> {
        if self.frame.pending.iter().any(|item| item.list == list) {
            return Err(FrameError::Lifetime("submission has not retired"));
        }
        if self.frame.list(list)?.recording {
            return Err(FrameError::Lifetime("command list is recording"));
        }
        self.frame.lists.remove(&list);
        Ok(())
    }
}
