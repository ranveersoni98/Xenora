// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest D3D12 device, command and synchronization services. The COM vtable
//! layouts follow the public d3d12.h documentation; the execution of compute
//! work goes through the xenora-dxbc reference interpreter. See
//! docs/runtime/d3d12-dxbc.md for the ABI conventions and honest limits.

use super::ServicesState;
use crate::cpu::{CpuState, ExitReason};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use crate::root_signature_codec::{Binding, RootSignature};
use crate::services::d3d11::{Execution, ExecutionResult};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) const S_OK: u64 = 0;
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
pub(crate) const E_POINTER: u64 = 0x8000_4003;
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000e;
pub(crate) const E_FAIL: u64 = 0x8000_4005;
const DXGI_ERROR_NOT_FOUND: u64 = 0x887a_0002;
const MAX_OBJECTS: usize = 4096;

// Resource states of the public documentation.
pub(crate) const STATE_COMMON: u32 = 0;
const STATE_RENDER_TARGET: u32 = 0x4;
const STATE_DEPTH_WRITE: u32 = 0x10;
const STATE_UNORDERED_ACCESS: u32 = 0x8;
const STATE_NON_PIXEL_SRV: u32 = 0x40;
const STATE_PIXEL_SRV: u32 = 0x80;
const STATE_COPY_DEST: u32 = 0x400;
const STATE_COPY_SOURCE: u32 = 0x200;
const STATE_GENERIC_READ: u32 = 0x1 | 0x2 | 0x40 | 0x80 | 0x200;
const STATE_INDIRECT_ARGUMENT: u32 = 0x100;

// Heap types.
const HEAP_DEFAULT: u32 = 1;
const HEAP_UPLOAD: u32 = 2;
const HEAP_READBACK: u32 = 3;

// Descriptor heap types.
const HEAP_CBV_SRV_UAV: u32 = 0;
const HEAP_SAMPLER: u32 = 1;
const HEAP_RTV: u32 = 2;
const HEAP_DSV: u32 = 3;

fn read_guid(memory: &GuestMemory, address: u64) -> Result<[u8; 16], u64> {
    let mut bytes = [0; 16];
    if address == 0 {
        return Err(E_POINTER);
    }
    memory
        .read_bytes(address, &mut bytes)
        .map_err(|_| E_POINTER)?;
    Ok(bytes)
}

fn put64(memory: &mut GuestMemory, address: u64, value: u64) -> Result<(), u64> {
    if address == 0 {
        return Err(E_POINTER);
    }
    memory.write_u64(address, value).map_err(|_| E_POINTER)
}

fn arg(args: &Win64Args, memory: &GuestMemory, index: usize) -> Result<u64, u64> {
    args.get(index, memory).map_err(|_| E_POINTER)
}

/// The documented IIDs this implementation resolves, in byte order.
pub(crate) const IID_DEVICE: [u8; 16] = [
    0x30, 0x98, 0x98, 0x18, 0x82, 0x1b, 0xe9, 0x4a, 0xb5, 0x6e, 0x0e, 0x43, 0x40, 0x38, 0xe2, 0x0c,
];
const IID_DEBUG: [u8; 16] = [
    0x35, 0x45, 0x44, 0x34, 0x97, 0x82, 0x47, 0x4f, 0xba, 0x63, 0xc5, 0x8a, 0xa5, 0xb1, 0x32, 0x3a,
];
pub(crate) const IID_RESOURCE: [u8; 16] = [
    0xcd, 0x23, 0x64, 0x69, 0x4c, 0x7c, 0xc1, 0x4e, 0x8c, 0x53, 0xbe, 0xeb, 0x01, 0x48, 0x59, 0x20,
];
const IID_FENCE: [u8; 16] = [
    0x04, 0x59, 0x68, 0xa4, 0xcd, 0xfe, 0x94, 0x40, 0x8e, 0xc5, 0x73, 0xf5, 0x60, 0x37, 0xfb, 0x5e,
];
const IID_QUEUE: [u8; 16] = [
    0x5c, 0xe3, 0xec, 0x0e, 0x3c, 0x7a, 0x51, 0x42, 0x8e, 0x22, 0x72, 0xa5, 0xbe, 0x04, 0xf8, 0x12,
];
const IID_ALLOCATOR: [u8; 16] = [
    0x02, 0x64, 0x02, 0x61, 0x62, 0x90, 0x38, 0x40, 0xa5, 0x7b, 0x45, 0xee, 0x1a, 0x57, 0x96, 0xa9,
];
const IID_COMMAND_LIST: [u8; 16] = [
    0x6a, 0x6e, 0x27, 0x5b, 0x86, 0xbd, 0x19, 0x4d, 0xbf, 0x52, 0xb5, 0xe5, 0x44, 0x98, 0x7f, 0x29,
];
const IID_ROOT_SIG: [u8; 16] = [
    0x7a, 0x91, 0x54, 0xc5, 0x9a, 0x53, 0xf0, 0x4e, 0x83, 0x38, 0x84, 0xdb, 0xd7, 0x35, 0x44, 0x22,
];
const IID_PSO: [u8; 16] = [
    0x1f, 0xc7, 0x5a, 0x76, 0xe9, 0xb0, 0x53, 0x49, 0xa8, 0x80, 0x4b, 0xb4, 0x24, 0x22, 0x36, 0x99,
];
const IID_HEAP: [u8; 16] = [
    0x1b, 0x81, 0x2f, 0x8e, 0x27, 0x45, 0x47, 0x42, 0x9e, 0x76, 0x3d, 0x4c, 0x8b, 0xbd, 0x1e, 0x8b,
];
// IID_ID3D12CommandSignature from the public Windows SDK d3d12.h:
// C36A797C-EC80-4F0A-8985-A7B2475082D1.
const IID_COMMAND_SIG: [u8; 16] = [
    0x7c, 0x79, 0x6a, 0xc3, 0x80, 0xec, 0x0a, 0x4f, 0x89, 0x85, 0xa7, 0xb2, 0x47, 0x50, 0x82, 0xd1,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Iface {
    Debug,
    Device,
    Resource,
    Fence,
    Queue,
    Allocator,
    CommandList,
    RootSig,
    Pso,
    Heap,
    CommandSig,
}

impl Iface {
    const ALL: &'static [Iface] = &[
        Iface::Debug,
        Iface::Device,
        Iface::Resource,
        Iface::Fence,
        Iface::Queue,
        Iface::Allocator,
        Iface::CommandList,
        Iface::RootSig,
        Iface::Pso,
        Iface::Heap,
        Iface::CommandSig,
    ];

    fn iid(self) -> [u8; 16] {
        match self {
            Iface::Debug => IID_DEBUG,
            Iface::Device => IID_DEVICE,
            Iface::Resource => IID_RESOURCE,
            Iface::Fence => IID_FENCE,
            Iface::Queue => IID_QUEUE,
            Iface::Allocator => IID_ALLOCATOR,
            Iface::CommandList => IID_COMMAND_LIST,
            Iface::RootSig => IID_ROOT_SIG,
            Iface::Pso => IID_PSO,
            Iface::Heap => IID_HEAP,
            Iface::CommandSig => IID_COMMAND_SIG,
        }
    }

    /// The method names in exact vtable order of the public d3d12.h layout.
    fn methods(self) -> &'static [&'static str] {
        // The device-child chain appends GetDevice; pageable adds nothing.
        match self {
            Iface::Debug => &["QueryInterface", "AddRef", "Release", "EnableDebugLayer"],
            Iface::Device => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                // 7..
                "GetNodeCount",
                "CreateCommandQueue",
                "CreateCommandAllocator",
                "CreateGraphicsPipelineState",
                "CreateComputePipelineState",
                "CreateCommandList",
                "CheckFeatureSupport",
                "CreateDescriptorHeap",
                "GetDescriptorHandleIncrementSize",
                "CreateRootSignature",
                "CreateConstantBufferView",
                "CreateShaderResourceView",
                "CreateUnorderedAccessView",
                "CreateRenderTargetView",
                "CreateDepthStencilView",
                "CreateSampler",
                "CopyDescriptors",
                "CopyDescriptorsSimple",
                "GetResourceAllocationInfo",
                "GetCustomHeapProperties",
                "CreateCommittedResource",
                "CreateHeap",
                "CreatePlacedResource",
                "CreateReservedResource",
                "CreateSharedHandle",
                "OpenSharedHandle",
                "OpenSharedHandleByName",
                "MakeResident",
                "Evict",
                "CreateFence",
                "GetDeviceRemovedReason",
                "GetCopyableFootprints",
                "CreateQueryHeap",
                "SetStablePowerState",
                "CreateCommandSignature",
                "GetResourceTiling",
                "GetAdapterLuid",
            ],
            Iface::Resource => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8..
                "Map",
                "Unmap",
                "GetDesc",
                "GetGPUVirtualAddress",
                "WriteToSubresource",
                "ReadFromSubresource",
                "GetHeapProperties",
            ],
            Iface::Fence => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8..
                "GetCompletedValue",
                "SetEventOnCompletion",
                "Signal",
            ],
            Iface::Queue => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8..
                "UpdateTileMappings",
                "CopyTileMappings",
                "ExecuteCommandLists",
                "SetMarker",
                "BeginEvent",
                "EndEvent",
                "Signal",
                "Wait",
                "GetTimestampFrequency",
                "GetClockCalibration",
                "GetDesc",
            ],
            Iface::Allocator => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8
                "Reset",
            ],
            Iface::CommandList => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8..
                "GetType",
                "Close",
                "Reset",
                "ClearState",
                "DrawInstanced",
                "DrawIndexedInstanced",
                "Dispatch",
                "CopyBufferRegion",
                "CopyTextureRegion",
                "CopyResource",
                "CopyTiles",
                "ResolveSubresource",
                "IASetPrimitiveTopology",
                "RSSetViewports",
                "RSSetScissorRects",
                "OMSetBlendFactor",
                "OMSetStencilRef",
                "SetPipelineState",
                "ResourceBarrier",
                "ExecuteBundle",
                "SetDescriptorHeaps",
                "SetComputeRootSignature",
                "SetGraphicsRootSignature",
                "SetComputeRootDescriptorTable",
                "SetGraphicsRootDescriptorTable",
                "SetComputeRoot32BitConstant",
                "SetGraphicsRoot32BitConstant",
                "SetComputeRoot32BitConstants",
                "SetGraphicsRoot32BitConstants",
                "SetComputeRootConstantBufferView",
                "SetGraphicsRootConstantBufferView",
                "SetComputeRootShaderResourceView",
                "SetGraphicsRootShaderResourceView",
                "SetComputeRootUnorderedAccessView",
                "SetGraphicsRootUnorderedAccessView",
                "IASetIndexBuffer",
                "IASetVertexBuffers",
                "SOSetTargets",
                "OMSetRenderTargets",
                "ClearDepthStencilView",
                "ClearRenderTargetView",
                "ClearUnorderedAccessViewUint",
                "ClearUnorderedAccessViewFloat",
                "DiscardResource",
                "BeginQuery",
                "EndQuery",
                "ResolveQueryData",
                "SetPredication",
                "SetMarker",
                "BeginEvent",
                "EndEvent",
                "ExecuteIndirect",
            ],
            Iface::RootSig => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
            ],
            Iface::Pso => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8
                "GetCachedBlob",
            ],
            Iface::CommandSig => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
            ],
            Iface::Heap => &[
                "QueryInterface",
                "AddRef",
                "Release",
                "GetPrivateData",
                "SetPrivateData",
                "SetPrivateDataInterface",
                "SetName",
                "GetDevice",
                // 8..
                "GetDesc",
                "GetCPUDescriptorHandleForHeapStart",
                "GetGPUDescriptorHandleForHeapStart",
            ],
        }
    }
}

/// A committed resource with its backing bytes and barrier state.
pub(crate) struct Resource {
    pub heap_type: u32,
    pub dimension_buffer: bool,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: u32,
    pub bytes: Vec<u8>,
    pub state: u32,
    /// The synthetic GPU virtual address, 256-aligned.
    pub gpuva: u64,
    /// Guest memory backing the mapped view, when upload/readback.
    pub mapping: Option<(u64, u64)>,
    /// Swapchain back buffers keep their canonical pixels in the graphics
    /// engine; the bytes anchor layout validation only.
    pub back_buffer: Option<crate::graphics::GraphicsHandle>,
}

struct Device {
    debug: bool,
    next_gpuva: u64,
    graphics_device: crate::graphics::GraphicsHandle,
}

struct Fence {
    value: u64,
    waits: Vec<(u64, u64)>,
}

struct Allocator {
    in_use: bool,
    pending: bool,
}

struct CmdList {
    allocator: u64,
    closed: bool,
    bundle: bool,
    commands: Vec<Command>,
    pso: Option<u64>,
    constants: BTreeMap<u32, Vec<u32>>,
    tables: BTreeMap<u32, u64>,
}

#[derive(Clone)]
enum Command {
    Barrier(Vec<(u64, u32, u32)>),
    CopyBuffer {
        dst: u64,
        dst_offset: u64,
        src: u64,
        src_offset: u64,
        size: u64,
    },
    CopyResource {
        dst: u64,
        src: u64,
    },
    Dispatch {
        x: u32,
        y: u32,
        z: u32,
    },
    ExecuteBundle(u64),
    ExecuteIndirect {
        /// 0 = DRAW, 1 = DRAW_INDEXED, 2 = DISPATCH.
        arg_type: u32,
        stride: u32,
        max_count: u32,
        arg_va: u64,
        arg_offset: u64,
        count_va: u64,
        count_offset: u64,
    },
    SetPipeline(u64),
    SetComputeRoot(#[allow(dead_code)] u64),
    SetConstant {
        index: u32,
        value: u32,
        offset: u32,
    },
    SetConstants {
        index: u32,
        values: Vec<u32>,
        offset: u32,
    },
    SetTable {
        index: u32,
        handle: u64,
    },
    SetGraphicsTable {
        index: u32,
        handle: u64,
    },
    SetDirect {
        kind: u32,
        index: u32,
        gpuva: u64,
    },
    SetGraphicsConstants {
        index: u32,
        values: Vec<u32>,
        offset: u32,
    },
    VertexBuffers {
        start_slot: u32,
        /// (gpuva, size bytes, stride bytes) per bound slot.
        views: Vec<(u64, u32, u32)>,
    },
    Topology(u32),
    Viewports(Vec<[f32; 6]>),
    RenderTargets {
        handles: Vec<u64>,
        dsv: u64,
    },
    ClearRenderTarget {
        handle: u64,
        color: [f32; 4],
    },
    ClearDepth {
        handle: u64,
        depth: f32,
        stencil: u8,
    },
    IndexBuffer {
        gpuva: u64,
        size: u32,
        format: u32,
    },
    ScissorRects([i32; 4]),
    SetStencilRef(u32),
    DrawIndexed {
        indices: u32,
        instances: u32,
        start_index: u32,
        base_vertex: i32,
    },
    Draw {
        vertices: u32,
        instances: u32,
        start: u32,
    },
    CopyTexture {
        dst_resource: u64,
        dst_buffer: bool,
        footprint: (u64, u32, u32, u32),
        src_resource: u64,
        src_buffer: bool,
        src_footprint: (u64, u32, u32, u32),
    },
}

/// Decoded texture copy location: resource, linear-buffer flag and the
/// placed-footprint tuple (offset, width, height, row pitch).
type CopyLocation = (u64, bool, (u64, u32, u32, u32));

struct Queue {
    graphics_queue: crate::graphics::GraphicsHandle,
    device: u64,
}

struct CommandSig {
    arg_type: u32,
    stride: u32,
}

struct DescHeap {
    heap_type: u32,
    count: u32,
    shader_visible: bool,
    entries: BTreeMap<u32, View>,
}

#[derive(Clone)]
struct View {
    resource: u64,
    kind: u32,
    /// Sampler entries carry (filter, address_u, address_v) instead of a
    /// resource reference.
    sampler_modes: Option<(u32, u32, u32)>,
}

struct Pso {
    compute: bool,
    root: u64,
    shader: Vec<u8>,
    /// Graphics pipeline state; empty `vs` marks the compute-only form.
    vs: Vec<u8>,
    ps: Vec<u8>,
    input_elements: Vec<InputElement>,
    num_rts: u32,
    /// Per-slot render target formats for the first `num_rts` slots.
    rtv_formats: [u32; 4],
    rtv_format: u32,
    cull_mode: u32,
    front_ccw: bool,
    write_mask: u8,
    blend_enable: bool,
    depth_enable: bool,
    depth_write: bool,
    depth_func: u32,
    dsv_format: u32,
    stencil_enable: bool,
    stencil_read_mask: u8,
    stencil_write_mask: u8,
    /// (fail, depth-fail, pass, func) for front then back faces.
    stencil_front: [u32; 4],
    stencil_back: [u32; 4],
}

/// One decoded input-assembler element of a graphics pipeline.
#[derive(Clone)]
struct InputElement {
    semantic: String,
    semantic_index: u32,
    format: u32,
    slot: u32,
    offset: u32,
}

enum Kind {
    Debug,
    Device(Device),
    Resource(Resource),
    Fence(Fence),
    Queue(Queue),
    Allocator(Allocator),
    CmdList(Box<CmdList>),
    RootSig(RootSignature),
    Pso(Pso),
    Heap(DescHeap),
    CommandSig(CommandSig),
}

struct Object {
    interface: Iface,
    kind: Kind,
    refs: u32,
}

type Backend = Arc<dyn for<'a> Fn(Execution<'a>) -> Result<ExecutionResult, String> + Send + Sync>;

/// Install a native executor. As in the d3d11 runtime, the CPU
/// interpreter independently computes the expected results and the GPU
/// output is committed only when both agree.
pub fn set_backend<F>(state: &ServicesState, backend: F)
where
    F: for<'a> Fn(Execution<'a>) -> Result<ExecutionResult, String> + Send + Sync + 'static,
{
    state.d3d12.lock().expect("D3D12 state").backend = Some(Arc::new(backend));
}

#[derive(Default)]
pub(crate) struct D3d12 {
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    vtables: BTreeMap<Iface, Vec<u64>>,
    backend: Option<Backend>,
    /// Graphics back-buffer handle (packed) to the exposed resource object.
    backbuffer_aliases: BTreeMap<u64, u64>,
}

impl D3d12 {
    fn live(&self, address: u64) -> Option<&Object> {
        self.objects.get(&address).filter(|object| object.refs != 0)
    }

    fn live_mut(&mut self, address: u64) -> Option<&mut Object> {
        self.objects
            .get_mut(&address)
            .filter(|object| object.refs != 0)
    }

    fn kind<T>(&self, address: u64, pick: impl Fn(&Kind) -> Option<&T>) -> Result<&T, u64> {
        self.live(address)
            .and_then(|object| pick(&object.kind))
            .ok_or(E_INVALIDARG)
    }

    fn allocate_identity(
        &mut self,
        memory: &mut GuestMemory,
        interface: Iface,
    ) -> Result<u64, u64> {
        let table = self.vtables.get(&interface).ok_or(E_NOTIMPL)?;
        let heap = match self.heap {
            Some(heap) if memory.has_heap(heap) => heap,
            Some(_) => return Err(E_OUTOFMEMORY),
            None => {
                let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
                self.heap = Some(heap);
                heap
            }
        };
        let address = memory
            .map_heap_allocation(heap, 8 + table.len() * 8)
            .map_err(|_| E_OUTOFMEMORY)?;
        let mut bytes = Vec::with_capacity(8 + table.len() * 8);
        bytes.extend_from_slice(&(address + 8).to_le_bytes());
        for method in table {
            bytes.extend_from_slice(&method.to_le_bytes());
        }
        if memory.write_bytes(address, &bytes).is_err() {
            memory.release_heap_allocation(heap, address);
            return Err(E_OUTOFMEMORY);
        }
        Ok(address)
    }

    fn create(
        &mut self,
        memory: &mut GuestMemory,
        interface: Iface,
        kind: Kind,
    ) -> Result<u64, u64> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(E_OUTOFMEMORY);
        }
        let address = self.allocate_identity(memory, interface)?;
        self.objects.insert(
            address,
            Object {
                interface,
                kind,
                refs: 1,
            },
        );
        Ok(address)
    }
}

impl D3d12 {
    fn add_ref(&mut self, address: u64) -> u64 {
        if let Some(object) = self.live_mut(address) {
            object.refs = object.refs.saturating_add(1);
            object.refs as u64
        } else {
            0
        }
    }

    fn release(&mut self, memory: &mut GuestMemory, address: u64) -> u64 {
        let Some(object) = self.live_mut(address) else {
            return 0;
        };
        object.refs = object.refs.saturating_sub(1);
        let refs = object.refs;
        if refs == 0 {
            self.objects.remove(&address);
            if let Some(heap) = self.heap {
                memory.release_heap_allocation(heap, address);
            }
        }
        refs as u64
    }

    fn query_interface(
        &mut self,
        memory: &mut GuestMemory,
        object: u64,
        iid: u64,
        out: u64,
    ) -> Result<u64, u64> {
        put64(memory, out, 0)?;
        let id = read_guid(memory, iid)?;
        let obj = self.live(object).ok_or(E_INVALIDARG)?;
        if obj.interface.iid() != id && id != [0u8; 16] {
            // IUnknown's zero GUID is never equal here; only exact interface
            // match or IUnknown itself is admitted.
            const IID_IUNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
            if id != IID_IUNKNOWN {
                return Err(E_NOINTERFACE);
            }
        }
        self.add_ref(object);
        put64(memory, out, object)?;
        Ok(S_OK)
    }

    fn invoke(
        &mut self,
        state: &Arc<ServicesState>,
        interface: Iface,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        cpu: &CpuState,
    ) -> Result<u64, u64> {
        let this = arg(args, memory, 0)?;
        // Universal IUnknown methods.
        match method {
            "QueryInterface" => {
                return self.query_interface(
                    memory,
                    this,
                    arg(args, memory, 1)?,
                    arg(args, memory, 2)?,
                );
            }
            "AddRef" => return Ok(self.add_ref(this)),
            "Release" => {
                // A final release destroys the graphics counterparts the
                // device and command queue registered at creation.
                let graphics_handles = self.live(this).and_then(|object| {
                    if object.refs != 1 {
                        return None;
                    }
                    match &object.kind {
                        Kind::Queue(queue) => Some((None, Some(queue.graphics_queue))),
                        Kind::Device(device) => Some((Some(device.graphics_device), None)),
                        _ => None,
                    }
                });
                let refs = self.release(memory, this);
                if refs == 0
                    && let Some((device, queue)) = graphics_handles
                {
                    let mut graphics = state.graphics.lock().expect("graphics state");
                    if let Some(queue) = queue {
                        let _ = graphics.destroy_command_queue(queue);
                    }
                    if let Some(device) = device {
                        let _ = graphics.destroy_device(device);
                    }
                }
                return Ok(refs);
            }
            "GetPrivateData"
            | "SetPrivateData"
            | "SetPrivateDataInterface"
            | "SetName"
            | "GetDevice" => return Ok(S_OK),
            _ => {}
        }
        match (interface, method) {
            (Iface::Debug, "EnableDebugLayer") => {
                for object in self.objects.values_mut() {
                    if let Kind::Device(device) = &mut object.kind {
                        device.debug = true;
                    }
                }
                Ok(S_OK)
            }
            (Iface::Device, _) => self.device_invoke(state, method, args, memory, this),
            (Iface::Resource, _) => self.resource_invoke(method, args, memory, this),
            (Iface::Fence, _) => self.fence_invoke(state, method, args, memory, this),
            (Iface::Queue, _) => {
                let native = state
                    .graphics
                    .lock()
                    .expect("graphics state")
                    .current_backend_id()
                    == crate::graphics::GraphicsBackendId::MetalNative;
                self.queue_invoke(state, method, args, memory, this, native)
            }
            (Iface::Allocator, "Reset") => {
                let in_use = self
                    .objects
                    .values()
                    .any(|object| matches!(&object.kind, Kind::CmdList(list) if list.allocator == this && !list.closed));
                let pending = self
                    .kind(this, |kind| match kind {
                        Kind::Allocator(alloc) => Some(alloc),
                        _ => None,
                    })
                    .map(|alloc| alloc.pending)?;
                if in_use || pending {
                    return Err(E_FAIL);
                }
                if let Kind::Allocator(alloc) = &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind {
                    alloc.in_use = false;
                }
                Ok(S_OK)
            }
            (Iface::CommandList, _) => self.cmdlist_invoke(method, args, memory, this, cpu),
            (Iface::Heap, _) => self.heap_invoke(method, args, memory, this),
            (Iface::Pso, "GetCachedBlob") => Err(E_NOTIMPL),
            _ => Err(E_NOTIMPL),
        }
    }

    fn device_invoke(
        &mut self,
        state: &Arc<ServicesState>,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        this: u64,
    ) -> Result<u64, u64> {
        let _ = state;
        let _ = this;
        match method {
            "GetNodeCount" => Ok(1),
            "GetDeviceRemovedReason" => Ok(S_OK),
            "GetDescriptorHandleIncrementSize" => Ok(self.increment(arg(args, memory, 1)? as u32)),
            "CreateFence" => {
                let initial = arg(args, memory, 1)?;
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                let fence = self.create(
                    memory,
                    Iface::Fence,
                    Kind::Fence(Fence {
                        value: initial,
                        waits: Vec::new(),
                    }),
                )?;
                put64(memory, out, fence)?;
                Ok(S_OK)
            }
            "CreateCommandQueue" => {
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                if arg(args, memory, 1)? == 0 {
                    return Err(E_POINTER);
                }
                let graphics_device = *self.kind(this, |kind| match kind {
                    Kind::Device(device) => Some(&device.graphics_device),
                    _ => None,
                })?;
                let graphics_queue = state
                    .graphics
                    .lock()
                    .expect("graphics state")
                    .create_command_queue(graphics_device, crate::graphics::CommandListType::Direct)
                    .map_err(|_| E_FAIL)?;
                let queue = self.create(
                    memory,
                    Iface::Queue,
                    Kind::Queue(Queue {
                        graphics_queue,
                        device: this,
                    }),
                )?;
                put64(memory, out, queue)?;
                Ok(S_OK)
            }
            "CreateCommandAllocator" => {
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                let alloc = self.create(
                    memory,
                    Iface::Allocator,
                    Kind::Allocator(Allocator {
                        in_use: false,
                        pending: false,
                    }),
                )?;
                put64(memory, out, alloc)?;
                Ok(S_OK)
            }
            "CreateCommandList" => {
                // (nodeMask u32, type u32, allocator, initialPso, riid, out)
                // Type 0 is DIRECT and type 1 is BUNDLE in the public
                // D3D12_COMMAND_LIST_TYPE enumeration; compute and copy
                // lists remain unimplemented.
                let list_type = arg(args, memory, 2)? as u32;
                let allocator = arg(args, memory, 3)?;
                let pso = arg(args, memory, 4)?;
                let out = arg(args, memory, 6)?;
                put64(memory, out, 0)?;
                self.kind(allocator, |kind| match kind {
                    Kind::Allocator(alloc) => Some(alloc),
                    _ => None,
                })?;
                let pso_check = if pso != 0 {
                    self.kind(pso, |kind| match kind {
                        Kind::Pso(p) => Some(p),
                        _ => None,
                    })?;
                    Some(pso)
                } else {
                    None
                };
                if let Kind::Allocator(alloc) =
                    &mut self.live_mut(allocator).ok_or(E_INVALIDARG)?.kind
                {
                    alloc.in_use = true;
                }
                if list_type > 1 {
                    return Err(E_NOTIMPL);
                }
                let list = self.create(
                    memory,
                    Iface::CommandList,
                    Kind::CmdList(Box::new(CmdList {
                        allocator,
                        closed: false,
                        bundle: list_type == 1,
                        commands: Vec::new(),
                        pso: pso_check,
                        constants: BTreeMap::new(),
                        tables: BTreeMap::new(),
                    })),
                )?;
                put64(memory, out, list)?;
                Ok(S_OK)
            }
            "CreateCommandSignature" => {
                // (desc, rootSignature, riid, out) — bounded to a single
                // indirect argument descriptor of type DRAW (0),
                // DRAW_INDEXED (1) or DISPATCH (2). The command signature
                // object carries only what replay needs: the argument
                // type and the byte stride between argument records.
                let desc = arg(args, memory, 1)?;
                let out = arg(args, memory, 4)?;
                put64(memory, out, 0)?;
                if desc == 0 {
                    return Err(E_POINTER);
                }
                let stride = memory.read_u32(desc).map_err(|_| E_POINTER)?;
                let count = memory.read_u32(desc + 4).map_err(|_| E_POINTER)?;
                let descs = memory.read_u64(desc + 8).map_err(|_| E_POINTER)?;
                if count != 1 || descs == 0 {
                    return Err(E_NOTIMPL);
                }
                // D3D12_INDIRECT_ARGUMENT_DESC is 16 bytes: type u32 at 0;
                // draw/dispatch types carry no union payload.
                let arg_type = memory.read_u32(descs).map_err(|_| E_POINTER)?;
                let minimum = match arg_type {
                    0 => 16, // D3D12_DRAW_ARGUMENTS
                    1 => 20, // D3D12_DRAW_INDEXED_ARGUMENTS
                    2 => 12, // D3D12_DISPATCH_ARGUMENTS
                    _ => return Err(E_NOTIMPL),
                };
                if stride % 4 != 0 || stride < minimum || stride > 4096 {
                    return Err(E_INVALIDARG);
                }
                let object = self.create(
                    memory,
                    Iface::CommandSig,
                    Kind::CommandSig(CommandSig { arg_type, stride }),
                )?;
                put64(memory, out, object)?;
                Ok(S_OK)
            }
            "CreateCommittedResource" => {
                // (heapProps, flags, desc, initialState, clearValue, riid, out)
                let heap_props = arg(args, memory, 1)?;
                let desc = arg(args, memory, 3)?;
                let initial_state = arg(args, memory, 4)? as u32;
                let out = arg(args, memory, 7)?;
                put64(memory, out, 0)?;
                if heap_props == 0 || desc == 0 {
                    return Err(E_POINTER);
                }
                let heap_type = memory.read_u32(heap_props).map_err(|_| E_POINTER)?;
                if !matches!(heap_type, HEAP_DEFAULT | HEAP_UPLOAD | HEAP_READBACK) {
                    return Err(E_INVALIDARG);
                }
                let dimension = memory.read_u32(desc).map_err(|_| E_POINTER)?;
                let width = memory.read_u64(desc + 8).map_err(|_| E_POINTER)?;
                let height = memory.read_u32(desc + 16).map_err(|_| E_POINTER)?;
                let depth_or_array_size = memory.read_u16(desc + 20).map_err(|_| E_POINTER)?.max(1);
                let mip_levels = memory.read_u16(desc + 22).map_err(|_| E_POINTER)?.max(1);
                let format = memory.read_u32(desc + 24).map_err(|_| E_POINTER)?;
                if dimension != 0 && dimension != 2 {
                    return Err(E_INVALIDARG);
                }
                let size = if dimension == 0 {
                    width
                } else {
                    let mut total = 0u64;
                    for array in 0..u32::from(depth_or_array_size) {
                        let _ = array;
                        for mip in 0..u32::from(mip_levels) {
                            let mip_width = width.checked_shr(mip).unwrap_or(0).max(1);
                            let mip_height = u64::from(height.checked_shr(mip).unwrap_or(0)).max(1);
                            total = total
                                .checked_add(mip_width.saturating_mul(mip_height).saturating_mul(4))
                                .ok_or(E_INVALIDARG)?;
                        }
                    }
                    // These are the uncompressed four-byte formats already
                    // admitted by Xenora's compute/raster service. Other DXGI
                    // formats still allocate four bytes per texel for backward
                    // compatibility with that bounded model.
                    total
                };
                if size == 0 || size > 64 * 1024 * 1024 {
                    return Err(E_INVALIDARG);
                }
                // Documented state rules: upload heaps start GENERIC_READ,
                // readback COPY_DEST; the common state otherwise.
                let state = match heap_type {
                    HEAP_UPLOAD => STATE_GENERIC_READ,
                    HEAP_READBACK => STATE_COPY_DEST,
                    _ => initial_state,
                };
                let device = self.device_mut()?;
                let gpuva = device.next_gpuva;
                device.next_gpuva = device
                    .next_gpuva
                    .saturating_add((size + 0xfff) & !0xfff)
                    .max(0x1000);
                let bytes = vec![0u8; size as usize];
                let resource = self.create(
                    memory,
                    Iface::Resource,
                    Kind::Resource(Resource {
                        heap_type,
                        dimension_buffer: dimension == 0,
                        width,
                        height,
                        depth_or_array_size,
                        mip_levels,
                        format,
                        bytes,
                        state,
                        gpuva,
                        mapping: None,
                        back_buffer: None,
                    }),
                )?;
                put64(memory, out, resource)?;
                Ok(S_OK)
            }
            "CreateRootSignature" => {
                // (nodeMask, blob, length, riid, out)
                let blob = arg(args, memory, 2)?;
                let length = arg(args, memory, 3)?;
                let out = arg(args, memory, 5)?;
                put64(memory, out, 0)?;
                if blob == 0 || length == 0 || length > 64 * 1024 {
                    return Err(E_INVALIDARG);
                }
                let mut bytes = vec![0u8; length as usize];
                memory.read_bytes(blob, &mut bytes).map_err(|_| E_POINTER)?;
                let signature = crate::root_signature_codec::RootSignature::decode_rts0(&bytes)
                    .map_err(|_| E_INVALIDARG)?;
                signature.validate().map_err(|_| E_INVALIDARG)?;
                let root = self.create(memory, Iface::RootSig, Kind::RootSig(signature))?;
                put64(memory, out, root)?;
                Ok(S_OK)
            }
            "CreateComputePipelineState" => {
                // (desc, riid, out) — desc: root sig u64, shader ptr u64,
                // shader len u64 at documented offsets of the desc struct.
                let desc = arg(args, memory, 1)?;
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                if desc == 0 {
                    return Err(E_POINTER);
                }
                let root = memory.read_u64(desc).map_err(|_| E_POINTER)?;
                self.kind(root, |kind| match kind {
                    Kind::RootSig(sig) => Some(sig),
                    _ => None,
                })?;
                let shader_ptr = memory.read_u64(desc + 8).map_err(|_| E_POINTER)?;
                let shader_len = memory.read_u64(desc + 16).map_err(|_| E_POINTER)?;
                if shader_ptr == 0 || shader_len == 0 || shader_len > 1024 * 1024 {
                    return Err(E_INVALIDARG);
                }
                let mut shader = vec![0u8; shader_len as usize];
                memory
                    .read_bytes(shader_ptr, &mut shader)
                    .map_err(|_| E_POINTER)?;
                // Compile eagerly so malformed bytecode fails here, as the
                // documentation requires, rather than at dispatch.
                xenora_dxbc::container::Container::parse(&shader)
                    .and_then(|c| c.shader())
                    .map_err(|_| E_INVALIDARG)?;
                let pso = self.create(
                    memory,
                    Iface::Pso,
                    Kind::Pso(Pso {
                        compute: true,
                        root,
                        shader,
                        vs: Vec::new(),
                        ps: Vec::new(),
                        input_elements: Vec::new(),
                        num_rts: 0,
                        rtv_formats: [0; 4],
                        rtv_format: 0,
                        cull_mode: 0,
                        front_ccw: false,
                        write_mask: 0,
                        blend_enable: false,
                        depth_enable: false,
                        depth_write: false,
                        depth_func: 0,
                        stencil_enable: false,
                        stencil_read_mask: 0,
                        stencil_write_mask: 0,
                        stencil_front: [0; 4],
                        stencil_back: [0; 4],
                        dsv_format: 0,
                    }),
                )?;
                put64(memory, out, pso)?;
                Ok(S_OK)
            }
            "CreateGraphicsPipelineState" => {
                // (desc, riid, out) — field offsets follow the documented
                // x64 layout of D3D12_GRAPHICS_PIPELINE_STATE_DESC and are
                // pinned by static assertions in the witness fixture.
                let desc = arg(args, memory, 1)?;
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                if desc == 0 {
                    return Err(E_POINTER);
                }
                let root = memory.read_u64(desc).map_err(|_| E_POINTER)?;
                self.kind(root, |kind| match kind {
                    Kind::RootSig(sig) => Some(sig),
                    _ => None,
                })?;
                let read_shader = |offset: u64| -> Result<Vec<u8>, u64> {
                    let ptr = memory.read_u64(desc + offset).map_err(|_| E_POINTER)?;
                    let len = memory.read_u64(desc + offset + 8).map_err(|_| E_POINTER)?;
                    if ptr == 0 || len == 0 || len > 1024 * 1024 {
                        return Err(E_INVALIDARG);
                    }
                    let mut bytes = vec![0u8; len as usize];
                    memory.read_bytes(ptr, &mut bytes).map_err(|_| E_POINTER)?;
                    Ok(bytes)
                };
                let vs = read_shader(8)?;
                let ps = read_shader(24)?;
                let parse_stage = |bytes: &[u8],
                                   stage: xenora_dxbc::decode::ShaderStage|
                 -> Result<
                    Vec<xenora_dxbc::container::SignatureParameter>,
                    u64,
                > {
                    let container = xenora_dxbc::container::Container::parse(bytes)
                        .map_err(|_| E_INVALIDARG)?;
                    let shader = container.shader().map_err(|_| E_INVALIDARG)?;
                    if shader.stage != stage {
                        return Err(E_INVALIDARG);
                    }
                    xenora_dxbc::interp::validate_graphics_stage(&shader).map_err(|_| E_NOTIMPL)?;
                    container.input_signature().map_err(|_| E_INVALIDARG)
                };
                let vs_inputs = parse_stage(&vs, xenora_dxbc::decode::ShaderStage::Vertex)?;
                parse_stage(&ps, xenora_dxbc::decode::ShaderStage::Pixel)?;
                // Input layout: pointer at desc+552, count at desc+560; each
                // element is 32 bytes at the documented x64 layout.
                let layout_ptr = memory.read_u64(desc + 552).map_err(|_| E_POINTER)?;
                let layout_count = memory.read_u32(desc + 560).map_err(|_| E_POINTER)?;
                if layout_count > 32 || (layout_count > 0 && layout_ptr == 0) {
                    return Err(E_INVALIDARG);
                }
                let mut elements = Vec::new();
                for n in 0..layout_count as u64 {
                    let base = layout_ptr + n * 32;
                    let name_ptr = memory.read_u64(base).map_err(|_| E_POINTER)?;
                    if name_ptr == 0 {
                        return Err(E_INVALIDARG);
                    }
                    let mut semantic = String::new();
                    for byte in 0..64u64 {
                        let c = memory.read_u8(name_ptr + byte).map_err(|_| E_POINTER)?;
                        if c == 0 {
                            break;
                        }
                        semantic.push(c as char);
                    }
                    elements.push(InputElement {
                        semantic,
                        semantic_index: memory.read_u32(base + 8).map_err(|_| E_POINTER)?,
                        format: memory.read_u32(base + 12).map_err(|_| E_POINTER)?,
                        slot: memory.read_u32(base + 16).map_err(|_| E_POINTER)?,
                        offset: memory.read_u32(base + 20).map_err(|_| E_POINTER)?,
                    });
                }
                // Every vertex-shader input must be fed by exactly one
                // element; the documented mismatch diagnostic is creation
                // failure, not a draw-time surprise.
                for input in &vs_inputs {
                    if input.system_value != 0 {
                        continue;
                    }
                    if !elements.iter().any(|e| {
                        e.semantic_index == input.semantic_index
                            && e.semantic.eq_ignore_ascii_case(&input.name)
                    }) {
                        return Err(E_INVALIDARG);
                    }
                }
                let num_rts = memory.read_u32(desc + 576).map_err(|_| E_POINTER)?;
                if num_rts == 0 || num_rts > 4 {
                    return Err(E_NOTIMPL);
                }
                // RTVFormats[0..8] begins at offset 580; each active slot
                // must carry one of the admitted formats.
                let mut rtv_formats = [0u32; 4];
                for (slot, slot_format) in rtv_formats.iter_mut().enumerate() {
                    if slot >= num_rts as usize {
                        break;
                    }
                    let format = memory
                        .read_u32(desc + 580 + slot as u64 * 4)
                        .map_err(|_| E_POINTER)?;
                    if !matches!(format, 28 | 87) {
                        return Err(E_NOTIMPL);
                    }
                    *slot_format = format;
                }
                let rtv_format = rtv_formats[0];
                let topology_type = memory.read_u32(desc + 572).map_err(|_| E_POINTER)?;
                if topology_type != 3 {
                    // Triangle lists only in this bounded slice.
                    return Err(E_NOTIMPL);
                }
                let cull_mode = memory.read_u32(desc + 456).map_err(|_| E_POINTER)?;
                let front_ccw = memory.read_u32(desc + 460).map_err(|_| E_POINTER)? != 0;
                let write_mask = memory.read_u8(desc + 164).map_err(|_| E_POINTER)?;
                let depth_enable = memory.read_u32(desc + 496).map_err(|_| E_POINTER)? != 0;
                let depth_write = memory.read_u32(desc + 500).map_err(|_| E_POINTER)? != 0;
                let depth_func = memory.read_u32(desc + 504).map_err(|_| E_POINTER)?;
                let dsv_format = memory.read_u32(desc + 612).map_err(|_| E_POINTER)?;
                if depth_enable {
                    // D32_FLOAT and D24_UNORM_S8_UINT are the admitted
                    // depth formats in this slice.
                    if !matches!(dsv_format, 40 | 45) || !(1..=8).contains(&depth_func) {
                        return Err(E_NOTIMPL);
                    }
                } else if dsv_format != 0 {
                    return Err(E_INVALIDARG);
                }
                let stencil_enable = memory.read_u32(desc + 508).map_err(|_| E_POINTER)? != 0;
                let stencil_read_mask = memory.read_u8(desc + 512).map_err(|_| E_POINTER)?;
                let stencil_write_mask = memory.read_u8(desc + 513).map_err(|_| E_POINTER)?;
                let mut stencil_front = [0u32; 4];
                let mut stencil_back = [0u32; 4];
                for (slot, ops) in [(516u64, &mut stencil_front), (532u64, &mut stencil_back)] {
                    for (i, word) in ops.iter_mut().enumerate() {
                        *word = memory
                            .read_u32(desc + slot + 4 * i as u64)
                            .map_err(|_| E_POINTER)?;
                    }
                }
                if stencil_enable {
                    // Depth24/stencil8 is the only stencil-carrying format,
                    // and every operation/function must be in enum range.
                    if dsv_format != 45 {
                        return Err(E_NOTIMPL);
                    }
                    for ops in [stencil_front, stencil_back] {
                        if !ops[..3].iter().all(|op| (1..=8).contains(op))
                            || !(1..=8).contains(&ops[3])
                        {
                            return Err(E_NOTIMPL);
                        }
                    }
                }
                // D3D12_RENDER_TARGET_BLEND_DESC for RT0 starts at 128:
                // enable @128, logic-op enable @132, src @136, dest @140,
                // op @144, alpha triple @148/@152/@156. This slice admits
                // the classic SRC_ALPHA/INV_SRC_ALPHA/ADD combination.
                let blend_enable = memory.read_u32(desc + 128).map_err(|_| E_POINTER)? != 0;
                if blend_enable {
                    let logic = memory.read_u32(desc + 132).map_err(|_| E_POINTER)?;
                    let src = memory.read_u32(desc + 136).map_err(|_| E_POINTER)?;
                    let dst = memory.read_u32(desc + 140).map_err(|_| E_POINTER)?;
                    let op = memory.read_u32(desc + 144).map_err(|_| E_POINTER)?;
                    let src_a = memory.read_u32(desc + 148).map_err(|_| E_POINTER)?;
                    let dst_a = memory.read_u32(desc + 152).map_err(|_| E_POINTER)?;
                    let op_a = memory.read_u32(desc + 156).map_err(|_| E_POINTER)?;
                    let classic = src == 5 && dst == 6 && op == 1;
                    let classic_alpha = src_a == 5 && dst_a == 6 && op_a == 1;
                    if logic != 0 || !classic || !classic_alpha {
                        return Err(E_NOTIMPL);
                    }
                }
                let pso = self.create(
                    memory,
                    Iface::Pso,
                    Kind::Pso(Pso {
                        compute: false,
                        root,
                        shader: Vec::new(),
                        vs,
                        ps,
                        input_elements: elements,
                        num_rts,
                        rtv_format,
                        rtv_formats,
                        cull_mode,
                        front_ccw,
                        write_mask,
                        blend_enable,
                        depth_enable,
                        depth_write,
                        depth_func,
                        dsv_format,
                        stencil_enable,
                        stencil_read_mask,
                        stencil_write_mask,
                        stencil_front,
                        stencil_back,
                    }),
                )?;
                put64(memory, out, pso)?;
                Ok(S_OK)
            }
            "CreateDescriptorHeap" => {
                // (desc, riid, out) — desc: type u32, count u32, flags u32.
                let desc = arg(args, memory, 1)?;
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                if desc == 0 {
                    return Err(E_POINTER);
                }
                let heap_type = memory.read_u32(desc).map_err(|_| E_POINTER)?;
                let count = memory.read_u32(desc + 4).map_err(|_| E_POINTER)?;
                let flags = memory.read_u32(desc + 8).map_err(|_| E_POINTER)?;
                if heap_type > 3 || count == 0 || count > 1024 * 16 {
                    return Err(E_INVALIDARG);
                }
                let _increment = match heap_type {
                    HEAP_CBV_SRV_UAV => 32,
                    HEAP_SAMPLER => 16,
                    _ => 8,
                };
                let heap = self.create(
                    memory,
                    Iface::Heap,
                    Kind::Heap(DescHeap {
                        heap_type,
                        count,
                        shader_visible: flags & 1 != 0,
                        entries: BTreeMap::new(),
                    }),
                )?;
                put64(memory, out, heap)?;
                Ok(S_OK)
            }
            "CreateShaderResourceView" => {
                // (resource, desc, destHandle) — void method; invalid input
                // must fail the guest loudly rather than silently.
                let resource = arg(args, memory, 1)?;
                let dest = arg(args, memory, 3)?;
                self.view_write(memory, resource, 0, dest, arg(args, memory, 2)?)?;
                Ok(S_OK)
            }
            "CreateUnorderedAccessView" => {
                let resource = arg(args, memory, 1)?;
                let dest = arg(args, memory, 4)?;
                self.view_write(memory, resource, 2, dest, arg(args, memory, 2)?)?;
                Ok(S_OK)
            }
            "CreateConstantBufferView" => {
                let resource_guess = arg(args, memory, 1)?; // desc
                let dest = arg(args, memory, 2)?;
                // Desc: BufferLocation u64, SizeInBytes u32.
                if resource_guess == 0 {
                    return Err(E_POINTER);
                }
                let location = memory.read_u64(resource_guess).map_err(|_| E_POINTER)?;
                let size = memory.read_u32(resource_guess + 8).map_err(|_| E_POINTER)?;
                if size == 0 || !size.is_multiple_of(256) {
                    return Err(E_INVALIDARG);
                }
                let resource = self.resource_by_gpuva(location)?;
                self.view_write(memory, resource, 1, dest, 0)?;
                Ok(S_OK)
            }
            "CreateRenderTargetView" => {
                // (resource, desc, destHandle) — the view targets RTV heaps;
                // a null desc admits the documented default first-mip view.
                let resource = arg(args, memory, 1)?;
                let dest = arg(args, memory, 3)?;
                {
                    let r = self.kind(resource, |k| match k {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?;
                    if r.dimension_buffer || !matches!(r.format, 28 | 87) {
                        return Err(E_INVALIDARG);
                    }
                }
                let heap_address = dest & !0xffff;
                let index = ((dest & 0xffff) / 32) as u32;
                match self.live_mut(heap_address).map(|object| &mut object.kind) {
                    Some(Kind::Heap(heap)) if heap.heap_type == HEAP_RTV && index < heap.count => {
                        heap.entries.insert(
                            index,
                            View {
                                resource,
                                kind: 3,
                                sampler_modes: None,
                            },
                        );
                        Ok(S_OK)
                    }
                    _ => Err(E_INVALIDARG),
                }
            }
            "CreateDepthStencilView" => {
                // (resource, desc, destHandle) — D32_FLOAT textures only in
                // this slice; a null desc admits the documented default view.
                let resource = arg(args, memory, 1)?;
                let dest = arg(args, memory, 3)?;
                {
                    let r = self.kind(resource, |k| match k {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?;
                    if r.dimension_buffer || !matches!(r.format, 40 | 45) {
                        return Err(E_INVALIDARG);
                    }
                }
                let heap_address = dest & !0xffff;
                let index = ((dest & 0xffff) / 32) as u32;
                match self.live_mut(heap_address).map(|object| &mut object.kind) {
                    Some(Kind::Heap(heap)) if heap.heap_type == HEAP_DSV && index < heap.count => {
                        heap.entries.insert(
                            index,
                            View {
                                resource,
                                kind: 4,
                                sampler_modes: None,
                            },
                        );
                        Ok(S_OK)
                    }
                    _ => Err(E_INVALIDARG),
                }
            }
            "CreateSampler" => {
                // (desc, destHandle) — void method. D3D12_SAMPLER_DESC:
                // filter u32 @0, addressU @4, addressV @8. This slice admits
                // point/linear filtering and wrap/clamp addressing.
                let desc = arg(args, memory, 1)?;
                let dest = arg(args, memory, 2)?;
                if desc == 0 {
                    return Err(E_POINTER);
                }
                let filter = memory.read_u32(desc).map_err(|_| E_POINTER)?;
                let address_u = memory.read_u32(desc + 4).map_err(|_| E_POINTER)?;
                let address_v = memory.read_u32(desc + 8).map_err(|_| E_POINTER)?;
                if !matches!(filter, 0 | 0x15)
                    || !matches!(address_u, 1 | 3)
                    || !matches!(address_v, 1 | 3)
                {
                    return Err(E_NOTIMPL);
                }
                let heap_address = dest & !0xffff;
                let index = ((dest & 0xffff) / 32) as u32;
                match self.live_mut(heap_address).map(|object| &mut object.kind) {
                    Some(Kind::Heap(heap))
                        if heap.heap_type == HEAP_SAMPLER && index < heap.count =>
                    {
                        heap.entries.insert(
                            index,
                            View {
                                resource: 0,
                                kind: 5,
                                sampler_modes: Some((filter, address_u, address_v)),
                            },
                        );
                        Ok(S_OK)
                    }
                    _ => Err(E_INVALIDARG),
                }
            }
            "CopyDescriptorsSimple" => {
                // (numDescriptors, destStart, srcStart, heapType) — copies
                // a single contiguous range of descriptor entries between
                // heaps of the matching type, replacing the silent no-op.
                let num = arg(args, memory, 1)? as u32;
                let dest = arg(args, memory, 2)?;
                let src = arg(args, memory, 3)?;
                let heap_type = arg(args, memory, 4)? as u32;
                self.copy_descriptor_range(memory, num, dest, src, heap_type)
            }
            "CopyDescriptors" => {
                // (numDestRanges, destStarts*, destSizes*, numSrcRanges,
                // srcStarts*, srcSizes*, heapType) — bounded to parallel
                // range lists walked in lockstep, exactly as the hardware
                // contract documents: each destination range receives from
                // the next source entries in order.
                let num_dest = arg(args, memory, 1)? as u32;
                let dest_starts = arg(args, memory, 2)?;
                let dest_sizes = arg(args, memory, 3)?;
                let num_src = arg(args, memory, 4)? as u32;
                let src_starts = arg(args, memory, 5)?;
                let src_sizes = arg(args, memory, 6)?;
                let heap_type = arg(args, memory, 7)? as u32;
                if num_dest == 0 || num_src == 0 || num_dest > 16 || num_src > 16 {
                    return Err(E_INVALIDARG);
                }
                let mut result = Ok(S_OK);
                let mut src_range = 0u32;
                let mut src_offset = 0u32;
                'outer: for range in 0..num_dest {
                    let start = memory
                        .read_u64(dest_starts + u64::from(range) * 8)
                        .map_err(|_| E_POINTER)?;
                    let mut count = memory
                        .read_u32(dest_sizes + u64::from(range) * 4)
                        .map_err(|_| E_POINTER)?;
                    let mut index = 0u32;
                    while count > 0 {
                        if src_range >= num_src {
                            result = Err(E_INVALIDARG);
                            break 'outer;
                        }
                        let src_start = memory
                            .read_u64(src_starts + u64::from(src_range) * 8)
                            .map_err(|_| E_POINTER)?;
                        let src_count = memory
                            .read_u32(src_sizes + u64::from(src_range) * 4)
                            .map_err(|_| E_POINTER)?;
                        let available = src_count.saturating_sub(src_offset);
                        if available == 0 {
                            src_range += 1;
                            src_offset = 0;
                            continue;
                        }
                        let step = available.min(count);
                        let src_handle = src_start + u64::from(src_offset) * 32;
                        let dest_handle = start + u64::from(index) * 32;
                        result = self.copy_descriptor_range(
                            memory,
                            step,
                            dest_handle,
                            src_handle,
                            heap_type,
                        );
                        if result.is_err() {
                            break 'outer;
                        }
                        src_offset += step;
                        index += step;
                        count -= step;
                    }
                }
                result
            }
            "GetCopyableFootprints" => {
                // (desc, first, count, base, layouts*, rows*, rowSize*, total*)
                let desc = arg(args, memory, 1)?;
                let count = arg(args, memory, 3)? as usize;
                let layouts = arg(args, memory, 5)?;
                let rows_out = arg(args, memory, 6)?;
                let total_out = arg(args, memory, 8)?;
                if desc == 0 || count == 0 || count > 32 {
                    return Err(E_INVALIDARG);
                }
                let width = memory.read_u64(desc + 8).map_err(|_| E_POINTER)?;
                let height = memory.read_u32(desc + 16).map_err(|_| E_POINTER)?;
                let format = memory.read_u32(desc + 24).map_err(|_| E_POINTER)?;
                let bpp = 4u64;
                let _ = format;
                let row_pitch = (width * bpp + 255) & !255;
                let size = row_pitch * height.max(1) as u64;
                let mut total = 0u64;
                for index in 0..count {
                    let offset = (total + 511) & !511;
                    if layouts != 0 {
                        memory
                            .write_u64(layouts + index as u64 * 32, offset)
                            .map_err(|_| E_POINTER)?;
                        memory
                            .write_u32(layouts + index as u64 * 32 + 8, format)
                            .map_err(|_| E_POINTER)?;
                        memory
                            .write_u32(layouts + index as u64 * 32 + 12, width as u32)
                            .map_err(|_| E_POINTER)?;
                        memory
                            .write_u32(layouts + index as u64 * 32 + 16, height)
                            .map_err(|_| E_POINTER)?;
                        memory
                            .write_u32(layouts + index as u64 * 32 + 20, 1)
                            .map_err(|_| E_POINTER)?;
                        memory
                            .write_u32(layouts + index as u64 * 32 + 24, row_pitch as u32)
                            .map_err(|_| E_POINTER)?;
                    }
                    if rows_out != 0 {
                        memory
                            .write_u32(rows_out + index as u64 * 4, height)
                            .map_err(|_| E_POINTER)?;
                    }
                    total = offset + size;
                }
                if total_out != 0 {
                    memory.write_u64(total_out, total).map_err(|_| E_POINTER)?;
                }
                Ok(S_OK)
            }
            "GetResourceAllocationInfo" | "CheckFeatureSupport" => Ok(S_OK),
            _ => Err(E_NOTIMPL),
        }
    }

    fn increment(&self, heap_type: u32) -> u64 {
        // Descriptor handles encode the slot index in units of 32 bytes of
        // handle space (see the `(handle & 0xffff) / 32` decodes), so every
        // heap type must report that same stride: any smaller stride would
        // make distinct slots alias to index zero.
        match heap_type {
            HEAP_CBV_SRV_UAV | HEAP_SAMPLER | HEAP_RTV | HEAP_DSV => 32,
            _ => 0,
        }
    }

    fn device_mut(&mut self) -> Result<&mut Device, u64> {
        self.objects
            .values_mut()
            .find_map(|object| match &mut object.kind {
                Kind::Device(device) => Some(device),
                _ => None,
            })
            .ok_or(E_FAIL)
    }

    fn resource_by_gpuva(&self, gpuva: u64) -> Result<u64, u64> {
        self.objects
            .iter()
            .find_map(|(address, object)| match &object.kind {
                Kind::Resource(resource)
                    if gpuva >= resource.gpuva
                        && gpuva < resource.gpuva + resource.bytes.len() as u64 =>
                {
                    Some(*address)
                }
                _ => None,
            })
            .ok_or(E_INVALIDARG)
    }

    fn view_write(
        &mut self,
        _memory: &mut GuestMemory,
        resource: u64,
        kind: u32,
        dest: u64,
        desc: u64,
    ) -> Result<(), u64> {
        let _ = self.kind(resource, |k| match k {
            Kind::Resource(r) => Some(r),
            _ => None,
        })?;
        // Descriptor handles encode heap object address + byte offset.
        let heap_address = dest & !0xffff;
        let index = ((dest & 0xffff) / 32) as u32;
        // UAV view descs are validated for presence only; strides are a
        // documented no-op for the raw/structured bindings this slice binds.
        let _ = desc;
        match self.live_mut(heap_address).map(|object| &mut object.kind) {
            Some(Kind::Heap(heap)) if heap.heap_type == HEAP_CBV_SRV_UAV && index < heap.count => {
                heap.entries.insert(
                    index,
                    View {
                        resource,
                        kind,
                        sampler_modes: None,
                    },
                );
                Ok(())
            }
            _ => Err(E_INVALIDARG),
        }
    }

    fn resource_invoke(
        &mut self,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        this: u64,
    ) -> Result<u64, u64> {
        match method {
            "GetGPUVirtualAddress" => Ok(self
                .kind(this, |kind| match kind {
                    Kind::Resource(r) => Some(r),
                    _ => None,
                })?
                .gpuva),
            "Map" => {
                // (subresource, readRange, out)
                let out = arg(args, memory, 3)?;
                put64(memory, out, 0)?;
                let heap_type = self
                    .kind(this, |kind| match kind {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?
                    .heap_type;
                if heap_type == HEAP_DEFAULT {
                    return Err(E_INVALIDARG);
                }
                // Reflect the resource bytes into freshly mapped guest memory
                // for the lifetime of the map.
                let size = self
                    .kind(this, |kind| match kind {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?
                    .bytes
                    .len();
                let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
                let guest = memory
                    .map_heap_allocation(heap, size.max(1))
                    .map_err(|_| E_OUTOFMEMORY)?;
                let snapshot = self
                    .kind(this, |kind| match kind {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?
                    .bytes
                    .clone();
                memory.write_bytes(guest, &snapshot).map_err(|_| {
                    memory.release_heap_allocation(heap, guest);
                    E_OUTOFMEMORY
                })?;
                if let Kind::Resource(resource) = &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind
                {
                    resource.mapping = Some((heap, guest));
                }
                put64(memory, out, guest)?;
                Ok(S_OK)
            }
            "Unmap" => {
                let mapping = self
                    .kind(this, |kind| match kind {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?
                    .mapping;
                if let Some((heap, guest)) = mapping {
                    let size = self
                        .kind(this, |kind| match kind {
                            Kind::Resource(r) => Some(r),
                            _ => None,
                        })?
                        .bytes
                        .len();
                    let mut bytes = vec![0u8; size];
                    memory
                        .read_bytes(guest, &mut bytes)
                        .map_err(|_| E_POINTER)?;
                    if let Kind::Resource(resource) =
                        &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind
                    {
                        resource.bytes = bytes;
                        resource.mapping = None;
                    }
                    memory.release_heap_allocation(heap, guest);
                }
                Ok(S_OK)
            }
            "GetDesc" => {
                // sret ABI, verified against the clang windows-msvc caller:
                // the hidden return pointer occupies RCX and `this` shifts
                // to RDX, so the object is argument 1 and the destination
                // is argument 0. Documented in docs/runtime/d3d12-dxbc.md.
                let ret = arg(args, memory, 0)?;
                let real_this = arg(args, memory, 1)?;
                let (dimension, width, height, format) = {
                    let r = self.kind(real_this, |kind| match kind {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?;
                    (
                        if r.dimension_buffer { 0u32 } else { 2u32 },
                        r.width,
                        r.height,
                        r.format,
                    )
                };
                if ret == 0 {
                    return Err(E_POINTER);
                }
                memory.write_u32(ret, dimension).map_err(|_| E_POINTER)?;
                memory.write_u64(ret + 8, width).map_err(|_| E_POINTER)?;
                memory.write_u32(ret + 16, height).map_err(|_| E_POINTER)?;
                memory.write_u32(ret + 24, format).map_err(|_| E_POINTER)?;
                Ok(ret)
            }
            _ => Ok(S_OK),
        }
    }

    /// Whether `address` currently identifies any live object owned by this
    /// COM registry, irrespective of interface kind.
    pub(crate) fn has_live_object(&self, address: u64) -> bool {
        self.live(address).is_some()
    }

    /// Whether `address` is exactly a live COM `ID3D12Fence` object.
    pub(crate) fn is_live_fence(&self, address: u64) -> bool {
        self.live(address)
            .is_some_and(|object| matches!(object.kind, Kind::Fence(_)))
    }

    /// Whether `address` is exactly a live COM `ID3D12Device` object.
    pub(crate) fn is_live_device(&self, address: u64) -> bool {
        self.live(address)
            .is_some_and(|object| matches!(object.kind, Kind::Device(_)))
    }

    /// Validate that `address` is a live COM `ID3D12Resource` buffer and
    /// copy bytes into its exact bounded range.
    pub(crate) fn write_resource_buffer(
        &mut self,
        address: u64,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), u64> {
        let object = self.live_mut(address).ok_or(E_INVALIDARG)?;
        let Kind::Resource(resource) = &mut object.kind else {
            return Err(E_INVALIDARG);
        };
        if !resource.dimension_buffer {
            return Err(E_INVALIDARG);
        }
        let end = offset.checked_add(bytes.len() as u64).ok_or(E_INVALIDARG)?;
        if end > resource.bytes.len() as u64 || bytes.is_empty() {
            return Err(E_INVALIDARG);
        }
        resource.bytes[offset as usize..end as usize].copy_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn validate_resource_buffer_write(
        &self,
        address: u64,
        offset: u64,
        size: usize,
    ) -> Result<(), u64> {
        let resource = self.kind(address, |kind| match kind {
            Kind::Resource(resource) if resource.dimension_buffer => Some(resource),
            _ => None,
        })?;
        let end = offset.checked_add(size as u64).ok_or(E_INVALIDARG)?;
        if size == 0 || end > resource.bytes.len() as u64 {
            return Err(E_INVALIDARG);
        }
        Ok(())
    }

    fn texture_layout(resource: &Resource) -> Result<Vec<(usize, u32, u32, usize)>, u64> {
        if resource.dimension_buffer {
            return Err(E_INVALIDARG);
        }
        let array_count = u32::from(resource.depth_or_array_size.max(1));
        let mip_count = u32::from(resource.mip_levels.max(1));
        let mut layout = Vec::with_capacity((array_count * mip_count) as usize);
        let mut offset = 0usize;
        for _array in 0..array_count {
            for mip in 0..mip_count {
                let width = resource.width.checked_shr(mip).unwrap_or(0).max(1);
                let height = resource.height.checked_shr(mip).unwrap_or(0).max(1);
                if width > u64::from(u32::MAX) || u64::from(height) > u64::from(u32::MAX) {
                    return Err(E_INVALIDARG);
                }
                let width = width as u32;
                let bytes = usize::try_from(width)
                    .ok()
                    .and_then(|w| usize::try_from(height).ok().map(|h| w * h * 4))
                    .ok_or(E_INVALIDARG)?;
                layout.push((offset, width, height, bytes));
                offset = offset.checked_add(bytes).ok_or(E_INVALIDARG)?;
            }
        }
        if offset > resource.bytes.len() {
            return Err(E_INVALIDARG);
        }
        Ok(layout)
    }

    pub(crate) fn texture_region_byte_count(
        &self,
        address: u64,
        subresource: u32,
        region: [u32; 6],
    ) -> Result<usize, u64> {
        let resource = self.kind(address, |kind| match kind {
            Kind::Resource(resource) if !resource.dimension_buffer => Some(resource),
            _ => None,
        })?;
        let layout = Self::texture_layout(resource)?;
        let (_, width, height, _) = layout
            .get(subresource as usize)
            .copied()
            .ok_or(E_INVALIDARG)?;
        let [left, top, front, right, bottom, back] = region;
        if left >= right || top >= bottom || front >= back || back != 1 {
            return Err(E_INVALIDARG);
        }
        if right > width || bottom > height {
            return Err(E_INVALIDARG);
        }
        let row = usize::try_from(right - left)
            .ok()
            .and_then(|v| v.checked_mul(4))
            .ok_or(E_INVALIDARG)?;
        row.checked_mul((bottom - top) as usize)
            .and_then(|v| v.checked_mul((back - front) as usize))
            .ok_or(E_INVALIDARG)
    }

    pub(crate) fn write_texture_region(
        &mut self,
        address: u64,
        subresource: u32,
        region: [u32; 6],
        bytes: &[u8],
    ) -> Result<(), u64> {
        if self.texture_region_byte_count(address, subresource, region)? != bytes.len() {
            return Err(E_INVALIDARG);
        }
        let object = self.live_mut(address).ok_or(E_INVALIDARG)?;
        let Kind::Resource(resource) = &mut object.kind else {
            return Err(E_INVALIDARG);
        };
        let layout = Self::texture_layout(resource)?;
        let (base, width, _height, _) = layout[subresource as usize];
        let [left, top, front, right, bottom, back] = region;
        let row_bytes = (right - left) as usize * 4;
        let mut source = 0usize;
        for _z in front..back {
            for y in top..bottom {
                let start = base + (y as usize * width as usize + left as usize) * 4;
                let end = start + row_bytes;
                resource.bytes[start..end].copy_from_slice(&bytes[source..source + row_bytes]);
                source += row_bytes;
            }
        }
        Ok(())
    }

    pub(crate) fn texture_subresources_byte_count(
        &self,
        address: u64,
        first_subresource: u32,
    ) -> Result<usize, u64> {
        let resource = self.kind(address, |kind| match kind {
            Kind::Resource(resource) if !resource.dimension_buffer => Some(resource),
            _ => None,
        })?;
        let layout = Self::texture_layout(resource)?;
        if first_subresource as usize >= layout.len() {
            return Err(E_INVALIDARG);
        }
        layout[first_subresource as usize..]
            .iter()
            .try_fold(0usize, |sum, entry| sum.checked_add(entry.3))
            .ok_or(E_INVALIDARG)
    }

    pub(crate) fn write_texture_subresources(
        &mut self,
        address: u64,
        first_subresource: u32,
        bytes: &[u8],
    ) -> Result<(), u64> {
        if self.texture_subresources_byte_count(address, first_subresource)? != bytes.len() {
            return Err(E_INVALIDARG);
        }
        let object = self.live_mut(address).ok_or(E_INVALIDARG)?;
        let Kind::Resource(resource) = &mut object.kind else {
            return Err(E_INVALIDARG);
        };
        let layout = Self::texture_layout(resource)?;
        let mut source = 0usize;
        for (offset, _, _, size) in &layout[first_subresource as usize..] {
            let end = source + size;
            resource.bytes[*offset..*offset + size].copy_from_slice(&bytes[source..end]);
            source = end;
        }
        Ok(())
    }

    /// Signal a live COM `ID3D12Fence` and fire every completion event whose
    /// threshold is now met. Foreign, released or wrong-type pointers fail.
    pub(crate) fn signal_fence_object(
        &mut self,
        state: &ServicesState,
        address: u64,
        value: u64,
    ) -> Result<(), u64> {
        self.kind(address, |kind| match kind {
            Kind::Fence(fence) => Some(fence),
            _ => None,
        })?;
        self.fence_update(state, address, value);
        Ok(())
    }

    fn fence_invoke(
        &mut self,
        state: &Arc<ServicesState>,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        this: u64,
    ) -> Result<u64, u64> {
        match method {
            "GetCompletedValue" => Ok(self
                .kind(this, |kind| match kind {
                    Kind::Fence(f) => Some(f),
                    _ => None,
                })?
                .value),
            "Signal" => {
                let value = arg(args, memory, 1)?;
                self.fence_update(state, this, value);
                Ok(S_OK)
            }
            "SetEventOnCompletion" => {
                let value = arg(args, memory, 1)?;
                let event = arg(args, memory, 2)?;
                if event == 0 {
                    return Err(E_INVALIDARG);
                }
                let current = self
                    .kind(this, |kind| match kind {
                        Kind::Fence(f) => Some(f),
                        _ => None,
                    })?
                    .value;
                if current >= value {
                    super::events::set_event(state, event);
                } else if let Kind::Fence(fence) =
                    &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind
                {
                    fence.waits.push((value, event));
                }
                Ok(S_OK)
            }
            _ => Err(E_NOTIMPL),
        }
    }

    /// Advance a fence and fire every event whose threshold is now met.
    fn fence_update(&mut self, state: &ServicesState, this: u64, value: u64) {
        let mut fire = Vec::new();
        if let Some(object) = self.live_mut(this)
            && let Kind::Fence(fence) = &mut object.kind
        {
            fence.value = fence.value.max(value);
            let completed = fence.value;
            fence.waits.retain(|(threshold, event)| {
                if completed >= *threshold {
                    fire.push(*event);
                    false
                } else {
                    true
                }
            });
        }
        for event in fire {
            super::events::set_event(state, event);
        }
    }

    fn queue_invoke(
        &mut self,
        state: &Arc<ServicesState>,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        this: u64,
        native: bool,
    ) -> Result<u64, u64> {
        match method {
            "Signal" => {
                let fence = arg(args, memory, 1)?;
                let value = arg(args, memory, 2)?;
                self.kind(fence, |kind| match kind {
                    Kind::Fence(f) => Some(f),
                    _ => None,
                })?;
                // The queue executes synchronously; the fence completes at once.
                let state_ptr = SERVICES_STATE.with(|cell| cell.borrow().clone());
                if let Some(state) = state_ptr {
                    self.fence_update(&state, fence, value);
                } else if let Some(object) = self.live_mut(fence)
                    && let Kind::Fence(f) = &mut object.kind
                {
                    f.value = f.value.max(value);
                }
                Ok(S_OK)
            }
            "Wait" => {
                let fence = arg(args, memory, 1)?;
                let value = arg(args, memory, 2)?;
                let completed = self
                    .kind(fence, |kind| match kind {
                        Kind::Fence(f) => Some(f),
                        _ => None,
                    })?
                    .value;
                if completed < value {
                    return Err(E_FAIL);
                }
                Ok(S_OK)
            }
            "ExecuteCommandLists" => {
                let count = arg(args, memory, 1)? as usize;
                let array = arg(args, memory, 2)?;
                if count == 0 || count > 64 || array == 0 {
                    return Err(E_INVALIDARG);
                }
                let _ = this;
                let mut lists = Vec::new();
                for index in 0..count {
                    let list = memory
                        .read_u64(array + index as u64 * 8)
                        .map_err(|_| E_POINTER)?;
                    lists.push(list);
                }
                for list in lists {
                    self.execute_list(state, list, native)?;
                    // The allocator is reusable once execution completes.
                    let allocator = self
                        .kind(list, |kind| match kind {
                            Kind::CmdList(c) => Some(c),
                            _ => None,
                        })
                        .map(|list| list.allocator);
                    if let Ok(allocator) = allocator
                        && let Some(object) = self.live_mut(allocator)
                        && let Kind::Allocator(alloc) = &mut object.kind
                    {
                        alloc.pending = false;
                        alloc.in_use = false;
                    }
                }
                Ok(S_OK)
            }
            "GetDesc" => Ok(S_OK),
            _ => Ok(S_OK),
        }
    }

    /// Execute one closed command list against resource state, validating
    /// barriers before any mutation takes place.
    fn execute_list(
        &mut self,
        state: &Arc<ServicesState>,
        address: u64,
        native: bool,
    ) -> Result<(), u64> {
        let commands = {
            let list = self
                .kind(address, |kind| match kind {
                    Kind::CmdList(c) => Some(c),
                    _ => None,
                })
                .map_err(|_| E_INVALIDARG)?;
            if !list.closed {
                return Err(E_FAIL);
            }
            list.commands.clone()
        };
        let mut pso: Option<u64> = self
            .kind(address, |kind| match kind {
                Kind::CmdList(c) => Some(c),
                _ => None,
            })
            .ok()
            .and_then(|list| list.pso);
        let mut constants: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut tables: BTreeMap<u32, u64> = BTreeMap::new();
        let mut direct_cbv: BTreeMap<u32, u64> = BTreeMap::new();
        let mut direct_srv: BTreeMap<u32, u64> = BTreeMap::new();
        let mut direct_uav: BTreeMap<u32, u64> = BTreeMap::new();
        let mut graphics_constants: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut vertex_buffers: BTreeMap<u32, (u64, u32, u32)> = BTreeMap::new();
        let mut topology: u32 = 0;
        let mut viewport: Option<[f32; 6]> = None;
        let mut render_targets: Vec<u64> = Vec::new();
        let mut depth_target: u64 = 0;
        let mut index_buffer: Option<(u64, u32, u32)> = None;
        let mut scissor: Option<[i32; 4]> = None;
        let mut stencil_reference = 0u8;
        let mut graphics_tables: BTreeMap<u32, u64> = BTreeMap::new();
        let mut commands = commands;
        let mut pc = 0usize;
        while pc < commands.len() {
            let command = commands[pc].clone();
            pc += 1;
            match command {
                Command::Barrier(transitions) => {
                    for (resource, before, after) in transitions {
                        let current = self
                            .kind(resource, |kind| match kind {
                                Kind::Resource(r) => Some(r),
                                _ => None,
                            })
                            .map_err(|_| E_INVALIDARG)?
                            .state;
                        // Promotion/demotion: a mismatching before-state is a
                        // documented diagnostic; fail rather than corrupt.
                        if current != before && !(current & before) != 0 {
                            return Err(E_FAIL);
                        }
                        if let Kind::Resource(r) =
                            &mut self.live_mut(resource).ok_or(E_INVALIDARG)?.kind
                        {
                            r.state = after;
                        }
                    }
                }
                Command::CopyBuffer {
                    dst,
                    dst_offset,
                    src,
                    src_offset,
                    size,
                } => {
                    self.copy_bytes(state, dst, dst_offset, src, src_offset, size)?;
                }
                Command::CopyResource { dst, src } => {
                    let size = self
                        .kind(src, |kind| match kind {
                            Kind::Resource(r) => Some(r),
                            _ => None,
                        })?
                        .bytes
                        .len() as u64;
                    self.copy_bytes(state, dst, 0, src, 0, size)?;
                }
                Command::SetPipeline(p) => pso = Some(p),
                Command::SetComputeRoot(_root) => {}
                Command::SetConstant {
                    index,
                    value,
                    offset,
                } => {
                    let entry = constants.entry(index).or_default();
                    let slot = offset as usize;
                    if entry.len() <= slot {
                        entry.resize(slot + 1, 0);
                    }
                    entry[slot] = value;
                }
                Command::SetConstants {
                    index,
                    values,
                    offset,
                } => {
                    let entry = constants.entry(index).or_default();
                    let slot = offset as usize;
                    if entry.len() < slot + values.len() {
                        entry.resize(slot + values.len(), 0);
                    }
                    entry[slot..slot + values.len()].copy_from_slice(&values);
                }
                Command::SetTable { index, handle } => {
                    tables.insert(index, handle);
                }
                Command::SetDirect { kind, index, gpuva } => match kind {
                    1 => {
                        direct_cbv.insert(index, gpuva);
                    }
                    2 => {
                        direct_srv.insert(index, gpuva);
                    }
                    _ => {
                        direct_uav.insert(index, gpuva);
                    }
                },
                Command::ExecuteBundle(bundle) => {
                    // Splice the bundle's recorded commands inline so
                    // pipeline state flows in and back out exactly as the
                    // documented inheritance rules require. The bundle
                    // must be closed to execute.
                    let bundle_commands = {
                        let list = self.kind(bundle, |kind| match kind {
                            Kind::CmdList(c) => Some(c),
                            _ => None,
                        })?;
                        if !list.closed {
                            return Err(E_FAIL);
                        }
                        list.commands.clone()
                    };
                    commands.splice(pc..pc, bundle_commands);
                }
                Command::ExecuteIndirect {
                    arg_type,
                    stride,
                    max_count,
                    arg_va,
                    arg_offset,
                    count_va,
                    count_offset,
                } => {
                    // The argument buffer must carry the documented
                    // INDIRECT_ARGUMENT state: replay without the barrier
                    // fails, as Microsoft Learn specifies.
                    let arg_resource = self.resource_by_gpuva(arg_va)?;
                    let (arg_state, arg_gpuva, arg_len) = {
                        let r = self.kind(arg_resource, |kind| match kind {
                            Kind::Resource(r) => Some(r),
                            _ => None,
                        })?;
                        (r.state, r.gpuva, r.bytes.len() as u64)
                    };
                    if arg_state != STATE_INDIRECT_ARGUMENT {
                        return Err(E_FAIL);
                    }
                    let count = if count_va != 0 {
                        let count_resource = self.resource_by_gpuva(count_va)?;
                        let (count_gpuva, count_len) = {
                            let r = self.kind(count_resource, |kind| match kind {
                                Kind::Resource(r) => Some(r),
                                _ => None,
                            })?;
                            (r.gpuva, r.bytes.len() as u64)
                        };
                        let at = (count_va - count_gpuva) + count_offset;
                        if at + 4 > count_len {
                            return Err(E_INVALIDARG);
                        }
                        let r = self.kind(count_resource, |kind| match kind {
                            Kind::Resource(r) => Some(r),
                            _ => None,
                        })?;
                        let value = u32::from_le_bytes(
                            r.bytes[at as usize..at as usize + 4]
                                .try_into()
                                .map_err(|_| E_FAIL)?,
                        );
                        if value > max_count {
                            return Err(E_INVALIDARG); // documented anti-DoS clamp
                        }
                        value
                    } else {
                        max_count
                    };
                    let base = (arg_va - arg_gpuva) + arg_offset;
                    let read = |at: u64| -> Result<u32, u64> {
                        if at + 4 > arg_len {
                            return Err(E_INVALIDARG);
                        }
                        let r = self.kind(arg_resource, |kind| match kind {
                            Kind::Resource(r) => Some(r),
                            _ => None,
                        })?;
                        Ok(u32::from_le_bytes(
                            r.bytes[at as usize..at as usize + 4]
                                .try_into()
                                .map_err(|_| E_FAIL)?,
                        ))
                    };
                    let mut generated = Vec::new();
                    for index in 0..count {
                        let record = base + u64::from(index) * u64::from(stride);
                        match arg_type {
                            0 => {
                                let instances = read(record + 4)?;
                                let start_instance = read(record + 12)?;
                                if instances == 0 || start_instance != 0 {
                                    return Err(E_NOTIMPL);
                                }
                                generated.push(Command::Draw {
                                    vertices: read(record)?,
                                    instances,
                                    start: read(record + 8)?,
                                });
                            }
                            1 => {
                                let instances = read(record + 4)?;
                                let start_instance = read(record + 16)?;
                                if instances == 0 || start_instance != 0 {
                                    return Err(E_NOTIMPL);
                                }
                                generated.push(Command::DrawIndexed {
                                    indices: read(record)?,
                                    instances,
                                    start_index: read(record + 8)?,
                                    base_vertex: read(record + 12)? as i32,
                                });
                            }
                            2 => {
                                generated.push(Command::Dispatch {
                                    x: read(record)?,
                                    y: read(record + 4)?,
                                    z: read(record + 8)?,
                                });
                            }
                            _ => return Err(E_NOTIMPL),
                        }
                    }
                    commands.splice(pc..pc, generated);
                }
                Command::Dispatch { x, y, z } => {
                    self.execute_dispatch(
                        native,
                        pso.ok_or(E_FAIL)?,
                        [x, y, z],
                        &constants,
                        &tables,
                        &direct_cbv,
                        &direct_srv,
                        &direct_uav,
                        address,
                    )?;
                }
                Command::SetGraphicsConstants {
                    index,
                    values,
                    offset,
                } => {
                    let entry = graphics_constants.entry(index).or_default();
                    let slot = offset as usize;
                    if entry.len() < slot + values.len() {
                        entry.resize(slot + values.len(), 0);
                    }
                    entry[slot..slot + values.len()].copy_from_slice(&values);
                }
                Command::VertexBuffers { start_slot, views } => {
                    for (n, view) in views.iter().enumerate() {
                        vertex_buffers.insert(start_slot + n as u32, *view);
                    }
                }
                Command::Topology(value) => topology = value,
                Command::Viewports(values) => viewport = values.first().copied(),
                Command::RenderTargets { handles, dsv } => {
                    render_targets = handles;
                    depth_target = dsv;
                }
                Command::ClearDepth {
                    handle,
                    depth,
                    stencil,
                } => {
                    self.execute_clear_depth(handle, depth, stencil)?;
                }
                Command::ClearRenderTarget { handle, color } => {
                    self.execute_clear_rt(state, handle, color)?;
                }
                Command::IndexBuffer {
                    gpuva,
                    size,
                    format,
                } => {
                    index_buffer = Some((gpuva, size, format));
                }
                Command::ScissorRects(rect) => scissor = Some(rect),
                Command::SetStencilRef(reference) => stencil_reference = reference as u8,
                Command::SetGraphicsTable { index, handle } => {
                    graphics_tables.insert(index, handle);
                }
                Command::DrawIndexed {
                    indices,
                    instances,
                    start_index,
                    base_vertex,
                } => {
                    self.execute_draw_indexed(
                        state,
                        pso.ok_or(E_FAIL)?,
                        indices,
                        instances,
                        start_index,
                        base_vertex,
                        &graphics_constants,
                        &vertex_buffers,
                        topology,
                        viewport.ok_or(E_FAIL)?,
                        &render_targets,
                        depth_target,
                        index_buffer.ok_or(E_FAIL)?,
                        scissor,
                        native,
                        stencil_reference,
                        &graphics_tables,
                    )?;
                }
                Command::Draw {
                    vertices,
                    instances,
                    start,
                } => {
                    self.execute_draw(
                        state,
                        pso.ok_or(E_FAIL)?,
                        vertices,
                        instances,
                        start,
                        &graphics_constants,
                        &vertex_buffers,
                        topology,
                        viewport.ok_or(E_FAIL)?,
                        &render_targets,
                        depth_target,
                        None,
                        scissor,
                        native,
                        stencil_reference,
                        &graphics_tables,
                    )?;
                }
                Command::CopyTexture {
                    dst_resource,
                    dst_buffer,
                    footprint,
                    src_resource,
                    src_buffer,
                    src_footprint,
                } => {
                    self.execute_copy_texture(
                        state,
                        dst_resource,
                        dst_buffer,
                        footprint,
                        src_resource,
                        src_buffer,
                        src_footprint,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Resolve a descriptor handle to its view, validating heap and type.
    fn view_at(&self, handle: u64) -> Result<(u64, u32), u64> {
        let heap_address = handle & !0xffff;
        let index = ((handle & 0xffff) / 32) as u32;
        let heap = self.kind(heap_address, |k| match k {
            Kind::Heap(h) => Some(h),
            _ => None,
        })?;
        heap.entries
            .get(&index)
            .map(|view| (view.resource, view.kind))
            .ok_or(E_INVALIDARG)
    }

    fn execute_clear_rt(
        &mut self,
        state: &Arc<ServicesState>,
        handle: u64,
        color: [f32; 4],
    ) -> Result<(), u64> {
        let (resource, _kind) = self.view_at(handle)?;
        let r = self.kind(resource, |k| match k {
            Kind::Resource(r) => Some(r),
            _ => None,
        })?;
        if r.state != STATE_RENDER_TARGET {
            return Err(E_FAIL);
        }
        if r.dimension_buffer || r.width == 0 || r.height == 0 {
            return Err(E_INVALIDARG);
        }
        let pixel: [u8; 4] = std::array::from_fn(|n| (color[n].clamp(0.0, 1.0) * 255.0) as u8);
        let count = r.width as usize * r.height as usize;
        let format = r.format;
        let bytes = pixel.repeat(count);
        self.writeback_color(state, resource, bytes, format)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_draw_indexed(
        &mut self,
        state: &Arc<ServicesState>,
        pso: u64,
        indices: u32,
        instances: u32,
        start_index: u32,
        base_vertex: i32,
        graphics_constants: &BTreeMap<u32, Vec<u32>>,
        vertex_buffers: &BTreeMap<u32, (u64, u32, u32)>,
        topology: u32,
        viewport: [f32; 6],
        render_targets: &[u64],
        depth_target: u64,
        index_buffer: (u64, u32, u32),
        scissor: Option<[i32; 4]>,
        native: bool,
        stencil_reference: u8,
        graphics_tables: &BTreeMap<u32, u64>,
    ) -> Result<(), u64> {
        let (gpuva, size, format) = index_buffer;
        let width = match format {
            42 => 4usize, // R32_UINT
            57 => 2,      // R16_UINT
            _ => return Err(E_NOTIMPL),
        };
        let resource = self.resource_by_gpuva(gpuva)?;
        let bytes = {
            let r = self.kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            // INDEX_BUFFER (0x2) is a bit inside GENERIC_READ on upload
            // heaps, so test membership rather than equality.
            if r.state & 0x2 == 0 {
                return Err(E_FAIL);
            }
            let base = (gpuva - r.gpuva) as usize;
            if size as usize > r.bytes.len().saturating_sub(base) {
                return Err(E_INVALIDARG);
            }
            r.bytes[base..base + size as usize].to_vec()
        };
        let end = start_index.checked_add(indices).ok_or(E_INVALIDARG)? as usize * width;
        if end > bytes.len() {
            return Err(E_INVALIDARG);
        }
        let mut map = Vec::with_capacity(indices as usize);
        for n in 0..indices as usize {
            let at = (start_index as usize + n) * width;
            let raw = if width == 4 {
                u32::from_le_bytes(bytes[at..at + 4].try_into().map_err(|_| E_INVALIDARG)?)
            } else {
                u32::from(bytes[at]) | u32::from(bytes[at + 1]) << 8
            };
            let shifted = i64::from(raw) + i64::from(base_vertex);
            if shifted < 0 || shifted > u32::MAX as i64 {
                return Err(E_INVALIDARG);
            }
            map.push(shifted as u32);
        }
        self.execute_draw(
            state,
            pso,
            indices,
            instances,
            0,
            graphics_constants,
            vertex_buffers,
            topology,
            viewport,
            render_targets,
            depth_target,
            Some(map),
            scissor,
            native,
            stencil_reference,
            graphics_tables,
        )
    }

    fn execute_clear_depth(&mut self, handle: u64, depth: f32, stencil: u8) -> Result<(), u64> {
        let (resource, kind) = self.view_at(handle)?;
        if kind != 4 {
            return Err(E_INVALIDARG);
        }
        let r = self.kind(resource, |k| match k {
            Kind::Resource(r) => Some(r),
            _ => None,
        })?;
        if r.state != STATE_DEPTH_WRITE || r.dimension_buffer || !matches!(r.format, 40 | 45) {
            return Err(E_FAIL);
        }
        let count = r.width as usize * r.height as usize;
        if r.bytes.len() != count * 4 {
            return Err(E_INVALIDARG);
        }
        let word = if r.format == 45 {
            // Depth24/stencil8 packs the unorm depth in the low three
            // bytes and the stencil reference in the high byte.
            (u32::from(stencil) << 24)
                | (f64::from(depth).clamp(0.0, 1.0) * f64::from(0x00ff_ffff) + 0.5).floor() as u32
        } else {
            depth.to_bits()
        };
        let bytes = word.to_le_bytes().repeat(count);
        if let Kind::Resource(r) = &mut self.live_mut(resource).ok_or(E_INVALIDARG)?.kind {
            r.bytes = bytes;
        }
        Ok(())
    }

    /// Commit logical RGBA8 color pixels to a render-target resource.
    /// Surface-backed swapchain buffers keep canonical pixels in the
    /// graphics engine; ordinary resources swizzle BGRA formats in place.
    fn writeback_color(
        &mut self,
        state: &Arc<ServicesState>,
        resource: u64,
        logical_rgba: Vec<u8>,
        format: u32,
    ) -> Result<(), u64> {
        let back_buffered = self
            .kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?
            .back_buffer
            .is_some();
        if back_buffered {
            return state
                .graphics
                .lock()
                .expect("graphics state")
                .dxgi_write_surface_frame(resource, &logical_rgba)
                .map(|_| ())
                .map_err(|_| E_FAIL);
        }
        let mut bytes = logical_rgba;
        if format == 87 {
            for pixel in bytes.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        if let Kind::Resource(r) = &mut self.live_mut(resource).ok_or(E_INVALIDARG)?.kind {
            if r.bytes.len() != bytes.len() {
                return Err(E_FAIL);
            }
            r.bytes = bytes;
        }
        Ok(())
    }

    /// Read a render target's memory-layout bytes: canonical surface pixels
    /// are swizzled for BGRA formats exactly like the in-place write path.
    fn read_color(&mut self, state: &Arc<ServicesState>, resource: u64) -> Result<Vec<u8>, u64> {
        let (back_buffered, format) = {
            let r = self.kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            (r.back_buffer.is_some(), r.format)
        };
        if back_buffered {
            let mut bytes = state
                .graphics
                .lock()
                .expect("graphics state")
                .dxgi_read_surface_frame(resource)
                .map_err(|_| E_FAIL)?;
            if format == 87 {
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
            return Ok(bytes);
        }
        Ok(self
            .kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?
            .bytes
            .clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_draw(
        &mut self,
        state: &Arc<ServicesState>,
        pso: u64,
        vertices: u32,
        instances: u32,
        start: u32,
        graphics_constants: &BTreeMap<u32, Vec<u32>>,
        vertex_buffers: &BTreeMap<u32, (u64, u32, u32)>,
        topology: u32,
        viewport: [f32; 6],
        render_targets: &[u64],
        depth_target: u64,
        index_map: Option<Vec<u32>>,
        scissor: Option<[i32; 4]>,
        native: bool,
        stencil_reference: u8,
        graphics_tables: &BTreeMap<u32, u64>,
    ) -> Result<(), u64> {
        use xenora_dxbc::interp::{
            AlphaBlend, BlendState, Compare, CullMode, DepthAttachment, DepthFormat,
            GraphicsBufferBindings, GraphicsUavBindings, RasterInputs, RasterPassOptions,
            RasterState, SamplerState, render_bound_extended_uavs, vertex_uses_system_ids,
        };
        if vertices == 0 {
            return Ok(());
        }
        if vertices > 1023 || !vertices.is_multiple_of(3) || topology != 4 {
            return Err(E_NOTIMPL);
        }
        let (
            root,
            vs_bytes,
            ps_bytes,
            elements,
            rtv_format,
            cull_mode,
            front_ccw,
            write_mask,
            num_rts,
            rtv_formats,
            depth_enable,
            depth_write,
            depth_func,
            dsv_format,
            blend_enable,
            stencil_enable,
            stencil_read_mask,
            stencil_write_mask,
            stencil_front,
            stencil_back,
        ) = {
            let pso = self.kind(pso, |kind| match kind {
                Kind::Pso(p) => Some(p),
                _ => None,
            })?;
            if pso.compute {
                return Err(E_INVALIDARG);
            }
            (
                pso.root,
                pso.vs.clone(),
                pso.ps.clone(),
                pso.input_elements.clone(),
                pso.rtv_format,
                pso.cull_mode,
                pso.front_ccw,
                pso.write_mask,
                pso.num_rts,
                pso.rtv_formats,
                pso.depth_enable,
                pso.depth_write,
                pso.depth_func,
                pso.dsv_format,
                pso.blend_enable,
                pso.stencil_enable,
                pso.stencil_read_mask,
                pso.stencil_write_mask,
                pso.stencil_front,
                pso.stencil_back,
            )
        };
        let signature = self
            .kind(root, |kind| match kind {
                Kind::RootSig(sig) => Some(sig),
                _ => None,
            })?
            .clone();
        // Descriptor tables bind the pixel-shader texture and its sampler.
        // Each range resolves against the self-describing heap handle; one
        // texture and one sampler are the bounded shape of this slice.
        let mut texture_input: Option<xenora_dxbc::interp::Texture> = None;
        let mut sampler_state: Option<(u32, u32, u32)> = None;
        for (index, parameter) in signature.parameters.iter().enumerate() {
            let Binding::Table(ranges) = &parameter.binding else {
                continue;
            };
            let handle = graphics_tables
                .get(&(index as u32))
                .copied()
                .ok_or(E_FAIL)?;
            for range in ranges {
                let heap_address = handle & !0xffff;
                let base_index = ((handle & 0xffff) / 32) as u32;
                let entries: Vec<View> = {
                    let heap = self.kind(heap_address, |k| match k {
                        Kind::Heap(h) => Some(h),
                        _ => None,
                    })?;
                    (0..range.count)
                        .filter_map(|n| heap.entries.get(&(base_index + n)).cloned())
                        .collect()
                };
                if entries.len() != range.count as usize {
                    return Err(E_FAIL);
                }
                for view in entries {
                    if let Some(modes) = view.sampler_modes {
                        if sampler_state.is_some() {
                            return Err(E_NOTIMPL);
                        }
                        sampler_state = Some(modes);
                        continue;
                    }
                    let r = self.kind(view.resource, |k| match k {
                        Kind::Resource(r) => Some(r),
                        _ => None,
                    })?;
                    if view.kind != 0 || r.dimension_buffer {
                        return Err(E_NOTIMPL);
                    }
                    // Pixel-shader textures must hold the SRV state bit.
                    if r.state & STATE_PIXEL_SRV == 0 {
                        return Err(E_FAIL);
                    }
                    if r.format != 28
                        || r.bytes.len() != (r.width * u64::from(r.height) * 4) as usize
                    {
                        return Err(E_NOTIMPL); // RGBA8 textures only
                    }
                    if texture_input.is_some() {
                        return Err(E_NOTIMPL);
                    }
                    texture_input = Some(xenora_dxbc::interp::Texture {
                        width: r.width as usize,
                        height: r.height as usize,
                        rgba8: r.bytes.clone(),
                    });
                }
            }
        }
        // Microsoft Learn documents the pipeline render-target count as the
        // number of outputs written; extra bound targets are inactive and
        // writes to unbound slots are discarded, never an error.
        let active_rts = render_targets.len().min(num_rts as usize);
        // Resolve every render target slot: each must be a view onto a
        // texture in the documented RENDER_TARGET state whose format
        // matches the pipeline slot, and all targets share one extent.
        let mut rt_resources = Vec::with_capacity(render_targets.len());
        let mut rt_formats = Vec::with_capacity(render_targets.len());
        let mut width = 0usize;
        let mut height = 0usize;
        for (slot, (handle, &slot_rtv_format)) in render_targets
            .iter()
            .take(active_rts)
            .zip(rtv_formats.iter())
            .enumerate()
        {
            let (resource, _) = self.view_at(*handle)?;
            let r = self.kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            if r.state != STATE_RENDER_TARGET {
                return Err(E_FAIL);
            }
            if r.dimension_buffer || r.width == 0 || r.width > 512 || r.height > 512 {
                return Err(E_INVALIDARG);
            }
            if r.format != slot_rtv_format {
                return Err(E_INVALIDARG);
            }
            if slot == 0 {
                width = r.width as usize;
                height = r.height as usize;
            } else if r.width as usize != width || r.height as usize != height {
                return Err(E_INVALIDARG);
            }
            rt_resources.push(resource);
            rt_formats.push(r.format);
        }
        let _ = rtv_format; // slot-zero format now validated per target
        // Gather input-assembler streams: signature register zero is the
        // position stream, register one the auxiliary stream.
        let container = xenora_dxbc::container::Container::parse(&vs_bytes).map_err(|_| E_FAIL)?;
        let vs_inputs = container.input_signature().map_err(|_| E_FAIL)?;
        let count = vertices as usize;
        let mut streams = [
            vec![[0.0f32, 0.0, 0.0, 1.0]; count],
            vec![[0.0f32, 0.0, 0.0, 1.0]; count],
        ];
        if elements.len() > 2 {
            return Err(E_NOTIMPL);
        }
        for element in &elements {
            let input = vs_inputs
                .iter()
                .find(|input| {
                    input.system_value == 0
                        && input.semantic_index == element.semantic_index
                        && input.name.eq_ignore_ascii_case(&element.semantic)
                })
                .ok_or(E_INVALIDARG)?;
            let stream = streams.get_mut(input.register as usize).ok_or(E_NOTIMPL)?;
            let width_bytes = match element.format {
                2 => 16usize,
                6 => 12,
                16 => 8,
                28 | 41 | 42 => 4,
                _ => return Err(E_NOTIMPL),
            };
            let (gpuva, size, stride) = *vertex_buffers.get(&element.slot).ok_or(E_INVALIDARG)?;
            if stride as usize != 0 && (stride as usize) < element.offset as usize + width_bytes {
                return Err(E_INVALIDARG);
            }
            let vb_resource = self.resource_by_gpuva(gpuva)?;
            let data = {
                let r = self.kind(vb_resource, |k| match k {
                    Kind::Resource(r) => Some(r),
                    _ => None,
                })?;
                let base = (gpuva - r.gpuva) as usize;
                if size as usize > r.bytes.len().saturating_sub(base) {
                    return Err(E_INVALIDARG);
                }
                r.bytes[base..base + size as usize].to_vec()
            };
            for (out, n) in stream.iter_mut().zip(0..count) {
                let vertex = match &index_map {
                    Some(map) => *map.get(n).ok_or(E_INVALIDARG)? as usize,
                    None => start as usize + n,
                };
                let offset = vertex
                    .checked_mul(stride as usize)
                    .and_then(|v| v.checked_add(element.offset as usize))
                    .ok_or(E_INVALIDARG)?;
                let bytes = data.get(offset..offset + width_bytes).ok_or(E_INVALIDARG)?;
                let mut value = [0.0f32, 0.0, 0.0, 1.0];
                match element.format {
                    2 | 6 | 16 | 41 => {
                        let components = width_bytes / 4;
                        for (c, chunk) in
                            bytes.as_chunks::<4>().0.iter().take(components).enumerate()
                        {
                            value[c] = f32::from_bits(u32::from_le_bytes(*chunk));
                        }
                    }
                    28 => {
                        for (c, byte) in bytes.iter().take(4).enumerate() {
                            value[c] = f32::from(*byte) / 255.0;
                        }
                    }
                    42 => {
                        value[0] = f32::from_bits(u32::from_le_bytes(
                            bytes[0..4].try_into().expect("uint"),
                        ));
                        value[3] = 1.0;
                    }
                    _ => return Err(E_NOTIMPL),
                }
                *out = value;
            }
        }
        // Vertex constants arrive through the graphics root constants, per
        // the root signature parameters in order.
        let mut cbv_words: Vec<u32> = Vec::new();
        for (index, parameter) in signature.parameters.iter().enumerate() {
            if let crate::root_signature_codec::Binding::Constants { count, .. } =
                &parameter.binding
            {
                let bound = graphics_constants
                    .get(&(index as u32))
                    .cloned()
                    .unwrap_or_default();
                cbv_words.extend(bound.iter().take(*count as usize));
                while cbv_words.len() < *count as usize {
                    cbv_words.push(0);
                }
            }
        }
        // Stage every render target's current contents; BGRA targets
        // swizzle into the canonical RGBA ordering the raster expects.
        let mut color_inputs: Vec<Vec<u8>> = Vec::with_capacity(rt_resources.len());
        for (&resource, &slot_format) in rt_resources.iter().zip(rt_formats.iter()) {
            let r = self.kind(resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            let mut bytes = r.bytes.clone();
            if slot_format == 87 {
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
            color_inputs.push(bytes);
        }
        let color = color_inputs[0].clone();
        let depth_state = if depth_enable {
            if depth_target == 0 {
                return Err(E_FAIL);
            }
            let (depth_resource, kind) = self.view_at(depth_target)?;
            if kind != 4 {
                return Err(E_INVALIDARG);
            }
            let r = self.kind(depth_resource, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            if r.state != STATE_DEPTH_WRITE {
                return Err(E_FAIL);
            }
            if r.dimension_buffer
                || !matches!(r.format, 40 | 45)
                || r.format != dsv_format
                || r.width as usize != width
                || r.height as usize != height
            {
                return Err(E_INVALIDARG);
            }
            Some((depth_resource, r.bytes.clone()))
        } else {
            None
        };
        let depth_words_ref: Vec<u32> = match &depth_state {
            Some((_, bytes)) => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect(),
            None => Vec::new(),
        };
        let vs_early = container.shader().map_err(|_| E_FAIL)?;
        let uses_ids = vertex_uses_system_ids(&vs_early).map_err(|_| E_FAIL)?;
        // Expand the gathered streams per instance, following the d3d11
        // runtime: positions repeat per instance and system ids carry
        // (vertex index, instance) pairs when the shader reads them.
        let total_vertices = count.checked_mul(instances as usize).ok_or(E_INVALIDARG)?;
        let mut positions = Vec::with_capacity(total_vertices);
        let mut auxiliary_expanded = Vec::with_capacity(total_vertices);
        let mut system_ids = if uses_ids {
            Some(Vec::with_capacity(total_vertices))
        } else {
            None
        };
        for instance in 0..instances {
            positions.extend_from_slice(&streams[0]);
            auxiliary_expanded.extend_from_slice(&streams[1]);
            if let Some(metadata) = &mut system_ids {
                for n in 0..count {
                    let vertex = match &index_map {
                        Some(map) => *map.get(n).ok_or(E_INVALIDARG)?,
                        None => start + n as u32,
                    };
                    metadata.push([vertex, instance]);
                }
            }
        }
        let inputs = RasterInputs {
            vertices: &positions,
            auxiliary: &auxiliary_expanded,
            vertex_cbv: &cbv_words,
            extent: [width, height],
            color: &color,
            depth: depth_state.as_ref().map(|_| DepthAttachment {
                format: if dsv_format == 45 {
                    DepthFormat::D24UnormS8
                } else {
                    DepthFormat::D32Float
                },
                words: &depth_words_ref,
            }),
            texture: texture_input.as_ref(),
        };
        let cull = match cull_mode {
            1 => CullMode::None,
            2 => CullMode::Front,
            3 => CullMode::Back,
            _ => return Err(E_INVALIDARG),
        };
        let compare = match depth_func {
            1 => Some(Compare::Never),
            2 => Some(Compare::Less),
            3 => Some(Compare::Equal),
            4 => Some(Compare::LessEqual),
            5 => Some(Compare::Greater),
            6 => Some(Compare::NotEqual),
            7 => Some(Compare::GreaterEqual),
            8 => Some(Compare::Always),
            _ => None,
        };
        let stencil_state = if stencil_enable {
            let face = |ops: [u32; 4]| {
                let op = |value: u32| match value {
                    1 => xenora_dxbc::interp::StencilOp::Keep,
                    2 => xenora_dxbc::interp::StencilOp::Zero,
                    3 => xenora_dxbc::interp::StencilOp::Replace,
                    4 => xenora_dxbc::interp::StencilOp::IncrementSaturate,
                    5 => xenora_dxbc::interp::StencilOp::DecrementSaturate,
                    6 => xenora_dxbc::interp::StencilOp::Invert,
                    7 => xenora_dxbc::interp::StencilOp::Increment,
                    _ => xenora_dxbc::interp::StencilOp::Decrement,
                };
                xenora_dxbc::interp::StencilFace {
                    fail: op(ops[0]),
                    depth_fail: op(ops[1]),
                    pass: op(ops[2]),
                    compare: match ops[3] {
                        1 => Compare::Never,
                        2 => Compare::Less,
                        3 => Compare::Equal,
                        4 => Compare::LessEqual,
                        5 => Compare::Greater,
                        6 => Compare::NotEqual,
                        7 => Compare::GreaterEqual,
                        _ => Compare::Always,
                    },
                }
            };
            Some(xenora_dxbc::interp::StencilState {
                reference: stencil_reference,
                read_mask: stencil_read_mask,
                write_mask: stencil_write_mask,
                front: face(stencil_front),
                back: face(stencil_back),
            })
        } else {
            None
        };
        let raster = RasterState {
            viewport,
            scissor,
            cull,
            front_counter_clockwise: front_ccw,
            depth_compare: if depth_enable { compare } else { None },
            depth_write: depth_enable && depth_write,
            blend: BlendState {
                enabled: blend_enable,
                write_mask,
                alpha: if blend_enable {
                    AlphaBlend::SrcAlphaInvSrcAlpha
                } else {
                    AlphaBlend::OneZero
                },
            },
            sampler: {
                let (filter, address_u, address_v) = sampler_state.unwrap_or((0, 3, 3));
                let filter = match filter {
                    0 => xenora_dxbc::interp::Filter::Point,
                    0x15 => xenora_dxbc::interp::Filter::Linear,
                    _ => return Err(E_NOTIMPL),
                };
                let address = |mode: u32| match mode {
                    1 => Ok(xenora_dxbc::interp::AddressMode::Wrap),
                    3 => Ok(xenora_dxbc::interp::AddressMode::Clamp),
                    _ => Err(E_NOTIMPL),
                };
                SamplerState {
                    filter,
                    address_u: address(address_u)?,
                    address_v: address(address_v)?,
                }
            },
        };
        let vs = vs_early;
        let ps_container =
            xenora_dxbc::container::Container::parse(&ps_bytes).map_err(|_| E_FAIL)?;
        let ps = ps_container.shader().map_err(|_| E_FAIL)?;
        // Targets beyond the first ride the documented MRT channels;
        // independent blend is not yet implemented, so every additional
        // slot reuses the shared blend state.
        let additional_colors: Vec<&[u8]> = color_inputs[1..]
            .iter()
            .map(|bytes| bytes.as_slice())
            .collect();
        let additional_blends: Vec<BlendState> = vec![raster.blend; additional_colors.len()];
        let (mrt_result, _) = render_bound_extended_uavs(
            &vs,
            &ps,
            &inputs,
            &raster,
            RasterPassOptions {
                stencil: stencil_state,
                ids: system_ids.as_deref(),
                additional_colors: &additional_colors,
                additional_blends: &additional_blends,
                ..Default::default()
            },
            None,
            &GraphicsBufferBindings::default(),
            &GraphicsUavBindings::default(),
        )
        .map_err(|error| {
            eprintln!("D3D12 raster refused: {error}");
            E_FAIL
        })?;
        let result_color = mrt_result.colors.first().cloned().ok_or(E_FAIL)?;
        if native && let Some(execute) = self.backend.clone() {
            let source = xenora_dxbc::msl::graphics_msl_bound_with_stage_uavs(
                &vs,
                &ps,
                (instances > 1).then_some(count),
                &[Default::default(); 8],
                &[Default::default(); 8],
                false,
                [0; 8],
                [0; 8],
                [0; 8],
            )
            .map_err(|_| E_INVALIDARG)?;
            let request = Execution::DrawMrt {
                source: &source,
                instance_count: instances as usize,
                wireframe: false,
                inputs: &inputs,
                state: &raster,
                additional_colors: &additional_colors,
                additional_blends: &additional_blends,
                stencil: stencil_state,
                mip_levels: &[],
                mip_filter: xenora_dxbc::interp::Filter::Point,
                shadow: None,
                writes_depth: xenora_dxbc::interp::pixel_writes_depth(&ps).map_err(|_| E_FAIL)?,
                depth_bias: None,
                system_ids: system_ids.as_deref(),
            };
            let agrees = |actual: &xenora_dxbc::interp::MrtRasterResult| {
                actual.colors == mrt_result.colors
                    && actual.depth == mrt_result.depth
                    && actual.visible_fragments == mrt_result.visible_fragments
            };
            match execute(request) {
                Ok(ExecutionResult::DrawMrt(gpu)) if agrees(&gpu) => {}
                Ok(ExecutionResult::DrawMrt(_)) => {
                    eprintln!("D3D12 Metal raster disagreed with the CPU reference");
                    return Err(E_FAIL);
                }
                Ok(_) => return Err(E_FAIL),
                Err(error) => {
                    eprintln!("D3D12 native Metal execution failed: {error}");
                    return Err(E_FAIL);
                }
            }
        }
        for (slot, (&resource, &slot_format)) in
            rt_resources.iter().zip(rt_formats.iter()).enumerate()
        {
            let slot_color = if slot == 0 {
                result_color.clone()
            } else {
                mrt_result.colors.get(slot).cloned().ok_or(E_FAIL)?
            };
            self.writeback_color(state, resource, slot_color, slot_format)?;
        }
        if let (Some((depth_resource, _)), Some(out_words)) = (depth_state, mrt_result.depth) {
            let bytes: Vec<u8> = out_words
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect();
            if let Kind::Resource(r) = &mut self.live_mut(depth_resource).ok_or(E_INVALIDARG)?.kind
            {
                if r.bytes.len() != bytes.len() {
                    return Err(E_FAIL);
                }
                r.bytes = bytes;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_copy_texture(
        &mut self,
        state: &Arc<ServicesState>,
        dst_resource: u64,
        dst_buffer: bool,
        footprint: (u64, u32, u32, u32),
        src_resource: u64,
        src_buffer: bool,
        src_footprint: (u64, u32, u32, u32),
    ) -> Result<(), u64> {
        // Bounded to full copies between a tightly packed texture and a
        // linear buffer footprint with the documented 256-byte row pitch.
        if dst_buffer == src_buffer {
            return Err(E_NOTIMPL);
        }
        let (texture, buffer, pitch, width, height, to_buffer) = if dst_buffer {
            let (offset, w, h, row_pitch) = footprint;
            let _ = src_footprint;
            (src_resource, dst_resource, (offset, row_pitch), w, h, true)
        } else {
            let (offset, w, h, row_pitch) = src_footprint;
            (dst_resource, src_resource, (offset, row_pitch), w, h, false)
        };
        let (tw, th, tex_state) = {
            let r = self.kind(texture, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            if r.dimension_buffer {
                return Err(E_INVALIDARG);
            }
            (r.width as usize, r.height as usize, r.state)
        };
        if width as usize != tw || height as usize != th {
            return Err(E_NOTIMPL);
        }
        let required = if to_buffer {
            STATE_COPY_SOURCE
        } else {
            STATE_COPY_DEST
        };
        if tex_state != required {
            return Err(E_FAIL);
        }
        let (offset, row_pitch) = pitch;
        let row_bytes = tw * 4;
        if row_pitch as usize != 0 && (row_pitch as usize) < row_bytes {
            return Err(E_INVALIDARG);
        }
        let pitch = if row_pitch == 0 {
            row_bytes
        } else {
            row_pitch as usize
        };
        let texture_bytes = self.read_color(state, texture)?;
        let total = offset as usize + pitch * th.max(1);
        let buffer_len = {
            let r = self.kind(buffer, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            if !r.dimension_buffer {
                return Err(E_INVALIDARG);
            }
            r.bytes.len()
        };
        if total > buffer_len + pitch - row_bytes && th > 0 {
            // The last row carries no padding.
            if offset as usize + pitch * (th - 1) + row_bytes > buffer_len {
                return Err(E_INVALIDARG);
            }
        }
        let buffer_bytes = {
            let r = self.kind(buffer, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            r.bytes.clone()
        };
        let mut texture_out = texture_bytes.clone();
        let mut buffer_out = buffer_bytes.clone();
        for row in 0..th {
            let tex_at = row * row_bytes;
            let buf_at = offset as usize + row * pitch;
            if to_buffer {
                let end = buf_at + row_bytes;
                if end > buffer_out.len() {
                    return Err(E_INVALIDARG);
                }
                buffer_out[buf_at..end].copy_from_slice(&texture_bytes[tex_at..tex_at + row_bytes]);
            } else {
                let end = buf_at + row_bytes;
                if end > buffer_bytes.len() {
                    return Err(E_INVALIDARG);
                }
                texture_out[tex_at..tex_at + row_bytes].copy_from_slice(&buffer_bytes[buf_at..end]);
            }
        }
        let surface_backed = self
            .kind(texture, |k| match k {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?
            .back_buffer
            .is_some();
        if surface_backed {
            // Copying into a swapchain back buffer is outside the bounded
            // slice; presentation content comes from rendering and clears.
            return Err(E_NOTIMPL);
        }
        if let Kind::Resource(r) = &mut self.live_mut(texture).ok_or(E_INVALIDARG)?.kind {
            r.bytes = texture_out;
        }
        if let Kind::Resource(r) = &mut self.live_mut(buffer).ok_or(E_INVALIDARG)?.kind {
            r.bytes = buffer_out;
        }
        Ok(())
    }

    fn copy_bytes(
        &mut self,
        state: &Arc<ServicesState>,
        dst: u64,
        dst_offset: u64,
        src: u64,
        src_offset: u64,
        size: u64,
    ) -> Result<(), u64> {
        if size > 64 * 1024 * 1024 {
            return Err(E_INVALIDARG);
        }
        // Barrier validation: destination must admit write, source read.
        let dst_state = self
            .kind(dst, |kind| match kind {
                Kind::Resource(r) => Some(r),
                _ => None,
            })
            .map_err(|_| E_INVALIDARG)?
            .state;
        let src_state = self
            .kind(src, |kind| match kind {
                Kind::Resource(r) => Some(r),
                _ => None,
            })
            .map_err(|_| E_INVALIDARG)?
            .state;
        if dst_state & STATE_COPY_DEST == 0 && dst_state != STATE_COPY_DEST {
            // Common or copy-dest only; anything else is a barrier violation.
            if dst_state != STATE_COMMON {
                return Err(E_FAIL);
            }
        }
        if src_state & STATE_COPY_SOURCE == 0
            && src_state != STATE_COPY_SOURCE
            && src_state != STATE_COMMON
            && src_state & STATE_GENERIC_READ != STATE_GENERIC_READ
        {
            return Err(E_FAIL);
        }
        let src_bytes = {
            let resource = self.kind(src, |kind| match kind {
                Kind::Resource(r) => Some(r),
                _ => None,
            })?;
            let source = if resource.back_buffer.is_some() {
                self.read_color(state, src)?
            } else {
                resource.bytes.clone()
            };
            let start = src_offset as usize;
            let end = start.checked_add(size as usize).ok_or(E_INVALIDARG)?;
            source.get(start..end).ok_or(E_INVALIDARG)?.to_vec()
        };
        if self
            .kind(dst, |kind| match kind {
                Kind::Resource(r) => Some(r),
                _ => None,
            })
            .map_err(|_| E_INVALIDARG)?
            .back_buffer
            .is_some()
        {
            return Err(E_NOTIMPL);
        }
        let dst_resource = match self.live_mut(dst).map(|object| &mut object.kind) {
            Some(Kind::Resource(r)) => r,
            _ => return Err(E_INVALIDARG),
        };
        let start = dst_offset as usize;
        let end = start.checked_add(src_bytes.len()).ok_or(E_INVALIDARG)?;
        if end > dst_resource.bytes.len() {
            return Err(E_INVALIDARG);
        }
        dst_resource.bytes[start..end].copy_from_slice(&src_bytes);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_dispatch(
        &mut self,
        native: bool,
        pso: u64,
        groups: [u32; 3],
        constants: &BTreeMap<u32, Vec<u32>>,
        tables: &BTreeMap<u32, u64>,
        direct_cbv: &BTreeMap<u32, u64>,
        direct_srv: &BTreeMap<u32, u64>,
        direct_uav: &BTreeMap<u32, u64>,
        list_address: u64,
    ) -> Result<(), u64> {
        let (root, shader_bytes) = {
            let pso = self.kind(pso, |kind| match kind {
                Kind::Pso(p) => Some(p),
                _ => None,
            })?;
            if !pso.compute {
                return Err(E_INVALIDARG);
            }
            (pso.root, pso.shader.clone())
        };
        let signature = self
            .kind(root, |kind| match kind {
                Kind::RootSig(sig) => Some(sig),
                _ => None,
            })?
            .clone();
        // Bind apertures per the root signature parameters, in order.
        let mut constant_words: Vec<u32> = Vec::new();
        let mut srv_words: Vec<u32> = Vec::new();
        let mut uav_words: Vec<u32> = Vec::new();
        let mut uav_resource: Option<u64> = None;
        for (index, parameter) in signature.parameters.iter().enumerate() {
            let index = index as u32;
            match &parameter.binding {
                Binding::Constants { count, .. } => {
                    let bound = constants.get(&index).cloned().unwrap_or_default();
                    constant_words.extend(bound.iter().take(*count as usize));
                    while constant_words.len() < *count as usize {
                        constant_words.push(0);
                    }
                }
                Binding::Descriptor { kind, .. } => {
                    let gpuva = match kind {
                        2 => direct_cbv.get(&index).copied(),
                        3 => direct_srv.get(&index).copied(),
                        _ => direct_uav.get(&index).copied(),
                    };
                    if let Some(gpuva) = gpuva {
                        let resource_address = self.resource_by_gpuva(gpuva)?;
                        let (bytes, base) = {
                            let r = self.kind(resource_address, |k| match k {
                                Kind::Resource(r) => Some(r),
                                _ => None,
                            })?;
                            let offset = (gpuva - r.gpuva) as usize;
                            let words: Vec<u32> = r
                                .bytes
                                .get(offset..)
                                .ok_or(E_INVALIDARG)?
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                .collect();
                            (words, resource_address)
                        };
                        let _ = base;
                        match kind {
                            3 => srv_words = bytes,
                            2 => constant_words = bytes,
                            _ => {
                                uav_words = bytes;
                                uav_resource = Some(resource_address);
                            }
                        }
                    }
                }
                Binding::Table(ranges) => {
                    let handle = tables.get(&index).copied().ok_or(E_FAIL)?;
                    for range in ranges {
                        let heap_address = handle & !0xffff;
                        let base_index = ((handle & 0xffff) / 32) as u32;
                        let entries: Vec<View> = {
                            let heap = self.kind(heap_address, |k| match k {
                                Kind::Heap(h) => Some(h),
                                _ => None,
                            })?;
                            (0..range.count)
                                .filter_map(|n| heap.entries.get(&(base_index + n)).cloned())
                                .collect()
                        };
                        if entries.len() != range.count as usize {
                            return Err(E_FAIL);
                        }
                        for view in entries {
                            let words = {
                                let r = self.kind(view.resource, |k| match k {
                                    Kind::Resource(r) => Some(r),
                                    _ => None,
                                })?;
                                // Barrier validation per role.
                                if view.kind == 2 && r.state & STATE_UNORDERED_ACCESS == 0 {
                                    return Err(E_FAIL);
                                }
                                if view.kind == 0
                                    && r.state & (STATE_NON_PIXEL_SRV | STATE_PIXEL_SRV) == 0
                                {
                                    return Err(E_FAIL);
                                }
                                r.bytes
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                    .collect::<Vec<u32>>()
                            };
                            match view.kind {
                                1 => constant_words = words,
                                0 => srv_words = words,
                                _ => {
                                    uav_words = words;
                                    uav_resource = Some(view.resource);
                                }
                            }
                        }
                    }
                }
            }
        }
        let shader = xenora_dxbc::container::Container::parse(&shader_bytes)
            .and_then(|c| c.shader())
            .map_err(|_| E_INVALIDARG)?;
        let result = xenora_dxbc::interp::execute_compute_bound(
            &shader,
            &constant_words,
            &srv_words,
            &uav_words,
            groups,
        )
        .map_err(|_| E_FAIL)?;
        // Native Metal execution is validated against the CPU reference
        // before anything commits: disagreement fails the dispatch rather
        // than trusting the GPU silently.
        if native && let Some(execute) = self.backend.clone() {
            let group = shader.thread_group_size().ok_or(E_INVALIDARG)?;
            if group[1..] != [1, 1] || group[0] == 0 {
                return Err(E_NOTIMPL);
            }
            let source = xenora_dxbc::msl::compute_msl_bound(
                &shader,
                constant_words.len(),
                srv_words.len(),
                uav_words.len(),
                groups,
            )
            .map_err(|_| E_INVALIDARG)?;
            match execute(Execution::Compute {
                source: &source,
                constants: &constant_words,
                structured: &srv_words,
                initial_uav: &uav_words,
                group_width: group[0] as usize,
                groups: groups[0] as usize,
            }) {
                Ok(ExecutionResult::Compute(gpu)) if gpu == result => {}
                Ok(_) => {
                    eprintln!("D3D12 Metal compute disagreed with the CPU reference");
                    return Err(E_FAIL);
                }
                Err(error) => {
                    eprintln!("D3D12 native Metal execution failed: {error}");
                    return Err(E_FAIL);
                }
            }
        }
        if let Some(uav) = uav_resource {
            let mut bytes = Vec::with_capacity(result.len() * 4);
            for word in result {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            if let Kind::Resource(r) = &mut self.live_mut(uav).ok_or(E_INVALIDARG)?.kind {
                let end = bytes.len().min(r.bytes.len());
                r.bytes[..end].copy_from_slice(&bytes[..end]);
            }
        }
        let _ = list_address;
        Ok(())
    }

    fn cmdlist_invoke(
        &mut self,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
        this: u64,
        cpu: &CpuState,
    ) -> Result<u64, u64> {
        // Everything except Close/Reset/GetType requires recording state.
        let open_check = || -> Result<(), u64> {
            match self.kind(this, |kind| match kind {
                Kind::CmdList(c) => Some(c),
                _ => None,
            }) {
                Ok(list) if !list.closed => Ok(()),
                Ok(_) => Err(E_FAIL),
                Err(error) => Err(error),
            }
        };
        // Bundle legality, exactly as Microsoft Learn documents: a bundle
        // cannot record barriers, render-target binding, clears, copies,
        // viewport or scissor state, and cannot nest another bundle.
        const BUNDLE_FORBIDDEN: &[&str] = &[
            "ResourceBarrier",
            "OMSetRenderTargets",
            "ClearRenderTargetView",
            "ClearDepthStencilView",
            "ClearUnorderedAccessViewUint",
            "ClearUnorderedAccessViewFloat",
            "CopyBufferRegion",
            "CopyResource",
            "CopyTextureRegion",
            "CopyTiles",
            "RSSetViewports",
            "RSSetScissorRects",
            "ExecuteBundle",
        ];
        let bundle_check = |method: &str| -> Result<(), u64> {
            if !BUNDLE_FORBIDDEN.contains(&method) {
                return Ok(());
            }
            match self.kind(this, |kind| match kind {
                Kind::CmdList(c) => Some(c),
                _ => None,
            }) {
                Ok(list) if list.bundle => Err(E_INVALIDARG),
                _ => Ok(()),
            }
        };
        macro_rules! push {
            ($command:expr) => {{
                open_check()?;
                if let Kind::CmdList(list) = &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind {
                    list.commands.push($command);
                }
                Ok(S_OK)
            }};
        }
        bundle_check(method)?;
        match method {
            "GetType" => Ok(0),
            "Close" => {
                if let Kind::CmdList(list) = &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind {
                    list.closed = true;
                }
                Ok(S_OK)
            }
            "Reset" => {
                // (allocator, initialPso)
                let allocator = arg(args, memory, 1)?;
                let pso = arg(args, memory, 2)?;
                self.kind(allocator, |kind| match kind {
                    Kind::Allocator(a) => Some(a),
                    _ => None,
                })?;
                if let Kind::CmdList(list) = &mut self.live_mut(this).ok_or(E_INVALIDARG)?.kind {
                    list.closed = false;
                    list.commands.clear();
                    list.allocator = allocator;
                    list.pso = if pso != 0 { Some(pso) } else { None };
                    list.constants.clear();
                    list.tables.clear();
                }
                if let Kind::Allocator(alloc) =
                    &mut self.live_mut(allocator).ok_or(E_INVALIDARG)?.kind
                {
                    alloc.in_use = true;
                }
                Ok(S_OK)
            }
            "SetPipelineState" => push!(Command::SetPipeline(arg(args, memory, 1)?)),
            "SetComputeRoot32BitConstant" => push!(Command::SetConstant {
                index: arg(args, memory, 1)? as u32,
                value: arg(args, memory, 2)? as u32,
                offset: arg(args, memory, 3)? as u32,
            }),
            "SetComputeRoot32BitConstants" => {
                let index = arg(args, memory, 1)? as u32;
                let count = arg(args, memory, 2)? as usize;
                let data = arg(args, memory, 3)?;
                let offset = arg(args, memory, 4)? as u32;
                if count > 64 || data == 0 {
                    return Err(E_INVALIDARG);
                }
                let mut values = Vec::with_capacity(count);
                for n in 0..count {
                    values.push(
                        memory
                            .read_u32(data + n as u64 * 4)
                            .map_err(|_| E_POINTER)?,
                    );
                }
                push!(Command::SetConstants {
                    index,
                    values,
                    offset,
                })
            }
            "SetComputeRootDescriptorTable" => push!(Command::SetTable {
                index: arg(args, memory, 1)? as u32,
                handle: arg(args, memory, 2)?,
            }),
            "SetGraphicsRootDescriptorTable" => push!(Command::SetGraphicsTable {
                index: arg(args, memory, 1)? as u32,
                handle: arg(args, memory, 2)?,
            }),
            "SetComputeRootConstantBufferView" => push!(Command::SetDirect {
                kind: 1,
                index: arg(args, memory, 1)? as u32,
                gpuva: arg(args, memory, 2)?,
            }),
            "SetComputeRootShaderResourceView" => push!(Command::SetDirect {
                kind: 2,
                index: arg(args, memory, 1)? as u32,
                gpuva: arg(args, memory, 2)?,
            }),
            "SetComputeRootUnorderedAccessView" => push!(Command::SetDirect {
                kind: 3,
                index: arg(args, memory, 1)? as u32,
                gpuva: arg(args, memory, 2)?,
            }),
            "Dispatch" => push!(Command::Dispatch {
                x: arg(args, memory, 1)? as u32,
                y: arg(args, memory, 2)? as u32,
                z: arg(args, memory, 3)? as u32,
            }),
            "ResourceBarrier" => {
                let count = arg(args, memory, 1)? as usize;
                let array = arg(args, memory, 2)?;
                if count == 0 || count > 32 || array == 0 {
                    return Err(E_INVALIDARG);
                }
                let mut transitions = Vec::new();
                for n in 0..count {
                    // D3D12_RESOURCE_BARRIER: type u32(0 transition), flags,
                    // then transition {resource, subresource, before, after}.
                    let base = array + n as u64 * 32;
                    let kind = memory.read_u32(base).map_err(|_| E_POINTER)?;
                    if kind != 0 {
                        continue; // UAV/aliasing barriers are admitted no-ops here.
                    }
                    let resource = memory.read_u64(base + 8).map_err(|_| E_POINTER)?;
                    let before = memory.read_u32(base + 20).map_err(|_| E_POINTER)?;
                    let after = memory.read_u32(base + 24).map_err(|_| E_POINTER)?;
                    transitions.push((resource, before, after));
                }
                push!(Command::Barrier(transitions))
            }
            "CopyBufferRegion" => push!(Command::CopyBuffer {
                dst: arg(args, memory, 1)?,
                dst_offset: arg(args, memory, 2)?,
                src: arg(args, memory, 3)?,
                src_offset: arg(args, memory, 4)?,
                size: arg(args, memory, 5)?,
            }),
            "CopyResource" => push!(Command::CopyResource {
                dst: arg(args, memory, 1)?,
                src: arg(args, memory, 2)?,
            }),
            "SetGraphicsRootSignature" | "SetComputeRootSignature" => {
                push!(Command::SetComputeRoot(arg(args, memory, 1)?))
            }
            "SetGraphicsRoot32BitConstants" => {
                let index = arg(args, memory, 1)? as u32;
                let count = arg(args, memory, 2)? as usize;
                let data = arg(args, memory, 3)?;
                let offset = arg(args, memory, 4)? as u32;
                if count > 64 || data == 0 {
                    return Err(E_INVALIDARG);
                }
                let mut values = Vec::with_capacity(count);
                for n in 0..count {
                    values.push(
                        memory
                            .read_u32(data + n as u64 * 4)
                            .map_err(|_| E_POINTER)?,
                    );
                }
                push!(Command::SetGraphicsConstants {
                    index,
                    values,
                    offset,
                })
            }
            "IASetVertexBuffers" => {
                let start_slot = arg(args, memory, 1)? as u32;
                let count = arg(args, memory, 2)? as usize;
                let array = arg(args, memory, 3)?;
                if count > 8 || (count > 0 && array == 0) {
                    return Err(E_INVALIDARG);
                }
                let mut views = Vec::with_capacity(count);
                for n in 0..count {
                    // D3D12_VERTEX_BUFFER_VIEW: GPUVA u64, size u32, stride u32.
                    let base = array + n as u64 * 16;
                    views.push((
                        memory.read_u64(base).map_err(|_| E_POINTER)?,
                        memory.read_u32(base + 8).map_err(|_| E_POINTER)?,
                        memory.read_u32(base + 12).map_err(|_| E_POINTER)?,
                    ));
                }
                push!(Command::VertexBuffers { start_slot, views })
            }
            "IASetPrimitiveTopology" => push!(Command::Topology(arg(args, memory, 1)? as u32)),
            "OMSetStencilRef" => push!(Command::SetStencilRef(arg(args, memory, 1)? as u32)),
            "RSSetScissorRects" => {
                // (count, rects) — D3D12_RECT is four i32; this slice takes
                // the first rectangle only.
                if arg(args, memory, 1)? as u32 != 1 {
                    return Err(E_NOTIMPL);
                }
                let ptr = arg(args, memory, 2)?;
                if ptr == 0 {
                    return Err(E_POINTER);
                }
                let mut rect = [0i32; 4];
                for (n, slot) in rect.iter_mut().enumerate() {
                    *slot = memory
                        .read_u32(ptr + (n * 4) as u64)
                        .map_err(|_| E_POINTER)? as i32;
                }
                push!(Command::ScissorRects(rect))
            }
            "RSSetViewports" => {
                let count = arg(args, memory, 1)? as usize;
                let array = arg(args, memory, 2)?;
                if count != 1 || array == 0 {
                    return Err(E_NOTIMPL);
                }
                let mut viewport = [0.0f32; 6];
                for (n, word) in viewport.iter_mut().enumerate() {
                    *word = f32::from_bits(
                        memory
                            .read_u32(array + n as u64 * 4)
                            .map_err(|_| E_POINTER)?,
                    );
                }
                push!(Command::Viewports(vec![viewport]))
            }
            "OMSetRenderTargets" => {
                // Bounded to the array form (RTsSingleHandleToDescriptorRange
                // false) with one to four render targets plus an optional
                // depth-stencil handle.
                let count = arg(args, memory, 1)? as usize;
                let array = arg(args, memory, 2)?;
                if count == 0 || count > 4 || array == 0 {
                    return Err(E_NOTIMPL);
                }
                let mut handles = Vec::with_capacity(count);
                for n in 0..count {
                    handles.push(
                        memory
                            .read_u64(array + n as u64 * 8)
                            .map_err(|_| E_POINTER)?,
                    );
                }
                let dsv_ptr = arg(args, memory, 4)?;
                let dsv = if dsv_ptr != 0 {
                    memory.read_u64(dsv_ptr).map_err(|_| E_POINTER)?
                } else {
                    0
                };
                push!(Command::RenderTargets { handles, dsv })
            }
            "ClearRenderTargetView" => {
                let handle = arg(args, memory, 1)?;
                let colors = arg(args, memory, 2)?;
                if colors == 0 {
                    return Err(E_POINTER);
                }
                let mut color = [0.0f32; 4];
                for (n, word) in color.iter_mut().enumerate() {
                    *word = f32::from_bits(
                        memory
                            .read_u32(colors + n as u64 * 4)
                            .map_err(|_| E_POINTER)?,
                    );
                }
                push!(Command::ClearRenderTarget { handle, color })
            }
            "DrawInstanced" => {
                let vertices = arg(args, memory, 1)? as u32;
                let instances = arg(args, memory, 2)? as u32;
                if instances == 0 || arg(args, memory, 4)? as u32 != 0 {
                    return Err(E_NOTIMPL); // zero instances or nonzero start-instance
                }
                push!(Command::Draw {
                    vertices,
                    instances,
                    start: arg(args, memory, 3)? as u32,
                })
            }
            "CopyTextureRegion" => {
                // (dst, x, y, z, src, box) — bounded to full-resource copies
                // between a texture subresource and a linear buffer footprint.
                let dst = arg(args, memory, 1)?;
                let src = arg(args, memory, 5)?;
                if dst == 0 || src == 0 {
                    return Err(E_POINTER);
                }
                // x/y/z are 32-bit parameters: narrow stores leave garbage
                // in the upper slot halves, so mask each to its width.
                if arg(args, memory, 2)? as u32 != 0
                    || arg(args, memory, 3)? as u32 != 0
                    || arg(args, memory, 4)? as u32 != 0
                    || arg(args, memory, 6)? != 0
                {
                    return Err(E_NOTIMPL);
                }
                let read_location = |at: u64| -> Result<CopyLocation, u64> {
                    let resource = memory.read_u64(at).map_err(|_| E_POINTER)?;
                    let location_type = memory.read_u32(at + 8).map_err(|_| E_POINTER)?;
                    if location_type == 2 {
                        // Placed footprint: offset u64 @16, format @24,
                        // width @28, height @32, depth @36, row pitch @40.
                        Ok((
                            resource,
                            true,
                            (
                                memory.read_u64(at + 16).map_err(|_| E_POINTER)?,
                                memory.read_u32(at + 28).map_err(|_| E_POINTER)?,
                                memory.read_u32(at + 32).map_err(|_| E_POINTER)?,
                                memory.read_u32(at + 40).map_err(|_| E_POINTER)?,
                            ),
                        ))
                    } else if location_type == 1 {
                        Ok((resource, false, (0, 0, 0, 0)))
                    } else {
                        Err(E_NOTIMPL)
                    }
                };
                let (dst_resource, dst_buffer, footprint) = read_location(dst)?;
                let (src_resource, src_buffer, src_footprint) = read_location(src)?;
                push!(Command::CopyTexture {
                    dst_resource,
                    dst_buffer,
                    footprint,
                    src_resource,
                    src_buffer,
                    src_footprint,
                })
            }
            "ClearDepthStencilView" => {
                // (handle, flags, depth, stencil, numRects, rects) — flags 1
                // clears depth; rects are outside this slice.
                let handle = arg(args, memory, 1)?;
                let flags = arg(args, memory, 2)? as u32;
                // Win64 passes the position-3 float in XMM3, not R9.
                let depth = f32::from_bits(cpu.xmm[3] as u32);
                // numRects is a 32-bit parameter: narrow stack stores leave
                // garbage in the upper half of the slot, so mask the width.
                if flags != 1 || arg(args, memory, 5)? as u32 != 0 {
                    return Err(E_NOTIMPL);
                }
                push!(Command::ClearDepth {
                    handle,
                    depth,
                    stencil: arg(args, memory, 3)? as u32 as u8,
                })
            }
            "IASetIndexBuffer" => {
                // (view) — gpuva @0, size u32 @8, format u32 @12.
                let view = arg(args, memory, 1)?;
                if view == 0 {
                    return Err(E_POINTER);
                }
                let gpuva = memory.read_u64(view).map_err(|_| E_POINTER)?;
                let size = memory.read_u32(view + 8).map_err(|_| E_POINTER)?;
                let format = memory.read_u32(view + 12).map_err(|_| E_POINTER)?;
                push!(Command::IndexBuffer {
                    gpuva,
                    size,
                    format
                })
            }
            "DrawIndexedInstanced" => {
                // (count, instances, startIndex, baseVertex, startInstance) —
                // instances must be 1 in this slice; baseVertex is a signed
                // 32-bit stack parameter masked to width.
                let indices = arg(args, memory, 1)? as u32;
                let instances = arg(args, memory, 2)? as u32;
                if instances == 0 || arg(args, memory, 5)? as u32 != 0 {
                    return Err(E_NOTIMPL);
                }
                let start_index = arg(args, memory, 3)? as u32;
                let base_vertex = arg(args, memory, 4)? as u32 as i32;
                push!(Command::DrawIndexed {
                    indices,
                    instances,
                    start_index,
                    base_vertex,
                })
            }
            "ExecuteIndirect" => {
                // (signature, maxCount, argBufferVA, argOffset,
                // countBufferVA, countOffset) — records the indirect
                // replay; argument bytes are read at execution time so
                // copies earlier in the same list are observed, exactly
                // as the hardware contract requires.
                let signature = arg(args, memory, 1)?;
                let max_count = arg(args, memory, 2)? as u32;
                let arg_va = arg(args, memory, 3)?;
                let arg_offset = arg(args, memory, 4)?;
                let count_va = arg(args, memory, 5)?;
                let count_offset = arg(args, memory, 6)?;
                let (arg_type, stride) = self
                    .kind(signature, |kind| match kind {
                        Kind::CommandSig(sig) => Some(sig),
                        _ => None,
                    })
                    .map(|sig| (sig.arg_type, sig.stride))?;
                if max_count > 1024 {
                    return Err(E_INVALIDARG); // documented anti-DoS bound
                }
                push!(Command::ExecuteIndirect {
                    arg_type,
                    stride,
                    max_count,
                    arg_va,
                    arg_offset,
                    count_va,
                    count_offset,
                })
            }
            "ExecuteBundle" => {
                // The target must be a bundle-type command list and the
                // caller must be direct: nesting is rejected by the
                // bundle legality gate above before this arm runs.
                let bundle = arg(args, memory, 1)?;
                let target_is_bundle = self
                    .kind(bundle, |kind| match kind {
                        Kind::CmdList(c) => Some(c),
                        _ => None,
                    })
                    .map(|list| list.bundle)?;
                if !target_is_bundle {
                    return Err(E_INVALIDARG);
                }
                push!(Command::ExecuteBundle(bundle))
            }
            "SetDescriptorHeaps"
            | "SetGraphicsRoot32BitConstant"
            | "SetGraphicsRootConstantBufferView"
            | "SetGraphicsRootShaderResourceView"
            | "SetGraphicsRootUnorderedAccessView"
            | "ClearState" => {
                open_check()?;
                Ok(S_OK)
            }
            _ => Ok(S_OK),
        }
    }

    /// Copy `num` contiguous descriptor entries of the given heap type
    /// from the source handle range into the destination handle range.
    /// Handles encode the heap object in the high bits and the byte
    /// offset (index times the 32-byte increment) in the low 16 bits.
    /// Source slots that carry no view clear the destination, matching
    /// the raw-copy semantics Microsoft Learn documents.
    fn copy_descriptor_range(
        &mut self,
        memory: &mut GuestMemory,
        num: u32,
        dest: u64,
        src: u64,
        heap_type: u32,
    ) -> Result<u64, u64> {
        let _ = memory;
        if num == 0 {
            return Ok(S_OK);
        }
        let dest_heap_address = dest & !0xffff;
        let src_heap_address = src & !0xffff;
        let dest_index = ((dest & 0xffff) / 32) as u32;
        let src_index = ((src & 0xffff) / 32) as u32;
        // Validate both heaps exist, share the type being copied and
        // admit the full ranges before mutating anything.
        let (dest_count, src_count) = {
            let dest_heap = self.kind(dest_heap_address, |kind| match kind {
                Kind::Heap(h) if h.heap_type == heap_type => Some(h),
                _ => None,
            })?;
            let src_heap = self.kind(src_heap_address, |kind| match kind {
                Kind::Heap(h) if h.heap_type == heap_type => Some(h),
                _ => None,
            })?;
            (dest_heap.count, src_heap.count)
        };
        if dest_index + num > dest_count || src_index + num > src_count {
            return Err(E_INVALIDARG);
        }
        // Collect the source views first so overlapping copies within
        // one heap observe pre-copy contents, as raw semantics require.
        let views: Vec<Option<View>> = {
            let src_heap = self.kind(src_heap_address, |kind| match kind {
                Kind::Heap(h) => Some(h),
                _ => None,
            })?;
            (0..num)
                .map(|offset| src_heap.entries.get(&(src_index + offset)).cloned())
                .collect()
        };
        let dest_heap = match self
            .live_mut(dest_heap_address)
            .map(|object| &mut object.kind)
        {
            Some(Kind::Heap(heap)) => heap,
            _ => return Err(E_INVALIDARG),
        };
        for (offset, view) in views.into_iter().enumerate() {
            let slot = dest_index + offset as u32;
            match view {
                Some(view) => {
                    dest_heap.entries.insert(slot, view);
                }
                None => {
                    dest_heap.entries.remove(&slot);
                }
            }
        }
        Ok(S_OK)
    }

    fn heap_invoke(
        &mut self,
        method: &str,
        _args: &Win64Args,
        _memory: &mut GuestMemory,
        this: u64,
    ) -> Result<u64, u64> {
        match method {
            // D3D12_CPU/GPU_DESCRIPTOR_HANDLE are 8-byte trivially-copyable
            // structs: the clang x86-64 windows-gnu/msvc ABI returns them in
            // RAX with no hidden pointer. Verified by the witness; see
            // docs/runtime/d3d12-dxbc.md.
            "GetCPUDescriptorHandleForHeapStart" | "GetGPUDescriptorHandleForHeapStart" => {
                let gpu = method.starts_with("GetGPU");
                let heap = self.kind(this, |kind| match kind {
                    Kind::Heap(h) => Some(h),
                    _ => None,
                })?;
                if gpu && !heap.shader_visible {
                    return Err(E_FAIL);
                }
                Ok(this)
            }
            _ => Ok(S_OK),
        }
    }
}

thread_local! {
    static SERVICES_STATE: std::cell::RefCell<Option<Arc<ServicesState>>> =
        const { std::cell::RefCell::new(None) };
}

fn register_method(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    interface: Iface,
    method: &'static str,
) -> u64 {
    const INTERNAL: &str = "xenora_d3d12_internal.dll";
    let name = format!("{interface:?}_{method}");
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        &name,
        ServiceStatus::Partial,
        move |args: &Win64Args, _cpu: &mut CpuState, memory: &mut GuestMemory| {
            SERVICES_STATE.with(|cell| *cell.borrow_mut() = Some(Arc::clone(&shared)));
            let result = shared
                .d3d12
                .lock()
                .expect("D3D12 state")
                .invoke(&shared, interface, method, args, memory, _cpu);
            match result {
                Ok(value) => Ok(value),
                Err(error)
                    if matches!(
                        method,
                        "AddRef" | "Release" | "EnableDebugLayer" | "GetType" | "GetNodeCount"
                    ) =>
                {
                    Err(ExitReason::ProcessExit(error as u32))
                }
                Err(error) => Ok(error),
            }
        },
    );
    let index = registry
        .service_index(INTERNAL, &name)
        .expect("registered D3D12 method");
    registry.dynamic_trampolines().expose(index)
}

pub(crate) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let tables = Iface::ALL
        .iter()
        .copied()
        .map(|interface| {
            let table = interface
                .methods()
                .iter()
                .map(|method| register_method(registry, state, interface, method))
                .collect();
            (interface, table)
        })
        .collect();
    state.d3d12.lock().expect("D3D12 state").vtables = tables;
}

use crate::runtime::ServiceContext;

/// Expose one graphics-engine swapchain back buffer as a live ID3D12Resource
/// in the D3D12 object table, binding the object address as the surface
/// alias used by the pixel-flow redirection. Repeated calls for the same
/// buffer add a reference to the existing object.
pub(crate) fn back_buffer_resource(
    state: &ServicesState,
    memory: &mut GuestMemory,
    device: u64,
    buffer: crate::graphics::GraphicsHandle,
    width: u32,
    height: u32,
    format: u32,
) -> Result<u64, u64> {
    let mut d = state.d3d12.lock().expect("D3D12 state");
    let key = buffer.to_u64();
    if let Some(&object) = d.backbuffer_aliases.get(&key) {
        if d.live(object).is_some() {
            d.add_ref(object);
            return Ok(object);
        }
        d.backbuffer_aliases.remove(&key);
    }
    if d.live(device).is_none() {
        return Err(E_INVALIDARG);
    }
    let object = d.create(
        memory,
        Iface::Resource,
        Kind::Resource(Resource {
            heap_type: 0,
            dimension_buffer: false,
            width: u64::from(width),
            height,
            depth_or_array_size: 1,
            mip_levels: 1,
            format,
            bytes: vec![0u8; width as usize * height as usize * 4],
            state: 0,
            gpuva: 0,
            mapping: None,
            back_buffer: Some(buffer),
        }),
    )?;
    state
        .graphics
        .lock()
        .expect("graphics state")
        .dxgi_bind_surface_alias(object, buffer)
        .map_err(|_| E_FAIL)?;
    d.backbuffer_aliases.insert(key, object);
    Ok(object)
}

/// Report the live barrier state of a swapchain back-buffer resource
/// object, keyed by its graphics buffer handle, for cross-service DXGI
/// present and resize validation. `None` means no live object aliases
/// the buffer (either never handed out or fully released).
pub(crate) fn backbuffer_live_state(
    state: &ServicesState,
    buffer: crate::graphics::GraphicsHandle,
) -> Option<u32> {
    let d = state.d3d12.lock().expect("D3D12 state");
    let object = *d.backbuffer_aliases.get(&buffer.to_u64())?;
    d.live(object)?;
    d.kind(object, |kind| match kind {
        Kind::Resource(r) => Some(r),
        _ => None,
    })
    .ok()
    .map(|resource: &Resource| resource.state)
}

/// Resolve a live D3D12 command queue object to its graphics queue handle
/// and the owning device object, for cross-service DXGI swapchain creation.
pub(crate) fn resolve_queue_graphics(
    state: &ServicesState,
    object: u64,
) -> Option<(u64, crate::graphics::GraphicsHandle)> {
    let d = state.d3d12.lock().expect("D3D12 state");
    let queue = match &d.live(object)?.kind {
        Kind::Queue(queue) => queue,
        _ => return None,
    };
    d.live(queue.device)?;
    Some((queue.device, queue.graphics_queue))
}

/// Typed `services.txt` handler for `d3d12.dll!D3D12CreateDevice`.
pub(crate) fn d3d12_create_device(
    context: &mut ServiceContext<'_>,
    _adapter: u64,
    minimum_feature_level: u32,
    riid: u64,
    device: u64,
) -> Result<i32, ExitReason> {
    let result = (|| -> Result<u64, u64> {
        if device == 0 {
            return Err(E_POINTER);
        }
        put64(context.memory, device, 0)?;
        if !matches!(minimum_feature_level, 0xb000..=0xc100) {
            return Err(E_INVALIDARG);
        }
        let id = read_guid(context.memory, riid)?;
        const IID_IUNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
        if id != IID_DEVICE && id != IID_IUNKNOWN {
            return Err(DXGI_ERROR_NOT_FOUND);
        }
        let graphics_device = context
            .state
            .graphics
            .lock()
            .expect("graphics state")
            .create_device()
            .map_err(|_| E_FAIL)?;
        let mut d = context.state.d3d12.lock().expect("D3D12 state");
        let created = d.create(
            context.memory,
            Iface::Device,
            Kind::Device(Device {
                debug: false,
                next_gpuva: 0x1_0000_0000,
                graphics_device,
            }),
        )?;
        put64(context.memory, device, created)?;
        Ok(S_OK)
    })();
    Ok(result.unwrap_or_else(|error| error) as i32)
}

/// Typed `services.txt` handler for `d3d12.dll!D3D12GetDebugInterface`.
pub(crate) fn d3d12_get_debug_interface(
    context: &mut ServiceContext<'_>,
    riid: u64,
    debug: u64,
) -> Result<i32, ExitReason> {
    let result = (|| -> Result<u64, u64> {
        if debug == 0 {
            return Err(E_POINTER);
        }
        put64(context.memory, debug, 0)?;
        let id = read_guid(context.memory, riid)?;
        if id != IID_DEBUG {
            return Err(E_NOINTERFACE);
        }
        let mut d = context.state.d3d12.lock().expect("D3D12 state");
        let created = d.create(context.memory, Iface::Debug, Kind::Debug)?;
        put64(context.memory, debug, created)?;
        Ok(S_OK)
    })();
    Ok(result.unwrap_or_else(|error| error) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;

    struct Guest {
        memory: GuestMemory,
        d3d12: D3d12,
        state: Arc<ServicesState>,
    }

    fn winargs(values: &[u64]) -> (Win64Args, Vec<u64>) {
        // Register arguments 0..4, then stack arguments at rsp+0x28.
        let mut args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let mut stack = vec![0u64; 16];
        for (index, value) in values.iter().enumerate() {
            match index {
                0 => args.rcx = *value,
                1 => args.rdx = *value,
                2 => args.r8 = *value,
                3 => args.r9 = *value,
                n => stack[n - 4 + 5] = *value,
            }
        }
        (args, stack)
    }

    impl Guest {
        fn new() -> Self {
            let state = Arc::new(ServicesState::new(Arc::new(crate::services::SystemClock)));
            let mut d3d12 = D3d12::default();
            // The tests dispatch through invoke() rather than compiled guest
            // vtable jumps, so placeholder trampolines suffice to materialize
            // object identities.
            for interface in Iface::ALL {
                d3d12
                    .vtables
                    .insert(*interface, vec![0x1000; interface.methods().len()]);
            }
            let mut memory = GuestMemory::new();
            memory
                .map_region(0x7000, 0x6000, MemoryPermissions::READ_WRITE)
                .expect("scratch region");
            Self {
                memory,
                d3d12,
                state,
            }
        }

        fn call(&mut self, interface: Iface, method: &str, values: &[u64]) -> Result<u64, u64> {
            let (mut args, stack) = winargs(values);
            if values.len() > 4 {
                args.rsp = 0x7000;
                for (offset, value) in stack.iter().enumerate() {
                    self.memory
                        .write_u64(0x7000 + offset as u64 * 8, *value)
                        .map_err(|_| E_FAIL)?;
                }
            }
            let state = Arc::clone(&self.state);
            self.d3d12.invoke(
                &state,
                interface,
                method,
                &args,
                &mut self.memory,
                &CpuState::default(),
            )
        }

        fn create_device(&mut self) -> u64 {
            self.memory.write_bytes(0x9010, &IID_DEVICE).unwrap();
            // Map a guid location and argument registers via direct invoke of
            // the exported path is test-only; use the object create helper
            // through the same code path the export uses.
            self.d3d12
                .create(
                    &mut self.memory,
                    Iface::Device,
                    Kind::Device(Device {
                        debug: false,
                        next_gpuva: 0x1_0000_0000,
                        // The unit-test fixture drives the object model
                        // without a graphics context; teardown tolerates
                        // the null handle as an unknown-device error.
                        graphics_device: crate::graphics::GraphicsHandle::NULL,
                    }),
                )
                .expect("device")
        }

        fn committed_buffer(&mut self, device: u64, heap_type: u32, size: u64, state: u32) -> u64 {
            self.memory.write_u32(0xa000, heap_type).unwrap(); // heap props type
            // desc at 0xa040: dimension 0 (buffer), width, height 1
            self.memory.write_u32(0xa040, 0).unwrap();
            self.memory.write_u64(0xa048, size).unwrap();
            self.memory.write_u32(0xa050, 1).unwrap();
            self.call(
                Iface::Device,
                "CreateCommittedResource",
                &[device, 0xa000, 0, 0xa040, state as u64, 0, 0, 0xa100],
            )
            .expect("committed resource");
            self.memory.read_u64(0xa100).unwrap()
        }
    }

    #[test]
    fn compute_dispatch_and_copy_pipeline() {
        let mut guest = Guest::new();
        let device = guest.create_device();

        // Queue, allocator, list, fence.
        guest
            .call(
                Iface::Device,
                "CreateCommandQueue",
                &[device, 0x9200, 0, 0x9100],
            )
            .unwrap();
        let queue = guest.memory.read_u64(0x9100).unwrap();
        guest
            .call(
                Iface::Device,
                "CreateCommandAllocator",
                &[device, 0, 0, 0x9108],
            )
            .unwrap();
        let allocator = guest.memory.read_u64(0x9108).unwrap();
        guest
            .call(Iface::Device, "CreateFence", &[device, 0, 0, 0x9110])
            .unwrap();
        let fence = guest.memory.read_u64(0x9110).unwrap();

        // Resources: upload srv, default uav target written by copy for the
        // readback verification.
        let upload = guest.committed_buffer(device, HEAP_UPLOAD, 256, STATE_GENERIC_READ);
        let readback = guest.committed_buffer(device, HEAP_READBACK, 256, STATE_COPY_DEST);

        // Map the upload heap and write input words.
        guest
            .call(Iface::Resource, "Map", &[upload, 0, 0, 0x9200])
            .unwrap();
        let mapped = guest.memory.read_u64(0x9200).unwrap();
        for n in 0..8u64 {
            guest
                .memory
                .write_u32(mapped + n * 4, 100 + n as u32)
                .unwrap();
        }
        guest
            .call(Iface::Resource, "Unmap", &[upload, 0, 0])
            .unwrap();

        // Map on a DEFAULT heap must fail.
        let default_res = guest.committed_buffer(device, HEAP_DEFAULT, 256, STATE_COMMON);
        let bad = guest.call(Iface::Resource, "Map", &[default_res, 0, 0, 0x9208]);
        assert_eq!(bad, Err(E_INVALIDARG));

        // Command list: copy upload -> readback after correct barriers.
        guest
            .call(
                Iface::Device,
                "CreateCommandList",
                &[device, 0, 0, allocator, 0, 0, 0x9118],
            )
            .unwrap();
        let list = guest.memory.read_u64(0x9118).unwrap();
        // copy needs src GENERIC_READ (upload already is) and dst COPY_DEST.
        guest
            .call(
                Iface::CommandList,
                "CopyBufferRegion",
                &[list, readback, 0, upload, 0, 32],
            )
            .unwrap();
        guest.call(Iface::CommandList, "Close", &[list]).unwrap();
        // Execute through the queue: write the list pointer array.
        guest.memory.write_u64(0x9300, list).unwrap();
        guest
            .call(Iface::Queue, "ExecuteCommandLists", &[queue, 1, 0x9300])
            .unwrap();
        guest
            .call(Iface::Queue, "Signal", &[queue, fence, 7])
            .unwrap();
        assert_eq!(
            guest.call(Iface::Fence, "GetCompletedValue", &[fence]),
            Ok(7)
        );

        // Read back through Map and verify the copied words exactly.
        guest
            .call(Iface::Resource, "Map", &[readback, 0, 0, 0x9210])
            .unwrap();
        let back = guest.memory.read_u64(0x9210).unwrap();
        for n in 0..8u64 {
            assert_eq!(
                guest.memory.read_u32(back + n * 4).unwrap(),
                100 + n as u32,
                "word {n}"
            );
        }

        // Allocator reset succeeds after execution, fails while a list records.
        assert_eq!(
            guest.call(Iface::Allocator, "Reset", &[allocator]),
            Ok(S_OK)
        );
        guest
            .call(
                Iface::Device,
                "CreateCommandList",
                &[device, 0, 0, allocator, 0, 0, 0x9120],
            )
            .unwrap();
        let open_list = guest.memory.read_u64(0x9120).unwrap();
        assert_eq!(
            guest.call(Iface::Allocator, "Reset", &[allocator]),
            Err(E_FAIL)
        );
        guest
            .call(Iface::CommandList, "Close", &[open_list])
            .unwrap();
    }

    #[test]
    fn barrier_violation_fails_the_copy() {
        let mut guest = Guest::new();
        let device = guest.create_device();
        let upload = guest.committed_buffer(device, HEAP_UPLOAD, 256, STATE_GENERIC_READ);
        // A default-heap resource in COMMON state admits copies; move it to
        // RENDER_TARGET instead, where copies are a documented violation.
        let target = guest.committed_buffer(device, HEAP_DEFAULT, 256, 0x4u32);
        guest
            .call(
                Iface::Device,
                "CreateCommandQueue",
                &[device, 0x9200, 0, 0x9100],
            )
            .unwrap();
        let queue = guest.memory.read_u64(0x9100).unwrap();
        guest
            .call(
                Iface::Device,
                "CreateCommandAllocator",
                &[device, 0, 0, 0x9108],
            )
            .unwrap();
        let allocator = guest.memory.read_u64(0x9108).unwrap();
        guest
            .call(
                Iface::Device,
                "CreateCommandList",
                &[device, 0, 0, allocator, 0, 0, 0x9118],
            )
            .unwrap();
        let list = guest.memory.read_u64(0x9118).unwrap();
        guest
            .call(
                Iface::CommandList,
                "CopyBufferRegion",
                &[list, target, 0, upload, 0, 32],
            )
            .unwrap();
        guest.call(Iface::CommandList, "Close", &[list]).unwrap();
        guest.memory.write_u64(0x9300, list).unwrap();
        assert_eq!(
            guest.call(Iface::Queue, "ExecuteCommandLists", &[queue, 1, 0x9300]),
            Err(E_FAIL)
        );
    }
}
