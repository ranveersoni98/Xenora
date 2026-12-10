// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded public D3D12 COM ownership. Unsupported vtable calls trap.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::graphics::{
    CommandListType, ConstantBufferViewDesc, CpuDescriptorHandle, GpuDescriptorHandle,
    GraphicsError, GraphicsHandle, MAX_TEXTURE_DIMENSION, ResourceDesc, ResourceDimension,
    ResourceStates, SamplerDesc, ShaderResourceViewDesc, SrvDimension, TextureFormat,
    UnorderedAccessViewDesc,
};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

pub(super) const DLL: &str = "d3d12.dll";
pub(super) const PRIVATE: &str = "xenora_d3d12_com.dll";
pub(super) const INVALID: u64 = 0x8007_0057;
pub(super) const NO_INTERFACE: u64 = 0x8000_4002;
pub(super) const OUT_OF_MEMORY: u64 = 0x8007_000e;
pub(super) const UNSUPPORTED: u64 = 0x887a_0004;
pub(super) const FAULT: ExitReason = ExitReason::IllegalInstruction(0xfe);
pub(super) const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
pub(super) const DEVICE: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
];
/// Documented public `ID3D12Device1`..`ID3D12Device8` and `ID3D12Device11` IIDs (little-endian).
const DEVICE_LEVEL_IIDS: [[u8; 16]; 9] = [
    [
        0x80, 0xce, 0xac, 0x77, 0x8e, 0x63, 0x65, 0x4e, 0x88, 0x95, 0xc1, 0xf2, 0x33, 0x86, 0x86,
        0x3e,
    ],
    [
        0x1e, 0xa4, 0xba, 0x30, 0x5b, 0xb1, 0x5c, 0x47, 0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43,
        0x28,
    ],
    [
        0x15, 0xdc, 0xda, 0x81, 0xad, 0x2b, 0x92, 0x43, 0x93, 0xc5, 0x10, 0x13, 0x45, 0xc4, 0xaa,
        0x98,
    ],
    [
        0x17, 0xdf, 0x65, 0xe8, 0xee, 0xa9, 0xf9, 0x46, 0xa4, 0x63, 0x30, 0x98, 0x31, 0x5a, 0xa2,
        0xe5,
    ],
    [
        0x3b, 0x17, 0x4f, 0x8b, 0xea, 0x2f, 0x80, 0x4b, 0x8f, 0x58, 0x43, 0x07, 0x19, 0x1a, 0xb9,
        0x5d,
    ],
    [
        0x1b, 0x22, 0x0b, 0xc7, 0xe4, 0x40, 0x17, 0x4a, 0x89, 0xaf, 0x02, 0x5a, 0x07, 0x27, 0xa6,
        0xdc,
    ],
    [
        0x53, 0x4b, 0x01, 0x5c, 0xa1, 0x68, 0x9b, 0x4b, 0x8b, 0xd1, 0xdd, 0x60, 0x46, 0xb9, 0x35,
        0x8b,
    ],
    [
        0xa2, 0x1f, 0x8f, 0x72, 0x11, 0xea, 0x9f, 0x4a, 0x9b, 0x52, 0x9b, 0x42, 0xa4, 0x84, 0xd5,
        0xc9,
    ],
    [
        0x44, 0xc3, 0x05, 0x54, 0x57, 0xd4, 0x4e, 0x44, 0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee,
        0x39,
    ],
];
pub(super) fn is_device_iid(iid: &[u8; 16]) -> bool {
    *iid == DEVICE || DEVICE_LEVEL_IIDS.contains(iid)
}
const QUEUE: [u8; 16] = [
    0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed,
];
const ALLOCATOR: [u8; 16] = [
    0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24,
];
const LIST: [u8; 16] = [
    0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
];
const CXX_LIST_X: [u8; 16] = [
    0x90, 0x78, 0x82, 0xc3, 0x24, 0x40, 0x4c, 0x47, 0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74,
];
const FENCE: [u8; 16] = [
    0xcf, 0x3d, 0x75, 0x0a, 0xd8, 0xc4, 0x91, 0x4b, 0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76,
];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    CommandSignature,
    QueryHeap,
    Device,
    Queue,
    Allocator,
    List,
    Fence,
    Resource,
    RtvHeap,
    ViewHeap,
    EmptyRoot,
    RootSignature,
    DxilPipeline,
    Rdna2Pipeline,
    DxgiFactory,
    DxgiAdapter,
    DxgiSwapChain,
}
impl Kind {
    fn supports_iid(self, iid: &[u8; 16]) -> bool {
        if *iid == UNKNOWN {
            return true;
        }
        match self {
            Self::CommandSignature => *iid == CLXXIX_SIGNATURE_IID,
            Self::QueryHeap => *iid == CLXXI_QUERY_HEAP_IID,
            Self::Device => is_device_iid(iid),
            Self::Queue => *iid == QUEUE,
            Self::Allocator => *iid == ALLOCATOR,
            Self::List => *iid == LIST,
            Self::Fence => *iid == FENCE,
            Self::Resource => *iid == RESOURCE,
            Self::RtvHeap | Self::ViewHeap => *iid == RTV_HEAP,
            Self::EmptyRoot | Self::RootSignature => *iid == EMPTY_ROOT,
            Self::DxilPipeline | Self::Rdna2Pipeline => *iid == DXIL_PIPELINE,
            Self::DxgiFactory => super::dxgi::is_factory_iid(iid),
            Self::DxgiAdapter => super::dxgi::is_adapter_iid(iid),
            Self::DxgiSwapChain => super::dxgi::is_swapchain_iid(iid),
        }
    }

    fn iid(self) -> [u8; 16] {
        match self {
            Self::CommandSignature => CLXXIX_SIGNATURE_IID,
            Self::QueryHeap => CLXXI_QUERY_HEAP_IID,
            Self::Device => DEVICE,
            Self::Queue => QUEUE,
            Self::Allocator => ALLOCATOR,
            Self::List => LIST,
            Self::Fence => FENCE,
            Self::Resource => RESOURCE,
            Self::RtvHeap | Self::ViewHeap => RTV_HEAP,
            Self::EmptyRoot | Self::RootSignature => EMPTY_ROOT,
            Self::DxilPipeline | Self::Rdna2Pipeline => DXIL_PIPELINE,
            Self::DxgiFactory => super::dxgi::IID_DXGI_FACTORY4,
            Self::DxgiAdapter => super::dxgi::IID_DXGI_ADAPTER3,
            Self::DxgiSwapChain => super::dxgi::IID_DXGI_SWAP_CHAIN3,
        }
    }
}
pub(super) const RESOURCE: [u8; 16] = [
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
];
const GENERIC_READ: u32 = 0xac3;
const MAX_RESOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
pub(super) struct ResourceInfo {
    pub(super) bytes: usize,
    pub(super) upload: Option<u64>,
    pub(super) dimension: ResourceDimension,
    pub(super) width: u64,
    pub(super) height: u32,
    pub(super) mip_levels: u16,
    pub(super) format: u32,
    pub(super) initial_state: u32,
    pub(super) flags: u32,
    pub(super) device_ptr: u64,
    pub(super) maps: u32,
}
const RTV_HEAP: [u8; 16] = [
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f, 0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
];
const RTV_INCREMENT: u64 = 32;
const MAX_COM_HEAP_DESCRIPTORS: u32 = crate::graphics::MAX_COM_DESCRIPTORS_PER_HEAP;
struct RtvInfo {
    heap_type: u32,
    base: u64,
    slots: Vec<Option<(u64, GraphicsHandle)>>,
    /// Per-slot DSV descriptor identity (format, flags, mip slice) for
    /// slots written by CreateDsv; parallel to `slots`. RTV slots and
    /// uninitialized slots carry `None`. Recorded so read-only flags and
    /// the selected subresource are preserved, not discarded.
    dsv_views: Vec<Option<DsvViewMeta>>,
}

/// Descriptor identity recorded by CreateDsv for one DSV heap slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct DsvViewMeta {
    format: u32,
    flags: u32,
    mip_slice: u32,
}
const EMPTY_ROOT: [u8; 16] = [
    0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14,
];
const DXIL_PIPELINE: [u8; 16] = [
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
];
pub(super) struct Object {
    // Guest callback and opaque context, owned by the allocator lifetime.
    phoenix_v28_callback: Option<(u64, u64)>,
    clxxix_signature: Option<[u32; 3]>,
    clxxxvi_page_pools: ClxxxviPagePools,
    clxxi_query_heap: Option<[u32; 3]>,
    pub(super) kind: Kind,
    pub(super) references: u32,
    pub(super) handle: GraphicsHandle,
    pub(super) parent: Option<u64>,
    pub(super) resource: Option<ResourceInfo>,
    rtv: Option<RtvInfo>,
    descriptor_backing: Option<u64>,
    /// Guest address of the lazily allocated slot-12 completed-value cell
    /// (`Kind::Fence` only); freed with the fence object.
    fence_completed_cell: Option<u64>,
    dxil_pipeline: Option<u32>,
    dxil_mode: bool,
    cxviii_queue_desc: Option<[u8; 16]>,
    cxx_list_desc: Option<[u8; 16]>,
    cxxviii_placed_desc: Option<[u8; 64]>,
    clxvi_backing: Option<(u64, u64)>,
    pub(super) dxgi: Option<super::dxgi::DxgiObject>,
}
#[derive(Default)]
pub(super) struct Objects(
    pub(super) BTreeMap<u64, Object>,
    pub(super) u64,
    pub(super) Vec<u64>,
    pub(super) Vec<u64>,
);
pub(super) fn read_iid(memory: &GuestMemory, at: u64) -> Result<Option<[u8; 16]>, ExitReason> {
    if at == 0 {
        return Ok(None);
    }
    let mut iid = [0; 16];
    memory
        .read_bytes(at, &mut iid)
        .map_err(ExitReason::MemoryFault)?;
    Ok(Some(iid))
}
// CXXIII: allow bounded command-list pools beyond the original 512 objects.
// PHOENIX_V70_CAPACITY: a guest shader warmup legitimately creates several
// thousand pipeline objects; 2048 was reached with live guest references
// held, turning later CreatePipelineStateX calls into E_OUTOFMEMORY. This
// is a host-side resource bound, not a guest contract: raise it well past
// the observed warmup count. Guest Release frees entries through the
// existing destroy paths, so live count tracks guest-held references.
const PHOENIX_CXXIII_MAX_COM_OBJECTS: usize = 262144;

pub(super) fn allocate(
    memory: &mut GuestMemory,
    objects: &mut Objects,
    kind: Kind,
    handle: GraphicsHandle,
    parent: Option<u64>,
    vtable: &[u64],
) -> Result<Option<u64>, ExitReason> {
    if objects.0.len() >= PHOENIX_CXXIII_MAX_COM_OBJECTS {
        if std::env::var_os("XENORA_CXXIII_CAP_TRACE").is_some() {
            eprintln!(
                "[phoenix-cxxiii] COM capacity exhausted live={} limit={}",
                objects.0.len(),
                PHOENIX_CXXIII_MAX_COM_OBJECTS
            );
        }
        return Ok(None);
    }
    if objects.0.len() == 512 && std::env::var_os("XENORA_CXXIII_CAP_TRACE").is_some() {
        eprintln!(
            "[phoenix-cxxiii] crossed former COM limit live={} new_limit={}",
            objects.0.len(),
            PHOENIX_CXXIII_MAX_COM_OBJECTS
        );
    }
    // Header-separated layout: guest code performs direct field accesses
    // on list objects (begin/limit pointers at +0x18/+0x30) that must not
    // alias inline vtable slots. Zero a header area after the vptr and
    // place the vtable after it, inside the same single allocation.
    const HEADER: usize = 0x38;
    let Ok(at) = memory.map_com_object_allocation(8 + HEADER + vtable.len() * 8) else {
        return Ok(None);
    };
    let table = at + 8 + HEADER as u64;
    let write = (|| {
        memory
            .write_u64(at, table)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_bytes(at + 8, &[0u8; HEADER])
            .map_err(ExitReason::MemoryFault)?;
        for (i, entry) in vtable.iter().enumerate() {
            memory
                .write_u64(table + i as u64 * 8, *entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok::<_, ExitReason>(())
    })();
    if let Err(error) = write {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        return Err(error);
    }
    if std::env::var_os("XENORA_PHOENIX_V27_OBJECTS").is_some() {
        eprintln!(
            "[PHOENIX-V27-OBJECT] at={at:#x} table={:#x} kind={kind:?} parent={parent:0x?} slots={} slot9={:0x?}",
            table,
            vtable.len(),
            vtable.get(9)
        );
    }
    objects.0.insert(
        at,
        Object {
            kind,
            references: 1,
            handle,
            parent,
            resource: None,
            rtv: None,
            descriptor_backing: None,
            fence_completed_cell: None,
            dxil_pipeline: None,
            dxil_mode: false,
            cxviii_queue_desc: None,
            cxx_list_desc: None,
            cxxviii_placed_desc: None,
            clxxi_query_heap: None,
            clxxix_signature: None,
            clxxxvi_page_pools: ClxxxviPagePools::default(),
            clxvi_backing: None,
            phoenix_v28_callback: None,
            dxgi: None,
        },
    );
    if let Some(parent) = parent {
        objects.0.get_mut(&parent).ok_or(FAULT)?.references += 1;
    }
    Ok(Some(at))
}
fn query(
    objects: &Mutex<Objects>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if args.r8 == 0 {
        return Ok(INVALID);
    }
    memory
        .check_write(args.r8, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(args.r8, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(memory, args.rdx)? else {
        return Ok(INVALID);
    };
    let mut objects = objects.lock().unwrap();
    let Some(object) = objects.0.get_mut(&args.rcx) else {
        return Ok(INVALID);
    };
    if !object.kind.supports_iid(&iid)
        && !(object.kind == Kind::List && object.cxx_list_desc.is_some() && iid == CXX_LIST_X)
    {
        return Ok(NO_INTERFACE);
    }
    let Some(next) = object.references.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    object.references = next;
    memory
        .write_u64(args.r8, args.rcx)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
pub(super) fn add_ref(objects: &Mutex<Objects>, at: u64) -> u64 {
    let mut objects = objects.lock().unwrap();
    let Some(object) = objects.0.get_mut(&at) else {
        return 0;
    };
    if let Some(next) = object.references.checked_add(1) {
        object.references = next;
    }
    u64::from(object.references)
}
pub(super) fn release(
    objects: &Mutex<Objects>,
    state: &ServicesState,
    memory: &mut GuestMemory,
    at: u64,
) -> Result<u64, ExitReason> {
    let mut ready_events = Vec::new();
    let result = {
        let mut objects = objects.lock().unwrap();
        let mut graphics = state.graphics.lock().unwrap();
        let mut queue = VecDeque::from([at]);
        let mut first = true;
        let mut first_remaining = 0u64;
        while let Some(cur) = queue.pop_front() {
            let Some(object) = objects.0.get_mut(&cur) else {
                if first {
                    first_remaining = 0;
                    break;
                }
                return Err(FAULT);
            };
            if object.references > 1 {
                object.references -= 1;
                if first {
                    first_remaining = u64::from(object.references);
                }
                first = false;
                continue;
            }
            // Final arena-backed release must run the guest free callback.
            if object.clxvi_backing.is_some() {
                return Err(FAULT);
            }
            first = false;
            match object.kind {
                Kind::Device => graphics.destroy_device(object.handle),
                Kind::Queue => graphics.destroy_command_queue(object.handle),
                Kind::Allocator => graphics.destroy_command_allocator(object.handle),
                Kind::List => graphics.destroy_command_list(object.handle),
                Kind::Fence => {
                    if let Ok(mut ready) = graphics.poll_ready_fence_events() {
                        ready_events.append(&mut ready);
                    }
                    graphics.destroy_fence(object.handle)
                }
                Kind::Resource => graphics.destroy_resource(object.handle),
                Kind::ViewHeap => graphics.destroy_descriptor_heap(object.handle),
                Kind::RootSignature => graphics.destroy_root_signature(object.handle),
                Kind::Rdna2Pipeline => graphics.destroy_rdna2_pipeline(object.handle),
                Kind::RtvHeap
                | Kind::CommandSignature
                | Kind::QueryHeap
                | Kind::EmptyRoot
                | Kind::DxilPipeline
                | Kind::DxgiFactory
                | Kind::DxgiAdapter => Ok(()),
                Kind::DxgiSwapChain => {
                    let Some(super::dxgi::DxgiObject::SwapChain(sc)) = &object.dxgi else {
                        return Err(FAULT);
                    };
                    let sc_id = sc.id;
                    for &buf_ptr in &sc.buffer_ptrs {
                        queue.push_back(buf_ptr);
                    }
                    queue.push_back(sc.queue_ptr);
                    graphics.destroy_swapchain(sc_id).map(|_| ())
                }
            }
            .map_err(|_| FAULT)?;
            let parent = object.parent;
            let backing = if object.cxxviii_placed_desc.is_none() {
                object.resource.as_ref().and_then(|r| r.upload)
            } else {
                None
            };
            let descriptor_backing = object.descriptor_backing;
            let fence_completed_cell = object.fence_completed_cell;
            objects.0.remove(&cur);
            if let Some(address) = descriptor_backing
                && !memory.release_heap_allocation(PROCESS_HEAP, address)
            {
                return Err(FAULT);
            }
            if let Some(backing) = backing
                && !memory.release_heap_allocation(PROCESS_HEAP, backing)
            {
                return Err(FAULT);
            }
            if let Some(cell) = fence_completed_cell
                && !memory.release_heap_allocation(PROCESS_HEAP, cell)
            {
                return Err(FAULT);
            }
            if !memory.release_heap_allocation(PROCESS_HEAP, cur) {
                return Err(FAULT);
            }
            if let Some(p) = parent {
                queue.push_back(p);
            }
        }
        Ok(first_remaining)
    };
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    result
}

fn create_device(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let Some(iid) = read_iid(memory, args.r8)? else {
        return Ok(INVALID);
    };
    if args.r9 != 0 {
        memory
            .check_write(args.r9, 8)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(args.r9, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let valid_level = matches!(
        args.rdx as u32,
        0x9100 | 0x9200 | 0x9300 | 0xa000 | 0xa100 | 0xb000 | 0xb100 | 0xc000 | 0xc100 | 0xc200
    );
    if !valid_level {
        return Ok(UNSUPPORTED);
    }
    let valid_adapter = if args.rcx == 0 {
        true
    } else {
        let o = objects.lock().unwrap();
        o.0.get(&args.rcx)
            .is_some_and(|obj| obj.kind == Kind::DxgiAdapter)
    };
    if !valid_adapter {
        return Ok(UNSUPPORTED);
    }
    if !is_device_iid(&iid) && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    if args.r9 == 0 {
        return Ok(1);
    }
    let mut objects = objects.lock().unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let handle = graphics.create_device().map_err(|_| FAULT)?;
    let Some(at) = allocate(memory, &mut objects, Kind::Device, handle, None, vtable)? else {
        graphics.destroy_device(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn create_child(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    kind: Kind,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXVIII: single-node queue descriptor. Preserve actual descriptor bytes.
    let queue_desc = if kind == Kind::Queue {
        if args.rdx == 0 {
            return Ok(INVALID);
        }
        let mut raw = [0u8; 16];
        memory
            .read_bytes(args.rdx, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        Some(raw)
    } else {
        None
    };
    let ty = queue_desc
        .as_ref()
        .map_or(args.rdx as u32, |raw| read32(raw, 0));
    if args.r9 == 0 {
        return Ok(INVALID);
    }
    memory
        .check_write(args.r9, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(args.r9, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(memory, args.r8)? else {
        return Ok(INVALID);
    };
    if let Some(raw) = queue_desc.as_ref() {
        let priority = read32(raw, 4) as i32;
        let flags = read32(raw, 8);
        let node = read32(raw, 12);
        if std::env::var_os("XENORA_CXVIII_QUEUE_TRACE").is_some() {
            eprintln!(
                "[phoenix-cxviii] queue desc type={ty} priority={priority} flags={flags:#x} node={node:#x} iid={iid:02x?}"
            );
        }
        // No unsupported scheduling priority or timeout flag is silently ignored.
        if priority != 0 || flags != 0 || node > 1 {
            return Ok(UNSUPPORTED);
        }
    }
    if iid != kind.iid() {
        return Ok(NO_INTERFACE);
    }
    let ty = match ty {
        0 => CommandListType::Direct,
        2 => CommandListType::Compute,
        3 => CommandListType::Copy,
        _ => return Ok(UNSUPPORTED),
    };
    let mut objects = objects.lock().unwrap();
    let Some(owner) = objects.0.get(&args.rcx) else {
        return Ok(INVALID);
    };
    if owner.kind != Kind::Device {
        return Ok(INVALID);
    }
    let mut graphics = state.graphics.lock().unwrap();
    let handle = if kind == Kind::Queue {
        graphics.create_command_queue(owner.handle, ty)
    } else {
        graphics.create_command_allocator(owner.handle, ty)
    }
    .map_err(|_| FAULT)?;
    let Some(at) = allocate(memory, &mut objects, kind, handle, Some(args.rcx), vtable)? else {
        if kind == Kind::Queue {
            graphics.destroy_command_queue(handle).map_err(|_| FAULT)?;
        } else {
            graphics
                .destroy_command_allocator(handle)
                .map_err(|_| FAULT)?;
        }
        return Ok(OUT_OF_MEMORY);
    };
    if let Some(raw) = queue_desc {
        objects.0.get_mut(&at).ok_or(FAULT)?.cxviii_queue_desc = Some(raw);
    }
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

// This slice admits only default flags, null PSO, and one-list submissions.
// It does not claim shader, resource, draw, or DXGI support.
// CXX: bounded Xbox list descriptor ABI.
// Descriptor words 1..3 are observed values, not a fully decoded GDK contract.
// This implements only process-local recording; unmodeled extended calls trap.
// CXXI: conservative process-local cache ordering.
// No claims about native RDNA cache controls, address ranges or cross-queue visibility.
// Keep the full ABI for tracing; serialize through the existing global UAV barrier.
fn cxxi_cache_order(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    slot: usize,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled || !matches!(slot, 131 | 132) {
        return Err(FAULT);
    }
    let fifth = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let trace = std::env::var_os("XENORA_CXXI_CACHE_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxxi] slot={slot} this={:#x} args=[{:#x},{:#x},{:#x},{:#x}]",
            a.rcx, a.rdx, a.r8, a.r9, fifth
        );
    }
    // Narrow contract: only the two observed direct/compute initialization pairs.
    // The range/control words remain opaque; a global barrier is conservative.
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|v| v.kind == Kind::List)
            .ok_or(FAULT)?;
    let desc = list.cxx_list_desc.as_ref().ok_or(FAULT)?;
    let ty = read32(desc, 0);
    // The recorded operation is a conservative global UAV barrier for any
    // range, so admission keys on the shape (list type, slot, range-size
    // bound, alignment word, zero control word, sentinel fifth argument)
    // rather than the exact observed sizes: the size word tracks the
    // guest allocation the flush covers (0xc380 at list creation vs
    // 0xc280 for a later flush over a placed resource) and varies.
    let supported = a.r9 == 0
        && fifth == 0xffffffffff00
        && a.rdx != 0
        && a.rdx <= 0x1000000
        && match (ty, slot, a.r8) {
            (0, 132, 0) => true,
            (0, 131, 0x80020000) => true,
            (2, 132, 0) => true,
            (2, 131, 0x20000) => true,
            _ => false,
        };
    if !supported {
        return Err(FAULT);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .cmd_uav_barrier(list.handle, None)
        .map_err(|_| FAULT)?;
    if trace {
        eprintln!("[phoenix-cxxi] slot={slot} recorded global UAV barrier (software ordering)");
    }
    Ok(0)
}

fn cxx_new_command_list_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let iid = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 || a.rdx == 0 || iid == 0 {
        return Ok(INVALID);
    }
    let end = out.checked_add(8).ok_or(FAULT)?;
    for p in [a.rdx, iid] {
        if out < p.checked_add(16).ok_or(FAULT)? && p < end {
            return Ok(INVALID);
        }
    }
    let mut o = objects.lock().unwrap();
    // Never let an output pointer overwrite a live COM allocation.
    for &p in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
        if out < p.checked_add(size as u64).ok_or(FAULT)? && p < end {
            return Ok(INVALID);
        }
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    let mut raw = [0u8; 16];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let words = [
        read32(&raw, 0),
        read32(&raw, 4),
        read32(&raw, 8),
        read32(&raw, 12),
    ];
    let trace = std::env::var_os("XENORA_CXX_LIST_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxx] CreateCommandListX this={:#x} desc={words:x?} allocator={:#x} pso={:#x} iid={requested:02x?} out={out:#x}",
            a.rcx, a.r8, a.r9
        );
    }
    // CXXIV: observed DIRECT and COMPUTE base-interface descriptors on Xbox slot 73.
    // The extra descriptor bits are preserved, not claimed as fully implemented.
    let base_list = requested == Some(LIST) && matches!(words, [0, 6, 1, 0] | [2, 6, 1, 0]);
    if requested != Some(CXX_LIST_X) && !base_list {
        return Ok(NO_INTERFACE);
    }
    if !enabled || a.r9 != 0 {
        return Ok(UNSUPPORTED);
    }
    let ty = match words {
        [0, 2, 1, 0] => CommandListType::Direct,
        [2, 2, 1, 0] => CommandListType::Compute,
        [0, 6, 1, 0] if base_list => CommandListType::Direct,
        [2, 6, 1, 0] if base_list => CommandListType::Compute,
        _ => return Ok(UNSUPPORTED),
    };
    if trace && base_list {
        eprintln!("[phoenix-cxxiv] admitted base list descriptor {:?}", words);
    }
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    let Some(alloc) = o.0.get(&a.r8) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device || alloc.kind != Kind::Allocator || alloc.parent != Some(a.rcx) {
        return Ok(INVALID);
    }
    if alloc.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    let Ok(h) = g.create_command_list(d.handle, alloc.handle, ty) else {
        return Ok(INVALID);
    };
    match allocate(m, &mut o, Kind::List, h, Some(a.r8), vt) {
        Ok(Some(at)) => {
            o.0.get_mut(&at).ok_or(FAULT)?.cxx_list_desc = Some(raw);
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            if trace {
                eprintln!(
                    "[phoenix-cxx] CreateCommandListX created object={at:#x} slots={}",
                    vt.len()
                );
            }
            Ok(0)
        }
        result => {
            g.close_command_list(h).map_err(|_| FAULT)?;
            g.destroy_command_list(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

fn new_command_list(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let pso = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if requested != Some(LIST) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx as u32 > 1 || pso != 0 {
        return Ok(UNSUPPORTED);
    }
    let ty = match a.r8 as u32 {
        0 => CommandListType::Direct,
        2 => CommandListType::Compute,
        3 => CommandListType::Copy,
        _ => return Ok(UNSUPPORTED),
    };
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    let Some(alloc) = o.0.get(&a.r9) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device || alloc.kind != Kind::Allocator || alloc.parent != Some(a.rcx) {
        return Ok(INVALID);
    }
    if alloc.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    // Backend validation enforces same device and command-list type.
    let Ok(h) = g.create_command_list(d.handle, alloc.handle, ty) else {
        return Ok(INVALID);
    };
    match allocate(m, &mut o, Kind::List, h, Some(a.r9), vt) {
        Ok(Some(at)) => {
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.close_command_list(h).map_err(|_| FAULT)?;
            g.destroy_command_list(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
fn new_fence(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXIX: bounded process-local fence policy.
    let local_shared = std::env::var_os("XENORA_CXIX_LOCAL_SHARED_FENCE").is_some_and(|v| v == "1");
    let trace = std::env::var_os("XENORA_CXIX_FENCE_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxix] CreateFence this={:#x} initial={} flags={:#x} iid={:02x?} out={:?}",
            a.rcx,
            a.rdx,
            a.r8 as u32,
            read_iid(m, a.r9),
            a.get(4, m)
        );
    }
    let result = cxix_new_fence_local(state, objects, vt, a, m, local_shared);
    if trace {
        eprintln!(
            "[phoenix-cxix] CreateFence result={result:?} object={:?} local_shared={local_shared}",
            a.get(4, m)
                .ok()
                .filter(|p| *p != 0)
                .and_then(|p| m.read_u64(p).ok())
        );
    }
    result
}

fn cxix_new_fence_local(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    local_shared: bool,
) -> Result<u64, ExitReason> {
    let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, a.r9)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if requested != Some(FENCE) {
        return Ok(NO_INTERFACE);
    }
    // Only a local synchronization object is implemented; exported/shared
    // handles, cross-adapter fences and non-monitored fences remain unsupported.
    let flags = a.r8 as u32;
    if (flags != 0 && !(local_shared && flags == 1)) || a.rdx == u64::MAX {
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device {
        return Ok(INVALID);
    }
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    let Ok(h) = g.create_fence(d.handle, a.rdx) else {
        return Ok(UNSUPPORTED);
    };
    match allocate(m, &mut o, Kind::Fence, h, Some(a.rcx), vt) {
        Ok(Some(at)) => {
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_fence(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
fn map_graphics_sync_error(err: GraphicsError) -> u64 {
    match err {
        GraphicsError::FenceLimitExceeded => OUT_OF_MEMORY,
        GraphicsError::Unsupported(_) => UNSUPPORTED,
        _ => INVALID,
    }
}

fn fence_set_event(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
) -> Result<u64, ExitReason> {
    if a.rdx == u64::MAX {
        return Ok(UNSUPPORTED);
    }
    if a.r8 == 0 {
        let handle = {
            let o = objects.lock().unwrap();
            let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
                return Err(FAULT);
            };
            obj.handle
        };
        let wait_result = state.graphics.lock().unwrap().wait_for_fence(
            handle,
            a.rdx,
            std::time::Duration::from_secs(1),
        );
        let ready = state
            .graphics
            .lock()
            .unwrap()
            .poll_ready_fence_events()
            .unwrap_or_default();
        for ev in ready {
            super::events::signal_event_handle(state, ev);
        }
        return Ok(match wait_result {
            Ok(()) => 0,
            Err(err) => map_graphics_sync_error(err),
        });
    }
    if !super::events::validate_event_handle(state, a.r8) {
        return Ok(INVALID);
    }
    let mut ready_events = Vec::new();
    let result = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
            return Err(FAULT);
        };
        let mut g = state.graphics.lock().unwrap();
        match g.set_fence_event_on_completion(obj.handle, a.rdx, a.r8) {
            Ok(immediate) => {
                if immediate {
                    ready_events.push(a.r8);
                }
                if let Ok(mut polled) = g.poll_ready_fence_events() {
                    ready_events.append(&mut polled);
                }
                0
            }
            Err(err) => map_graphics_sync_error(err),
        }
    };
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    Ok(result)
}

/// Write the current completed value into a fence's slot-12 cell, if one
/// has been allocated. No-op before the first slot-12 call.
fn sync_fence_completed_cell(
    cell: Option<u64>,
    m: &mut GuestMemory,
    value: u64,
) -> Result<(), ExitReason> {
    if let Some(cell) = cell {
        m.write_u64(cell, value).map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}

/// Console fence slot 12: return the address of the per-fence 64-bit cell
/// holding the completed value, which the guest polls in memory. The cell
/// is allocated lazily on the first slot-12 call for a fence.
fn fence_completed_cell(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let (handle, existing) = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
            return Err(FAULT);
        };
        (obj.handle, obj.fence_completed_cell)
    };
    let (value, ready_events) = {
        let mut g = state.graphics.lock().unwrap();
        g.phoenix_v33_pump(m).map_err(|e| {
            eprintln!("[PHOENIX-V33-PUMP] {e:?}");
            FAULT
        })?;
        g.phoenix_v36_pump(m).map_err(|e| {
            eprintln!("[PHOENIX-V36-PUMP] {e:?}");
            FAULT
        })?;
        let value = g.fence_completed_value(handle).map_err(|_| FAULT)?;
        let ready_events = g.poll_ready_fence_events().unwrap_or_default();
        (value, ready_events)
    };
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    if let Some(cell) = existing {
        sync_fence_completed_cell(Some(cell), m, value)?;
        return Ok(cell);
    }
    let cell = m.map_com_object_allocation(8).map_err(|_| FAULT)?;
    if let Err(error) = m.write_u64(cell, value) {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        return Err(ExitReason::MemoryFault(error));
    }
    let mut o = objects.lock().unwrap();
    let Some(obj) = o.0.get_mut(&a.rcx).filter(|x| x.kind == Kind::Fence) else {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        return Err(FAULT);
    };
    if let Some(existing) = obj.fence_completed_cell {
        m.release_heap_allocation(PROCESS_HEAP, cell);
        sync_fence_completed_cell(Some(existing), m, value)?;
        return Ok(existing);
    }
    obj.fence_completed_cell = Some(cell);
    Ok(cell)
}

fn list_resource_barrier(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let count = a.rdx as u32 as usize;
    if count == 0 || count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 32) {
        return Err(FAULT);
    }
    #[derive(Clone, Copy)]
    enum ParsedBarrier {
        Transition {
            resource: GraphicsHandle,
            before: ResourceStates,
            after: ResourceStates,
        },
        Uav {
            resource: Option<GraphicsHandle>,
        },
    }
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let alloc =
        o.0.get(&list.parent.ok_or(FAULT)?)
            .filter(|x| x.kind == Kind::Allocator)
            .ok_or(FAULT)?;
    let device_ptr = alloc.parent.ok_or(FAULT)?;
    let device_obj =
        o.0.get(&device_ptr)
            .filter(|x| x.kind == Kind::Device)
            .ok_or(FAULT)?;
    let g = state.graphics.lock().unwrap();
    let mut parsed = Vec::with_capacity(count);
    for index in 0..count {
        let addr = a.r8.checked_add((index * 32) as u64).ok_or(FAULT)?;
        let mut raw = [0u8; 32];
        m.read_bytes(addr, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        let barrier_type = read32(&raw, 0);
        let flags = read32(&raw, 4);
        if !matches!(flags, 0..=2) {
            return Err(FAULT);
        }
        match barrier_type {
            0 => {
                let res_ptr = read64(&raw, 8);
                let subresource = read32(&raw, 16);
                let before = read32(&raw, 20);
                let after = read32(&raw, 24);
                if before == after {
                    return Err(FAULT);
                }
                let res =
                    o.0.get(&res_ptr)
                        .filter(|x| x.kind == Kind::Resource)
                        .ok_or(FAULT)?;
                if res.parent != Some(device_ptr)
                    && g.resource_device(res.handle) != Ok(device_obj.handle)
                {
                    return Err(FAULT);
                }
                if subresource != u32::MAX && subresource != 0 {
                    // Subresource 0 and ALL_SUBRESOURCES are always accepted; higher mip slices require Valid range.
                    let mips = g.resource_mip_levels(res.handle).map_err(|_| FAULT)?;
                    if subresource >= mips {
                        return Err(FAULT);
                    }
                }
                parsed.push(ParsedBarrier::Transition {
                    resource: res.handle,
                    before: ResourceStates(before),
                    after: ResourceStates(after),
                });
            }
            2 => {
                let res_ptr = read64(&raw, 8);
                let resource = if res_ptr == 0 {
                    None
                } else {
                    let res =
                        o.0.get(&res_ptr)
                            .filter(|x| x.kind == Kind::Resource)
                            .ok_or(FAULT)?;
                    if res.parent != Some(device_ptr)
                        && g.resource_device(res.handle) != Ok(device_obj.handle)
                    {
                        return Err(FAULT);
                    }
                    Some(res.handle)
                };
                parsed.push(ParsedBarrier::Uav { resource });
            }
            _ => return Err(FAULT),
        }
    }
    drop(g);
    let mut g = state.graphics.lock().unwrap();
    for barrier in parsed {
        match barrier {
            ParsedBarrier::Transition {
                resource,
                before,
                after,
            } => g
                .cmd_resource_barrier(list.handle, resource, before, after)
                .map_err(|_| FAULT)?,
            ParsedBarrier::Uav { resource } => g
                .cmd_uav_barrier(list.handle, resource)
                .map_err(|_| FAULT)?,
        }
    }
    Ok(0)
}

// Xbox extended command-list reset. The zero-flags, null-initial-PSO ABI
// is observed in the runtime. Reparent the COM object along with the recording.
fn phoenix_v29_reset_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r8 != 0 || a.r9 as u32 != 0 {
        return Ok(UNSUPPORTED);
    }
    let old_parent = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        let Some(list) =
            o.0.get(&a.rcx)
                .filter(|x| x.kind == Kind::List && x.cxx_list_desc.is_some())
        else {
            return Ok(INVALID);
        };
        let Some(old) = list.parent else {
            return Ok(INVALID);
        };
        let Some(previous) = o.0.get(&old).filter(|x| x.kind == Kind::Allocator) else {
            return Ok(INVALID);
        };
        let Some(next) = o.0.get(&a.rdx).filter(|x| x.kind == Kind::Allocator) else {
            return Ok(INVALID);
        };
        if previous.parent != next.parent || previous.parent.is_none() {
            return Ok(INVALID);
        }
        if old != a.rdx && next.references == u32::MAX {
            return Ok(OUT_OF_MEMORY);
        }
        let (lh, ah) = (list.handle, next.handle);
        let mut g = state.graphics.lock().map_err(|_| FAULT)?;
        if g.phoenix_v29_reset_closed_list(lh, ah).is_err() {
            return Ok(INVALID);
        }
        if old != a.rdx {
            o.0.get_mut(&a.rdx).ok_or(FAULT)?.references += 1;
        }
        let list = o.0.get_mut(&a.rcx).ok_or(FAULT)?;
        list.parent = Some(a.rdx);
        list.dxil_mode = false;
        (old != a.rdx).then_some(old)
    };
    // release acquires the object and graphics locks itself.
    if let Some(old) = old_parent {
        release(objects, state, m, old)?;
    }
    eprintln!(
        "[PHOENIX-V29-RESETX] list={:#x} allocator={:#x} previous={old_parent:x?} flags=0x0",
        a.rcx, a.rdx
    );
    Ok(0)
}

// V30: bounded console ABI for the legacy command-list synchronization slots.
// PHOENIX_FIRST_LIGHT_V33B: the newer console ABI differs from desktop
// and from legacy extension slots. Reuse only implementations whose
// argument and recording contracts are already supported. All other slots trap.
fn phoenix_v33b_console_base(list: &[u64], vt: &mut [u64], unsupported: u64) {
    // Clear the desktop-specific mappings that would misinterpret the
    // console query/root/heap/view calls. Leave common slots 0..27 intact.
    vt[28..55].fill(unsupported);
    for (old, new) in [
        (28usize, 32usize),
        (30, 34),
        (32, 36),
        (34, 38),
        (36, 40),
        (38, 42),
        (40, 44),
        (43, 47),
        (44, 48),
        (46, 50),
        (47, 51),
        (48, 52),
    ] {
        vt[new] = list[old];
    }
}

#[cfg(test)]
#[test]
fn phoenix_v33b_console_layout() {
    let desktop: Vec<u64> = (0..60).collect();
    let mut console = vec![999; 160];
    console[..60].copy_from_slice(&desktop);
    phoenix_v33b_console_base(&desktop, &mut console, 999);
    for (slot, expected) in [
        (9, 9),
        (25, 25),
        (28, 999),
        (30, 999),
        (32, 28),
        (34, 30),
        (36, 32),
        (38, 34),
        (40, 36),
        (42, 38),
        (44, 40),
        (47, 43),
        (48, 44),
        (50, 46),
        (51, 47),
        (52, 48),
    ] {
        assert_eq!(console[slot], expected);
    }
}

fn phoenix_v30_memory_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().map_err(|_| FAULT)?;
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List && x.cxx_list_desc.is_some())
            .ok_or(FAULT)?;
    let mut g = state.graphics.lock().map_err(|_| FAULT)?;
    let result = match name {
        "ListWait32BitValueX" | "ListWait64BitValueX" => {
            let is32 = name == "ListWait32BitValueX";
            let stack4 = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let flags = if is32 {
                a.get(5, m).map_err(ExitReason::MemoryFault)? as u32
            } else {
                stack4 as u32
            };
            let mask = if is32 {
                u64::from(stack4 as u32)
            } else {
                u64::MAX
            };
            let value = if is32 { u64::from(a.r9 as u32) } else { a.r9 };
            let op = a.r8 as u32;
            eprintln!(
                "[PHOENIX-V30-WAIT-ABI] list={:#x} address={:#x} op={op} value={value:#x} mask={mask:#x} flags={flags:#x} stack4={stack4:#x}",
                a.rcx, a.rdx
            );
            // Two external implementations disagree on unknown codes. In the
            // observed zero/zero/zero case only, an explicit opt-in permits
            // testing the hypothesis that comparison zero denotes ALWAYS.
            // All other unknown codes remain hard failures.
            // PHOENIX_FIRST_LIGHT_V31: V30's live trace has nonzero stack flags.
            // Probe only the captured zero comparison/reference/mask shape.
            // This does not prove comparison zero is ALWAYS. Never enable by default.
            let flags = if op == 0
                && value == 0
                && is32
                && mask == 0
                && stack4 == 0x100000000
                && flags == 0x041e4340
                && std::env::var_os("XENORA_PHOENIX_V31_ZERO_WAIT_PROBE").is_some_and(|v| v == "1")
            {
                eprintln!(
                    "[PHOENIX-V31-ABI-PROBE] treating captured stack flags as unused; experimental"
                );
                0
            } else {
                flags
            };
            let op = if op == 0
                && value == 0
                && is32
                && mask == 0
                && flags == 0
                && std::env::var_os("XENORA_PHOENIX_V30_ZERO_ALWAYS").is_some_and(|v| v == "1")
            {
                eprintln!(
                    "[PHOENIX-V30-EXPERIMENT] comparison zero interpreted as ALWAYS; unverified ABI"
                );
                8
            } else {
                op
            };
            // PHOENIX_FIRST_LIGHT_V32: separately opt in to a bounded Wait64 ABI hypothesis.
            // V31 captured flags=1, op=0, reference=0. Never substitute ALWAYS:
            // a full-width equality must still be observed at queue execution.
            let (op, flags) = if !is32
                && op == 0
                && value == 0
                && flags == 1
                && mask == u64::MAX
                && std::env::var_os("XENORA_PHOENIX_V32_WAIT64_EQ_ZERO").is_some_and(|v| v == "1")
            {
                eprintln!(
                    "[PHOENIX-V32-WAIT64-PROBE] comparison=EQUAL reference=0 flags=1 (experimental; queue wait enforced)"
                );
                (3, 0)
            } else {
                (op, flags)
            };
            // PHOENIX_V35_ORDERED_WAIT: flag 1 remains an explicit software
            // ordering hypothesis. Preserve op/value/mask; never force a pass.
            // PHOENIX_V36_WAIT_FLAGS: the newer console Wait64 ABI carries
            // flags=1 on the one legitimately observed wait (comparison=7
            // GREATER_EQUAL, reference=1, full-width mask). The flag bit's
            // meaning is unverified (evidence class U); it is tolerated on
            // Wait64 only, never applied as a mask, and never overrides the
            // comparison. The wait predicate stays fully enforced at queue
            // execution through the cooperative scheduler, so an unsatisfied
            // wait suspends its list exactly as before. No opt-in is required:
            // admitting the observed call shape changes no recorded
            // comparison, value or mask. Wait32 keeps the flags==0 rule and
            // every other flag combination fails closed.
            if !phoenix_v36_wait_flags(is32, op, flags) {
                return Err(FAULT);
            }
            if flags != 0 {
                eprintln!(
                    "[PHOENIX-V36-WAIT-FLAGS] flags={flags:#x} comparison={op} reference={value:#x}; unverified flag tolerated on Wait64, predicate enforced"
                );
            }
            g.phoenix_v30_record_wait(
                list.handle,
                m,
                a.rdx,
                if is32 { 4 } else { 8 },
                op,
                value,
                mask,
            )
        }
        "ListWrite32BottomX" | "ListWrite64BottomX" | "ListWrite32TopX" | "ListWrite64TopX" => {
            let bottom = matches!(name, "ListWrite32BottomX" | "ListWrite64BottomX");
            let is32 = matches!(name, "ListWrite32BottomX" | "ListWrite32TopX");
            let flags = if bottom {
                a.get(4, m).map_err(ExitReason::MemoryFault)? as u32
            } else {
                a.r9 as u32
            };
            let flush = if bottom { a.r9 as u32 } else { 0 };
            eprintln!(
                "[PHOENIX-V30-WRITE-ABI] name={name} address={:#x} flush={flush:#x} flags={flags:#x}",
                a.rdx
            );
            // The newer slot 72 call shape requests a GPU timestamp, not a wait.
            // Use the established virtual calibration domain only on explicit opt-in.
            if bottom
                && !is32
                && flags == 1
                && flush == 0
                && a.r8 == 0
                && std::env::var_os("XENORA_PHOENIX_V33B_NEW_LIST").is_some_and(|v| v == "1")
                && std::env::var_os("XENORA_PHOENIX_V33B_VIRTUAL_CLOCK").is_some_and(|v| v == "1")
            {
                g.phoenix_v33b_record_timestamp(list.handle, m, a.rdx)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V33B-TIMESTAMP-REJECT] {e:?}");
                        FAULT
                    })?;
                eprintln!(
                    "[PHOENIX-V33B-TIMESTAMP] recorded virtual 100MHz timestamp, address={:#x}",
                    a.rdx
                );
                return Ok(0);
            }
            // Unknown cache and timing modes still fail closed.
            if flags != 0 || flush != 0 {
                return Err(FAULT);
            }
            g.phoenix_v30_record_write(
                list.handle,
                m,
                a.rdx,
                if is32 { 4 } else { 8 },
                if is32 { u64::from(a.r8 as u32) } else { a.r8 },
            )
        }
        _ => return Err(FAULT),
    };
    result.map_err(|err| {
        eprintln!("[PHOENIX-V30-MEMORY-REJECT] {name}: {err:?}");
        FAULT
    })?;
    Ok(0)
}

// V36.1: extend only the selected console queue layout. Preserve every
// existing slot until its separate ABI is established.
fn phoenix_v36_1_queue_table(queue: &mut Vec<u64>, unsupported: u64, execute_x: u64) {
    queue.resize(44, unsupported);
    queue[35] = execute_x;
}

#[cfg(test)]
#[test]
fn phoenix_v36_1_queue_slot35_layout() {
    let mut queue: Vec<u64> = (1..=20).collect();
    let previous = queue.clone();
    phoenix_v36_1_queue_table(&mut queue, 999, 12345);
    assert_eq!(&queue[..20], previous.as_slice());
    assert_eq!(queue.len(), 44);
    assert_eq!(queue[35], 12345);
    assert_eq!(queue[34], 999);
    assert_eq!(queue[36], 999);
}

// Slot 146 is a console ordering operation. The observed 1/1 record is
// not a desktop barrier. Admit only its observed shape under explicit opt-in;
// the full address-specific cache semantics are not established.
fn phoenix_v36_2_barrier_address(raw: &[u8; 32], enabled: bool) -> Result<Option<u64>, ExitReason> {
    if read32(raw, 0) == 2 && raw[4..].iter().all(|b| *b == 0) {
        return Ok(None);
    }
    if enabled && read32(raw, 0) == 1 && read32(raw, 4) == 1 && raw[16..].iter().all(|b| *b == 0) {
        let p = read64(raw, 8);
        if p != 0 && p & 7 == 0 && p.checked_add(8).is_some() {
            return Ok(Some(p));
        }
    }
    Err(FAULT)
}
fn phoenix_v36_2_barrier146(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let count = a.rdx as u32 as usize;
    if count == 0 || count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 32) {
        return Err(FAULT);
    }
    for i in 0..count {
        let at = a.r8.checked_add((i * 32) as u64).ok_or(FAULT)?;
        let mut raw = [0u8; 32];
        m.read_bytes(at, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        eprintln!("[PHOENIX-V36.2-BARRIER146] record={i} bytes={raw:02x?}");
        if let Some(p) = phoenix_v36_2_barrier_address(&raw, enabled)? {
            if !m.can_read(p, 8) {
                eprintln!("[PHOENIX-V36.2-BARRIER146] unmapped address={p:#x}");
                return Err(FAULT);
            }
        }
    }
    // Validate all records before changing the command list. Adjacent global
    // ordering barriers coalesce; do not invent resource state transitions.
    let o = objects.lock().map_err(|_| FAULT)?;
    let list =
        o.0.get(&a.rcx)
            .filter(|v| v.kind == Kind::List)
            .ok_or(FAULT)?;
    let scoped = if enabled
        && count == 1
        && std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR").is_some_and(|v| v == "1")
    {
        let mut raw = [0u8; 32];
        m.read_bytes(a.r8, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        let device = list_device(&o, a.rcx).ok_or(FAULT)?;
        if phoenix_v36_2_barrier_address(&raw, true)?.is_some() {
            o.0.get(&a.r9)
                .filter(|r| {
                    r.kind == Kind::Resource
                        && r.clxvi_backing.is_some()
                        && r.resource.as_ref().is_some_and(|i| {
                            i.device_ptr == device
                                && i.flags == 0x00300005
                                && i.dimension == ResourceDimension::Texture2D
                                && i.format == 28
                                && i.mip_levels == 1
                        })
                })
                .map(|r| r.handle)
        } else {
            None
        }
    } else {
        None
    };
    state
        .graphics
        .lock()
        .map_err(|_| FAULT)?
        .cmd_uav_barrier(list.handle, scoped)
        .map_err(|e| {
            eprintln!("[PHOENIX-V36.2-BARRIER146] record failed: {e:?}");
            FAULT
        })?;
    if let Some(h) = scoped {
        eprintln!(
            "[PHOENIX-V36.4-DISPLAY-BARRIER] resource={h:?}; candidate association from observed call, experimental"
        );
    }
    eprintln!(
        "[PHOENIX-V36.2-BARRIER146] recorded global UAV ordering count={count}; experimental console semantics"
    );
    Ok(0)
}
#[cfg(test)]
#[test]
fn phoenix_v36_2_barrier_shapes() {
    let mut b = [0u8; 32];
    b[0] = 1;
    b[4] = 1;
    b[8..16].copy_from_slice(&0x10080u64.to_le_bytes());
    assert!(phoenix_v36_2_barrier_address(&b, false).is_err());
    assert_eq!(
        phoenix_v36_2_barrier_address(&b, true).unwrap(),
        Some(0x10080)
    );
    b[16] = 1;
    assert!(phoenix_v36_2_barrier_address(&b, true).is_err());
    b[16] = 0;
    b[8] = 1;
    assert!(phoenix_v36_2_barrier_address(&b, true).is_err());
    b = [0u8; 32];
    b[0] = 2;
    assert_eq!(phoenix_v36_2_barrier_address(&b, false).unwrap(), None);
}

// V36.3: observed frame-associated submission, one list, nonzero token.
// Exact console flag semantics are unverified; ordered software submission
// is an opt-in compatibility hypothesis, not a full frame-pacing contract.
fn phoenix_v36_3_execute_flags(flags: u32, count: u64, token: u64, enabled: bool) -> bool {
    flags == 0 || (enabled && flags == 3 && count == 1 && token != 0)
}
fn phoenix_v36_3_execute_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    flags: u32,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !phoenix_v36_3_execute_flags(flags, a.rdx, a.r9, enabled) {
        eprintln!(
            "[PHOENIX-V36.3-EXECUTE-REJECT] count={} token={:#x} flags={flags:#x}",
            a.rdx, a.r9
        );
        return Err(FAULT);
    }
    if flags == 3 {
        // Only the observed DIRECT queue shape is admitted. Never force a
        // fence, bypass a pending wait, or fabricate completion.
        let o = objects.lock().map_err(|_| FAULT)?;
        let q =
            o.0.get(&a.rcx)
                .filter(|q| q.kind == Kind::Queue)
                .ok_or(FAULT)?;
        let desc = q.cxviii_queue_desc.as_ref().ok_or(FAULT)?;
        if read32(desc, 0) != 0 {
            return Err(FAULT);
        }
        eprintln!(
            "[PHOENIX-V36.3-EXECUTE] token={:#x} flags=3; ordered submission, flag semantics experimental",
            a.r9
        );
    }
    let result = command_method("QueueExecute", state, objects, a, m);
    eprintln!("[PHOENIX-V36.3-EXECUTE] scheduler result={result:?}");
    result
}
#[cfg(test)]
#[test]
fn phoenix_v36_3_flag_admission() {
    assert!(phoenix_v36_3_execute_flags(0, 2, 0, false));
    assert!(phoenix_v36_3_execute_flags(3, 1, 1, true));
    for flags in [1, 2, 4, 7, u32::MAX] {
        assert!(!phoenix_v36_3_execute_flags(flags, 1, 1, true));
    }
    assert!(!phoenix_v36_3_execute_flags(3, 1, 1, false));
    assert!(!phoenix_v36_3_execute_flags(3, 1, 0, true));
    assert!(!phoenix_v36_3_execute_flags(3, 2, 1, true));
}

// Newer queue layout: Signal/Wait at 16/17, frequency/calibration 18/19.
// Do not reinterpret marker arguments as fence pointers. Keep old layout
// when the separate experimental layout flag is not enabled.
fn phoenix_v36_4_queue_sync(queue: &mut [u64], unsupported: u64) {
    assert!(queue.len() >= 44);
    queue[16] = queue[14];
    queue[17] = queue[15];
    queue[14] = unsupported;
    queue[15] = unsupported;
}
#[cfg(test)]
#[test]
fn phoenix_v36_4_queue_sync_slots() {
    let mut q: Vec<u64> = (0..44).collect();
    phoenix_v36_4_queue_sync(&mut q, 999);
    assert_eq!((q[14], q[15], q[16], q[17]), (999, 999, 14, 15));
    assert_eq!((q[10], q[18], q[19], q[35]), (10, 18, 19, 35));
}

// Console newer layout inserts two methods before Signal, so Signal and
// Wait also answer at 16/17. Desktop guests still use 14/15, so both
// layouts stay wired; the strict-newer opt-in above clears 14/15.
// ExecuteCommandLists is slot 10 in both layouts (12 is BeginEvent).
fn phoenix_queue_dual_layout_slots(queue: &mut [u64]) {
    assert!(queue.len() >= 18);
    queue[16] = queue[14];
    queue[17] = queue[15];
}
#[cfg(test)]
#[test]
fn phoenix_queue_dual_layout_slots_keep_desktop() {
    let mut q: Vec<u64> = (0..20).collect();
    phoenix_queue_dual_layout_slots(&mut q);
    assert_eq!(
        (q[10], q[12], q[14], q[15], q[16], q[17], q[18], q[19]),
        (10, 12, 14, 15, 14, 15, 18, 19)
    );
}

// V36.9 Phase 1 (observability only): when XENORA_PHOENIX_V36_9_PLANE_LOG=1,
// log the 72-byte plane records at desc (colour_space dword at +0x28,
// first nine u64 words each), once per distinct (planes, colour_spaces,
// plane0 words) up to 64 lines. Never admits planes>1; the V36.5 prefix
// below still rejects planes!=1 exactly as before, and with the env unset
// this returns before touching guest memory.
fn phoenix_v36_9_log_planes(m: &GuestMemory, planes: u64, desc: u64) {
    if !std::env::var_os("XENORA_PHOENIX_V36_9_PLANE_LOG").is_some_and(|v| v == "1") {
        return;
    }
    if planes == 0 || desc == 0 {
        return;
    }
    let Some(bytes64) = planes.checked_mul(72) else {
        return;
    };
    let Ok(bytes) = usize::try_from(bytes64) else {
        return;
    };
    let Ok(count) = usize::try_from(planes) else {
        return;
    };
    if bytes == 0 || !m.can_read(desc, bytes) {
        return;
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut colour_spaces: Vec<u32> = Vec::new();
    let mut all_words: Vec<[u64; 9]> = Vec::new();
    for i in 0..count {
        let Some(off) = (i as u64).checked_mul(72) else {
            return;
        };
        let Some(base) = desc.checked_add(off) else {
            return;
        };
        let mut words = [0u64; 9];
        for (j, w) in words.iter_mut().enumerate() {
            let Some(addr) = base.checked_add((j as u64) * 8) else {
                return;
            };
            match m.read_u64(addr) {
                Ok(v) => *w = v,
                Err(_) => return,
            }
        }
        let Some(cs_addr) = base.checked_add(0x28) else {
            return;
        };
        let cs = match m.read_u32(cs_addr) {
            Ok(v) => v,
            Err(_) => return,
        };
        colour_spaces.push(cs);
        all_words.push(words);
    }
    let plane0 = all_words.first().copied().unwrap_or([0u64; 9]);
    let key = format!("planes={planes}|cs={colour_spaces:?}|p0={plane0:?}");
    {
        let mut seen = match SEEN.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if seen.contains(&key) || seen.len() >= 64 {
            return;
        }
        seen.push(key);
    }
    let detail: Vec<String> = all_words
        .iter()
        .enumerate()
        .map(|(i, words)| {
            let hex: Vec<String> = words.iter().map(|w| format!("{w:#x}")).collect();
            format!(
                "p{i}:cs={} w0={:#x} w1={:#x} words=[{}]",
                colour_spaces[i],
                words[0],
                words[1],
                hex.join(",")
            )
        })
        .collect();
    if planes > 1 {
        eprintln!(
            "[PHOENIX-V36.9-PLANES] planes={planes} desc={desc:#x} colour_spaces={colour_spaces:?} {} multiplane-observed (still rejected by V36.5 prefix)",
            detail.join(" ")
        );
    } else {
        eprintln!(
            "[PHOENIX-V36.9-PLANES] planes={planes} desc={desc:#x} colour_spaces={colour_spaces:?} {}",
            detail.join(" ")
        );
    }
}

// V36.5: XCL and ReVIctory agree on the one-plane prefix and
// accept an opaque present-parameters pointer. No verified option layout
// exists here. The opt-in only admits a readable, aligned pointer and
// presents the entire actual surface; no crop/HDR/flip flag semantics claimed.
fn phoenix_v36_5_present_prefix(
    m: &GuestMemory,
    planes: u64,
    desc: u64,
    options: u64,
    enabled: bool,
) -> Result<(u64, u64), ExitReason> {
    if planes != 1 || desc == 0 || desc % 8 != 0 || !m.can_read(desc, 24) {
        eprintln!(
            "[PHOENIX-V36.5-PRESENT-REJECT] invalid plane count/address count={planes} desc={desc:#x}"
        );
        return Err(FAULT);
    }
    if options != 0 {
        if !enabled || options % 4 != 0 || !m.can_read(options, 4) {
            eprintln!(
                "[PHOENIX-V36.5-PRESENT-REJECT] invalid or disabled parameter block {options:#x}"
            );
            return Err(FAULT);
        }
        // Read at most eight independently validated words for diagnostics;
        // do not assume the unknown struct has a fixed size or follow pointers.
        let words: Vec<_> = (0..8u64)
            .map(|i| options.checked_add(i * 4).and_then(|p| m.read_u32(p).ok()))
            .collect();
        eprintln!(
            "[PHOENIX-V36.5-PRESENT-OPTIONS] address={options:#x} words={words:08x?}; experimental opaque options, full-surface output"
        );
    }
    let mut raw = [0u8; 24];
    m.read_bytes(desc, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let token = read64(&raw, 0);
    let count = read32(&raw, 8);
    let resources = read64(&raw, 16);
    eprintln!("[PHOENIX-V36.5-PLANE] token={token:#x} resources={count} array={resources:#x}");
    if token == 0 || count != 1 || resources == 0 || resources % 8 != 0 || !m.can_read(resources, 8)
    {
        eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] unsupported plane prefix");
        return Err(FAULT);
    }
    let ptr = m.read_u64(resources).map_err(ExitReason::MemoryFault)?;
    if ptr == 0 || ptr % 8 != 0 {
        return Err(FAULT);
    }
    Ok((token, ptr))
}
#[cfg(test)]
#[test]
fn phoenix_v36_5_present_prefix_validation() {
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_u64(0x10000, 7).unwrap();
    m.write_u32(0x10008, 1).unwrap();
    m.write_u64(0x10010, 0x10100).unwrap();
    m.write_u64(0x10100, 0x20000).unwrap();
    m.write_u32(0x10200, 3).unwrap();
    assert_eq!(
        phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, false).unwrap(),
        (7, 0x20000)
    );
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10200, false).is_err());
    assert_eq!(
        phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10200, true).unwrap(),
        (7, 0x20000)
    );
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10201, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x30000, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 2, 0x10000, 0, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 1, u64::MAX, 0, true).is_err());
    m.write_u32(0x10008, 2).unwrap();
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, true).is_err());
    m.write_u32(0x10008, 1).unwrap();
    m.write_u64(0x10100, 0).unwrap();
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, true).is_err());
}

fn command_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if name == "FenceSetEvent" {
        return fence_set_event(state, objects, a);
    }
    if name == "FenceCompletedCell" {
        return fence_completed_cell(state, objects, a, m);
    }
    if name == "ListResourceBarrier" {
        return list_resource_barrier(state, objects, a, m);
    }
    let mut ready_events = Vec::new();
    let result = {
        let mut o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&a.rcx) else {
            return Err(FAULT);
        };
        let mut g = state.graphics.lock().unwrap();
        match (name, obj.kind) {
            ("AllocatorReset", Kind::Allocator) => {
                Ok(if g.reset_command_allocator(obj.handle).is_ok() {
                    0
                } else {
                    INVALID
                })
            }
            ("ListClose", Kind::List) => Ok(if g.close_command_list(obj.handle).is_ok() {
                0
            } else {
                INVALID
            }),
            ("ListReset", Kind::List) => {
                if a.r8 != 0 || obj.parent != Some(a.rdx) {
                    return Ok(UNSUPPORTED);
                }
                let Some(alloc_handle) = o.0.get(&a.rdx).map(|x| x.handle) else {
                    return Ok(INVALID);
                };
                let list_handle = obj.handle;
                if g.reset_command_list(list_handle, alloc_handle).is_ok() {
                    if let Some(list_obj) = o.0.get_mut(&a.rcx) {
                        list_obj.dxil_mode = false;
                    }
                    Ok(0)
                } else {
                    Ok(INVALID)
                }
            }
            ("QueueExecute", Kind::Queue) => {
                // PHOENIX XII: bounded ExecuteCommandLists; no work before all
                // guest object references and the complete array are validated.
                let count = a.rdx as u32 as usize;
                if count == 0 {
                    return Ok(0);
                }
                let trace = std::env::var_os("XENORA_GRAPHICS_TRACE").is_some();
                if count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 8) {
                    if trace {
                        eprintln!("[graphics-submit] rejected invalid list array count={count}");
                    }
                    return Err(FAULT);
                }
                let mut lists = Vec::with_capacity(count);
                for index in 0..count {
                    let at = a.r8.checked_add(index as u64 * 8).ok_or(FAULT)?;
                    let ptr = m.read_u64(at).map_err(ExitReason::MemoryFault)?;
                    let Some(list) = o.0.get(&ptr) else {
                        if trace {
                            eprintln!("[graphics-submit] invalid list at index={index}");
                        }
                        return Err(FAULT);
                    };
                    if list.kind != Kind::List {
                        if trace {
                            eprintln!("[graphics-submit] wrong object type at index={index}");
                        }
                        return Err(FAULT);
                    }
                    lists.push(list.handle);
                }
                if trace {
                    eprintln!(
                        "[graphics-submit] queue={:#x} lists={count}",
                        obj.handle.to_u64()
                    );
                }
                if let Err(error) = g.phoenix_v27_execute_guest_lists(obj.handle, &lists, m) {
                    if trace {
                        eprintln!("[graphics-submit] failed: {error:?}");
                    }
                    return Err(FAULT);
                }
                if let Ok(mut ready) = g.poll_ready_fence_events() {
                    ready_events.append(&mut ready);
                }
                if trace {
                    eprintln!(
                        "[graphics-submit] lists={count} pending={}",
                        g.phoenix_v33_pending(obj.handle)
                    );
                }
                Ok(0)
            }
            ("QueueWait", Kind::Queue) => {
                let Some(f) = o.0.get(&a.rdx) else {
                    return Ok(INVALID);
                };
                if f.kind != Kind::Fence {
                    return Ok(INVALID);
                }
                match g.queue_wait(obj.handle, f.handle, a.r8) {
                    Ok(()) => Ok(0),
                    Err(err) => Ok(map_graphics_sync_error(err)),
                }
            }
            ("QueueSignal", Kind::Queue) => {
                let Some(f) = o.0.get(&a.rdx) else {
                    return Ok(INVALID);
                };
                if f.kind != Kind::Fence {
                    return Ok(INVALID);
                }
                let fence_handle = f.handle;
                let fence_cell = f.fence_completed_cell;
                match g.queue_signal(obj.handle, fence_handle, a.r8) {
                    Ok(()) => {
                        g.phoenix_v33_pump(m).map_err(|e| {
                            eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                            FAULT
                        })?;
                        g.phoenix_v36_pump(m).map_err(|e| {
                            eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                            FAULT
                        })?;
                        let value = g.fence_completed_value(fence_handle).map_err(|_| FAULT)?;
                        sync_fence_completed_cell(fence_cell, m, value)?;
                        if let Ok(mut ready) = g.poll_ready_fence_events() {
                            ready_events.append(&mut ready);
                        }
                        Ok(0)
                    }
                    Err(GraphicsError::Unsupported(_)) | Err(_) => Ok(INVALID),
                }
            }
            ("FenceCompleted", Kind::Fence) => {
                g.phoenix_v33_pump(m).map_err(|e| {
                    eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                    FAULT
                })?;
                g.phoenix_v36_pump(m).map_err(|e| {
                    eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                    FAULT
                })?;
                let value = g.fence_completed_value(obj.handle).map_err(|_| FAULT)?;
                sync_fence_completed_cell(obj.fence_completed_cell, m, value)?;
                if let Ok(mut ready) = g.poll_ready_fence_events() {
                    ready_events.append(&mut ready);
                }
                Ok(value)
            }
            ("FenceSignal", Kind::Fence) => match g.fence_signal(obj.handle, a.rdx) {
                Ok(()) => {
                    g.phoenix_v33_pump(m).map_err(|e| {
                        eprintln!("[PHOENIX-V33-PUMP] {e:?}");
                        FAULT
                    })?;
                    g.phoenix_v36_pump(m).map_err(|e| {
                        eprintln!("[PHOENIX-V36-PUMP] {e:?}");
                        FAULT
                    })?;
                    let value = g.fence_completed_value(obj.handle).map_err(|_| FAULT)?;
                    sync_fence_completed_cell(obj.fence_completed_cell, m, value)?;
                    if let Ok(mut ready) = g.poll_ready_fence_events() {
                        ready_events.append(&mut ready);
                    }
                    Ok(0)
                }
                Err(err) => Ok(map_graphics_sync_error(err)),
            },
            _ => Err(FAULT),
        }
    }?;
    for ev in ready_events {
        super::events::signal_event_handle(state, ev);
    }
    Ok(result)
}

pub(super) fn read32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}
pub(super) fn read64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
pub(super) fn read16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

// CXXVIII: bounded seven-argument console placed-buffer ABI.
// Treat undefined buffer layout as COMMON in the software state tracker.
// Preserve the observed descriptor; native Xbox cache flags and GPU writes
// into borrowed guest pages are not implemented by this admission path.
const CXXVIII_MAX_PLACED: usize = 192 * 1024 * 1024;
// PHOENIX_V71_PLACED_BUDGET: guest warmup legitimately places >256 MiB
// before any draw (rerun #41 diagnostic: 304 MiB at failure); the cap is a
// runaway guard, and shadow allocation failure still fails cleanly.
const CXXVIII_MAX_PLACED_TOTAL: usize = 4 * 1024 * 1024 * 1024;

// V36.8: native resource metadata, not an assertion about console swizzle.
fn phoenix_v368_placed_shape(raw: &[u8; 64], cv: &[u8; 20], layout: u64) -> Option<(u64, bool)> {
    let fmt = read32(raw, 32);
    let flags = read32(raw, 48);
    let depth = matches!(fmt, 19 | 20);
    // PHOENIX_V70_PLACED_GENERAL: initial-state/layout values observed from
    // the guest are 3 and 6; extension word 56 must be zero (word 60 may
    // carry the same opaque extension byte as allocation-info descs).
    if read32(raw, 0) != 3
        || read64(raw, 8) != 0
        || read16(raw, 28) != 1
        || read16(raw, 30) != 1
        || read32(raw, 36) != 1
        || read32(raw, 40) != 0
        || read32(raw, 44) != 0
        || !matches!(layout, 3 | 6)
        || raw[56..60].iter().any(|&b| b != 0)
    {
        return None;
    }
    if !(1..=4096).contains(&read64(raw, 16)) || !(1..=4096).contains(&read32(raw, 24)) {
        return None;
    }
    if depth {
        // PHOENIX_V70_DEPTH_FLAGS: guest depth descs carry opaque Xbox
        // bits 23+26 (observed 0x04800002, rerun #33); interpret only the
        // D3D12 depth-stencil bit like the color branch's extension mask.
        if flags & !0x04F00007 != 0 || flags & 2 == 0 || read32(cv, 0) != 20 {
            return None;
        }
        let z = f32::from_bits(read32(cv, 4));
        if !z.is_finite() || !(0.0..=1.0).contains(&z) {
            return None;
        }
    } else {
        // Color formats sized by the standard model below: optimized-clear
        // word must name the resource format, clear components finite, and
        // flags limited to RT/UAV plus the observed Xbox extension bits.
        // PHOENIX_V70_PLACED_FLAGS: Xbox extension flag bits 20-23 are
        // opaque (observed 0x300000 on fmt10/42 descs, 0xC00000 on the
        // fmt10 1280x720 and fmt62 descs in reruns #29); only the D3D12
        // bits 0-2 are interpreted here.
        if flags & !0xF00007 != 0 || flags & 1 == 0 || read32(cv, 0) != fmt {
            return None;
        }
        if (1..=4).any(|i| !f32::from_bits(read32(cv, 4 * i)).is_finite()) {
            return None;
        }
    }
    let base: &[u8; 56] = raw[..56].try_into().ok()?;
    let (size, align) = phoenix_v11_shape(base)?;
    if align != 65536 || size == 0 || size > 128 * 1024 * 1024 {
        return None;
    }
    Some((size, depth))
}
#[cfg(test)]
#[test]
fn phoenix_v36_8_placed_shape() {
    let mut r = [0u8; 64];
    let mut cv = [0u8; 20];
    for (o, v) in [
        (0, 3u32),
        (16, 3840),
        (24, 2160),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (48, 0x00300001),
    ] {
        r[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    cv[..4].copy_from_slice(&65u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&r, &cv, 6),
        Some((8323072, false))
    );
    // PHOENIX_V70_PLACED_GENERAL: layout 3 is the other observed initial
    // state; unobserved layouts still reject.
    assert_eq!(
        phoenix_v368_placed_shape(&r, &cv, 3),
        Some((8323072, false))
    );
    assert!(phoenix_v368_placed_shape(&r, &cv, 0).is_none());
    assert!(phoenix_v368_placed_shape(&r, &cv, 4).is_none());
    // Guest color desc class: fmt10, flags 0x300005, extension byte at 63.
    let mut g = r;
    for (o, v) in [(32, 10u32), (48, 0x300005)] {
        g[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    g[63] = 1;
    let mut gcv = cv;
    gcv[..4].copy_from_slice(&10u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&g, &gcv, 3),
        Some((66387968, false))
    );
    cv[..4].copy_from_slice(&28u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&r, &cv, 6).is_none());
    cv[..4].copy_from_slice(&20u32.to_le_bytes());
    r[32..36].copy_from_slice(&19u32.to_le_bytes());
    r[48..52].copy_from_slice(&2u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&r, &cv, 6).is_some_and(|(_, z)| z));
}

// PHOENIX_V79_PLACED_LINEAR: the guest places a clear-less 2D texture whose
// descriptor layout word is 0x100 (console layout mode 0, linear; the same
// word phoenix_v11_shape already sizes for allocation-info, matching the
// palmetto slot-70 acceptance of layouts 0/1/0x100 as linear) with flags
// 0x300000 (Xbox extension bits only, no RT/DS/UAV bits) and initial layout
// r9 3 or 6 (the guest-observed values the sibling branches above accept).
// It fell through every texture branch (0x102/UAV for 256B_D, clear+RT for
// V36.8) into the buffer fallthrough, which mislabels any r9 != u32::MAX as
// "initial-layout". Admission mirrors the 256B_D clear==0 branch: the format
// rides in clear[0..4] for the placement factory, sizing stays with
// phoenix_v11_shape, and unobserved flag/layout combinations still reject.
fn phoenix_v79_placed_linear_0x100_shape(raw: &[u8; 64], layout: u64) -> bool {
    let flags = read32(raw, 48);
    read32(raw, 0) == 3
        && read32(raw, 36) == 1
        && read32(raw, 44) == 0x100
        && matches!(layout, 3 | 6)
        && (1..=4096).contains(&read64(raw, 16))
        && (1..=4096).contains(&u64::from(read32(raw, 24)))
        && flags & !0x300007 == 0
        && flags & 7 == 0
        && !matches!(read32(raw, 32), 19 | 20)
        && raw[56..60].iter().all(|&b| b == 0)
}
#[cfg(test)]
#[test]
fn phoenix_v79_placed_linear_0x100_gate() {
    // Exact pe-barrierfix1 witness: fmt65 2048x2048, layout word 0x100,
    // flags 0x300000, r9=6 (and the 1024x1024 retry). Sizing for this desc
    // is already covered by phoenix_v11_layout_0x100_linear_a8_shape.
    let mut r = [0u8; 64];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (44, 0x100),
        (48, 0x300000),
    ] {
        r[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert!(phoenix_v79_placed_linear_0x100_shape(&r, 6));
    assert!(phoenix_v79_placed_linear_0x100_shape(&r, 3));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, 0));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, 4));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, u32::MAX as u64));
    // The 0x102 and layout-0 classes stay owned by their existing branches.
    let mut other = r;
    other[44..48].copy_from_slice(&0x102u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&other, 6));
    other.copy_from_slice(&r);
    other[44..48].copy_from_slice(&0u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&other, 6));
    // Any usage bit (RT/DS/UAV) or depth format is outside the witness class.
    for (o, v) in [
        (48, 0x300001u32),
        (48, 0x300002),
        (48, 0x300004),
        (32, 19),
        (32, 20),
        (36, 4),
        (0, 1),
    ] {
        let mut bad = r;
        bad[o..o + 4].copy_from_slice(&v.to_le_bytes());
        assert!(
            !phoenix_v79_placed_linear_0x100_shape(&bad, 6),
            "offset {o} value {v:#x}"
        );
    }
    let mut bad = r;
    bad[56] = 1;
    assert!(!phoenix_v79_placed_linear_0x100_shape(&bad, 6));
    let mut bad = r;
    bad[16..20].copy_from_slice(&4097u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&bad, 6));
}

fn cxxviii_create_placed_resource_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let clear = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 || a.rdx == 0 || a.r8 == 0 || iid == 0 {
        return Ok(INVALID);
    }
    let end = out.checked_add(8).ok_or(FAULT)?;
    let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|stop| out < stop && p < end);
    if overlaps(a.r8, 64) || overlaps(iid, 16) || (clear != 0 && overlaps(clear, 20)) {
        return Ok(INVALID);
    }
    let mut raw = [0u8; 64];
    m.read_bytes(a.r8, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    let width = read64(&raw, 16);
    // CXXIX: log the live descriptor rather than reconstructing stack bytes.
    if enabled {
        let words: Vec<u32> = (0..16).map(|i| read32(&raw, i * 4)).collect();
        eprintln!(
            "[phoenix-cxxix] placed args clear={clear:#x} iid_ptr={iid:#x} iid={requested:02x?} out={out:#x} words={words:08x?}"
        );
    }
    if overlaps(a.rdx, width) {
        return Ok(INVALID);
    }
    let mut o = objects.lock().unwrap();
    for &p in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
        if overlaps(p, size as u64) {
            return Ok(INVALID);
        }
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if !enabled {
        eprintln!("[phoenix-cxxix] placed rejected reason=disabled");
        return Ok(UNSUPPORTED);
    }
    if requested != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }
    let flags = read32(&raw, 48);
    // +4 is ABI alignment padding between Dimension and Alignment.
    // The caller need not initialize it. Keep the meaningful fields and
    // still-unknown console extension bytes strictly validated.
    // PHOENIX_FIRST_LIGHT_V13: classify the live multisampled resource request.
    // This preflight does not create an object or modify backing pages.
    if read32(&raw, 0) == 3 && read32(&raw, 36) > 1 {
        let result = phoenix_v13_msaa_placed_preflight(&raw, clear, a.rdx, a.r9, m);
        eprintln!(
            "[PHOENIX-V13-MSAA-PLACED] base={:#x} layout={:#x} fmt={} flags={:#x} result={result:?}",
            a.rdx,
            a.r9,
            read32(&raw, 32),
            flags
        );
        // PHOENIX_FIRST_LIGHT_V14: map census, not allocation admission.
        if let Ok((size, _, _, _, false)) = result {
            let pages = size.div_ceil(65536);
            if pages <= 16384 {
                let mut missing = 0u64;
                let mut first = None;
                for i in 0..pages {
                    let p = a.rdx.checked_add(i * 65536).ok_or(FAULT)?;
                    if !m.cxxviii_is_physical_span(p, 65536) {
                        missing += 1;
                        if first.is_none() {
                            first = Some(p);
                        }
                    }
                }
                eprintln!(
                    "[PHOENIX-V14-MSAA-MAP] pages={pages} missing={missing} first_missing={first:?}"
                );
                let sparse = m.clxxvii_sparse_backing(a.rdx, size);
                eprintln!(
                    "[PHOENIX-V15-MSAA-BACKING] base={:#x} bytes={size:#x} physical_pages={} sparse={sparse:?} layout={:#x}",
                    a.rdx,
                    pages - missing,
                    a.r9
                );
                // Sparse allocation provenance is not a native texture or lifetime token.
                // Do not remap the VA or publish a texture object before alias/coherence support.
            }
        }
        if std::env::var_os("XENORA_PHOENIX_V16_MSAA").is_some_and(|v| v == "1") {
            if let Ok((size, _, fmt, clear_fmt, physical)) = result {
                // Only the witnessed 4x 2D RT/DS shape and shader-resource
                // initial layout; no invented swizzle or CPU alias contents.
                if (physical || m.clxxvii_sparse_backing(a.rdx, size).is_some())
                    && a.r9 == 6
                    && read16(&raw, 28) == 1
                    && read16(&raw, 30) == 1
                    && read32(&raw, 36) == 4
                    && raw[56..].iter().all(|&b| b == 0)
                    && clear != 0
                    && matches!((fmt, clear_fmt, flags), (28, 28, 1) | (19, 20, 2))
                {
                    if overlaps(a.rdx, size) || overlaps(clear, 20) {
                        return Ok(INVALID);
                    }
                    let mut cv = [0u8; 20];
                    m.read_bytes(clear, &mut cv)
                        .map_err(ExitReason::MemoryFault)?;
                    let Some(dev) =
                        o.0.get(&a.rcx)
                            .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
                    else {
                        return Ok(INVALID);
                    };
                    let dev = dev.handle;
                    let vt = o.2.clone();
                    if vt.len() < 12 {
                        return Err(FAULT);
                    }
                    let desc = crate::graphics::PhoenixV16MsaaDesc {
                        base: a.rdx,
                        bytes: size,
                        width: usize::try_from(width).map_err(|_| FAULT)?,
                        height: read32(&raw, 24) as usize,
                        samples: 4,
                        mip_levels: 1,
                        depth: fmt == 19,
                        clear: cv,
                    };
                    let mut g = state.graphics.lock().unwrap();
                    let h = match g.create_phoenix_v16_msaa(dev, desc) {
                        Ok(h) => h,
                        Err(e) => {
                            eprintln!("[PHOENIX-V16-MSAA] native placement refused: {e:?}");
                            return Ok(UNSUPPORTED);
                        }
                    };
                    raw[4..8].fill(0);
                    raw[52..56].fill(0);
                    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                        Ok(Some(ptr)) => {
                            let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                            obj.cxxviii_placed_desc = Some(raw);
                            obj.resource = Some(ResourceInfo {
                                bytes: size as usize,
                                upload: None,
                                dimension: ResourceDimension::Texture2D,
                                width,
                                height: read32(&raw, 24),
                                mip_levels: 1,
                                format: fmt,
                                initial_state: 0xc0,
                                flags,
                                device_ptr: a.rcx,
                                maps: 0,
                            });
                            if let Err(e) = m.write_u64(out, ptr) {
                                g.destroy_resource(h).map_err(|_| FAULT)?;
                                o.0.remove(&ptr);
                                o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                                m.release_heap_allocation(PROCESS_HEAP, ptr);
                                return Err(ExitReason::MemoryFault(e));
                            }
                            eprintln!(
                                "[PHOENIX-V16-MSAA] native resource={ptr:#x} base={:#x} bytes={size:#x} fmt={fmt} samples=4; rendering not yet connected",
                                a.rdx
                            );
                            return Ok(0);
                        }
                        r => {
                            g.destroy_resource(h).map_err(|_| FAULT)?;
                            return match r {
                                Err(e) => Err(e),
                                _ => Ok(OUT_OF_MEMORY),
                            };
                        }
                    }
                }
            }
        }
        return Ok(UNSUPPORTED);
    }

    // PHOENIX_V70_PLACED_256BD: the guest's SW_256B_D (layout 0x102) UAV
    // texture is placed with NO optimized clear value (clear == 0), so the
    // V36.8 branch below cannot admit it; rerun #21 asserts in the guest
    // after this rejection. Admit the bounded observed shape class through
    // phoenix_v11_shape sizing: 2D, single sample, one mip (enforced by the
    // SW_256B_D shape), layout word 0x102, UAV-class flags (observed
    // 0x300004), initial layout 3 (or 6, the other guest-observed value),
    // word 56 zero. The format rides in clear[0..4] because the placement
    // factory selects single-sample formats from that word when no
    // optimized clear is present; no clear is performed. Guest-backing
    // bytes are console-tiled; detile-on-upload for sampled reads remains
    // a separate classified gap.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && clear == 0
        && read32(&raw, 0) == 3
        && read32(&raw, 36) == 1
        && read32(&raw, 44) == 0x102
        && matches!(a.r9, 3 | 6)
        && (1..=4096).contains(&width)
        && (1..=4096).contains(&u64::from(read32(&raw, 24)))
        && flags & !0x300007 == 0
        && flags & 4 != 0
        && raw[56..60].iter().all(|&b| b == 0)
    {
        let base56: &[u8; 56] = raw[..56].try_into().unwrap();
        if let Some((size, align)) = phoenix_v11_shape(base56)
            .filter(|(size, align)| *align == 65536 && *size > 0 && *size <= 128 * 1024 * 1024)
        {
            if a.rdx % 65536 != 0
                || overlaps(a.rdx, size)
                || (!m.cxxviii_is_physical_span(a.rdx, size)
                    && m.clxxvii_sparse_backing(a.rdx, size).is_none())
            {
                return Ok(INVALID);
            }
            let Some(dev) =
                o.0.get(&a.rcx)
                    .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
            else {
                return Ok(INVALID);
            };
            let dev = dev.handle;
            let vt = o.2.clone();
            if vt.len() < 12 {
                return Err(FAULT);
            }
            let format = read32(&raw, 32);
            let height = read32(&raw, 24);
            // PHOENIX_V70_PLACED_256BD_MIPS: rerun #25 placed an fmt26
            // five-mip chain; resolve the level count as the allocation
            // model does (0 = full chain) and create a mipmapped texture.
            let mips_field = u32::from(read16(&raw, 30));
            let natural = 64 - width.max(u64::from(height)).leading_zeros();
            let levels = if mips_field == 0 { natural } else { mips_field };
            let mut cv = [0u8; 20];
            cv[..4].copy_from_slice(&format.to_le_bytes());
            let desc = crate::graphics::PhoenixV16MsaaDesc {
                base: a.rdx,
                bytes: size,
                width: width as usize,
                height: height as usize,
                samples: 1,
                mip_levels: levels,
                depth: false,
                clear: cv,
            };
            let mut g = state.graphics.lock().unwrap();
            let h = match g.create_phoenix_v16_msaa(dev, desc) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[PHOENIX-V70-PLACED-256BD-REJECT] native={e:?}");
                    return Ok(UNSUPPORTED);
                }
            };
            raw[4..8].fill(0);
            raw[52..56].fill(0);
            match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                Ok(Some(ptr)) => {
                    let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                    obj.cxxviii_placed_desc = Some(raw);
                    obj.resource = Some(ResourceInfo {
                        bytes: size as usize,
                        upload: None,
                        dimension: ResourceDimension::Texture2D,
                        width,
                        height,
                        mip_levels: u16::try_from(levels).unwrap_or(u16::MAX),
                        format,
                        initial_state: 0xc0,
                        flags,
                        device_ptr: a.rcx,
                        maps: 0,
                    });
                    if let Err(e) = m.write_u64(out, ptr) {
                        g.destroy_resource(h).map_err(|_| FAULT)?;
                        o.0.remove(&ptr);
                        o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                        m.release_heap_allocation(PROCESS_HEAP, ptr);
                        return Err(ExitReason::MemoryFault(e));
                    }
                    eprintln!(
                        "[PHOENIX-V70-PLACED-256BD] object={ptr:#x} dxgi={format} bytes={size} samples=1 mips={levels} layout=0x102 native=true; no optimized clear"
                    );
                    return Ok(0);
                }
                other => {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    return match other {
                        Err(e) => Err(e),
                        _ => Ok(OUT_OF_MEMORY),
                    };
                }
            }
        }
    }

    // PHOENIX_V79_PLACED_LINEAR_0X100: clear-less linear-layout (word 0x100)
    // sibling of the 256B_D branch above for the pe-barrierfix1 witness
    // (fmt65 2048x2048/1024x1024, flags 0x300000, r9=6). Same env gate,
    // sizing (phoenix_v11_shape, already linear-aware), backing checks and
    // factory path as 256B_D; only the layout-word/flags class differs.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && clear == 0
        && phoenix_v79_placed_linear_0x100_shape(&raw, a.r9)
    {
        let base56: &[u8; 56] = raw[..56].try_into().unwrap();
        if let Some((size, align)) = phoenix_v11_shape(base56)
            .filter(|(size, align)| *align == 65536 && *size > 0 && *size <= 128 * 1024 * 1024)
        {
            if a.rdx % 65536 != 0
                || overlaps(a.rdx, size)
                || (!m.cxxviii_is_physical_span(a.rdx, size)
                    && m.clxxvii_sparse_backing(a.rdx, size).is_none())
            {
                return Ok(INVALID);
            }
            let Some(dev) =
                o.0.get(&a.rcx)
                    .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
            else {
                return Ok(INVALID);
            };
            let dev = dev.handle;
            let vt = o.2.clone();
            if vt.len() < 12 {
                return Err(FAULT);
            }
            let format = read32(&raw, 32);
            let height = read32(&raw, 24);
            let mips_field = u32::from(read16(&raw, 30));
            let natural = 64 - width.max(u64::from(height)).leading_zeros();
            let levels = if mips_field == 0 { natural } else { mips_field };
            let mut cv = [0u8; 20];
            cv[..4].copy_from_slice(&format.to_le_bytes());
            let desc = crate::graphics::PhoenixV16MsaaDesc {
                base: a.rdx,
                bytes: size,
                width: width as usize,
                height: height as usize,
                samples: 1,
                mip_levels: levels,
                depth: false,
                clear: cv,
            };
            let mut g = state.graphics.lock().unwrap();
            let h = match g.create_phoenix_v16_msaa(dev, desc) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[PHOENIX-V79-PLACED-LINEAR0X100-REJECT] native={e:?}");
                    return Ok(UNSUPPORTED);
                }
            };
            raw[4..8].fill(0);
            raw[52..56].fill(0);
            match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                Ok(Some(ptr)) => {
                    let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                    obj.cxxviii_placed_desc = Some(raw);
                    obj.resource = Some(ResourceInfo {
                        bytes: size as usize,
                        upload: None,
                        dimension: ResourceDimension::Texture2D,
                        width,
                        height,
                        mip_levels: u16::try_from(levels).unwrap_or(u16::MAX),
                        format,
                        initial_state: 0xc0,
                        flags,
                        device_ptr: a.rcx,
                        maps: 0,
                    });
                    if let Err(e) = m.write_u64(out, ptr) {
                        g.destroy_resource(h).map_err(|_| FAULT)?;
                        o.0.remove(&ptr);
                        o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                        m.release_heap_allocation(PROCESS_HEAP, ptr);
                        return Err(ExitReason::MemoryFault(e));
                    }
                    eprintln!(
                        "[PHOENIX-V79-PLACED-LINEAR0X100] object={ptr:#x} dxgi={format} bytes={size} samples=1 mips={levels} layout=0x100 native=true; no optimized clear"
                    );
                    return Ok(0);
                }
                other => {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    return match other {
                        Err(e) => Err(e),
                        _ => Ok(OUT_OF_MEMORY),
                    };
                }
            }
        }
    }

    // V36.8: retain a real native one-sample texture, with independent host
    // layout. The optimized clear is validated metadata, not a GPU clear.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && read32(&raw, 0) == 3
        && read32(&raw, 36) == 1
        && clear != 0
    {
        let mut cv = [0u8; 20];
        m.read_bytes(clear, &mut cv)
            .map_err(ExitReason::MemoryFault)?;
        let Some((size, depth)) = phoenix_v368_placed_shape(&raw, &cv, a.r9) else {
            eprintln!(
                "[PHOENIX-V36.8-PLACED-REJECT] desc={raw:02x?} clear={cv:02x?} layout={:#x}",
                a.r9
            );
            return Ok(UNSUPPORTED);
        };
        if a.rdx % 65536 != 0
            || overlaps(a.rdx, size)
            || (!m.cxxviii_is_physical_span(a.rdx, size)
                && m.clxxvii_sparse_backing(a.rdx, size).is_none())
        {
            return Ok(INVALID);
        }
        let Some(dev) =
            o.0.get(&a.rcx)
                .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
        else {
            return Ok(INVALID);
        };
        let dev = dev.handle;
        let vt = o.2.clone();
        if vt.len() < 12 {
            return Err(FAULT);
        }
        let format = read32(&raw, 32);
        let height = read32(&raw, 24);
        let desc = crate::graphics::PhoenixV16MsaaDesc {
            base: a.rdx,
            bytes: size,
            width: width as usize,
            height: height as usize,
            samples: 1,
            mip_levels: 1,
            depth,
            clear: cv,
        };
        let mut g = state.graphics.lock().unwrap();
        let h = match g.create_phoenix_v16_msaa(dev, desc) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[PHOENIX-V36.8-PLACED-REJECT] native={e:?}");
                return Ok(UNSUPPORTED);
            }
        };
        raw[4..8].fill(0);
        raw[52..56].fill(0);
        match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
            Ok(Some(ptr)) => {
                let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                obj.cxxviii_placed_desc = Some(raw);
                obj.resource = Some(ResourceInfo {
                    bytes: size as usize,
                    upload: None,
                    dimension: ResourceDimension::Texture2D,
                    width,
                    height,
                    mip_levels: 1,
                    format,
                    initial_state: 0xc0,
                    flags,
                    device_ptr: a.rcx,
                    maps: 0,
                });
                if let Err(e) = m.write_u64(out, ptr) {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    o.0.remove(&ptr);
                    o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                    m.release_heap_allocation(PROCESS_HEAP, ptr);
                    return Err(ExitReason::MemoryFault(e));
                }
                eprintln!(
                    "[PHOENIX-V36.8-PLACED] object={ptr:#x} dxgi={format} bytes={size} samples=1 native=true; optimized clear retained as metadata"
                );
                return Ok(0);
            }
            other => {
                g.destroy_resource(h).map_err(|_| FAULT)?;
                return match other {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }

    let rejection = if clear != 0 {
        Some("clear-value")
    } else if a.r9 as u32 != u32::MAX {
        Some("initial-layout")
    } else if a.rdx % 64 != 0 {
        // PHOENIX_V77_PLACED_SUBALIGN: the guest sub-allocates a 16-byte UAV
        // buffer at heap offset 0xc0 (run 58 witness, base 0x1c579c6fc0);
        // texture branches above keep their own 64 KiB checks.
        Some("base-alignment")
    } else if read32(&raw, 0) != 1 {
        Some("dimension")
    } else if read64(&raw, 8) != 0 {
        Some("alignment")
    } else if width == 0 {
        // PHOENIX_V70_PLACED_BUFFER_SIZE: placed buffer sizes need not be
        // 64 KiB multiples (guest: 460800-byte UAV buffer, rerun #35); the
        // heap offset alignment above is what placement requires.
        Some("width")
    } else if read32(&raw, 24) != 1 {
        Some("height")
    } else if read16(&raw, 28) != 1 {
        Some("depth")
    } else if read16(&raw, 30) != 1 {
        Some("mips")
    } else if read32(&raw, 32) != 0 {
        Some("format")
    } else if read32(&raw, 36) != 1 || read32(&raw, 40) != 0 {
        Some("sample")
    } else if read32(&raw, 44) != 1 {
        Some("layout")
    } else if flags & !0x20007 != 0 || flags & 4 == 0 {
        // PHOENIX_V70_PLACED_BUFFER_FLAGS: plain UAV (0x4) observed beside
        // the previously admitted 0x20004 shape.
        Some("flags")
    } else if raw[56..].iter().any(|&b| b != 0) {
        Some("extension-tail")
    } else {
        None
    };
    if let Some(reason) = rejection {
        eprintln!("[phoenix-cxxix] placed rejected reason={reason}");
        return Ok(UNSUPPORTED);
    }
    // Preserve the descriptor's meaningful fields but canonicalize public ABI
    // padding so GetDesc does not expose uninitialized caller stack bytes.
    raw[4..8].fill(0);
    raw[52..56].fill(0);
    if width > CXXVIII_MAX_PLACED as u64 {
        return Ok(OUT_OF_MEMORY);
    }
    let bytes = width as usize;
    // PHOENIX_V70_PLACED_BUFFER_SPARSE: wave49 demand-backed heaps are
    // sparse-backed rather than physical spans (rerun #37 diagnostic);
    // accept the same backing classes as the texture placement branches.
    if !m.cxxviii_is_physical_span(a.rdx, width) && m.clxxvii_sparse_backing(a.rdx, width).is_none()
    {
        return Ok(INVALID);
    }
    let Some(device) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if device.kind != Kind::Device {
        return Ok(INVALID);
    }
    if device.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let dev = device.handle;
    let total: usize =
        o.0.values()
            .filter(|x| x.cxxviii_placed_desc.is_some())
            .filter_map(|x| x.resource.as_ref().map(|r| r.bytes))
            .sum();
    if total.saturating_add(bytes) > CXXVIII_MAX_PLACED_TOTAL {
        eprintln!(
            "[phoenix-cxxix] placed rejected reason=total-budget total={total} bytes={bytes} base={:#x}",
            a.rdx
        );
        return Ok(OUT_OF_MEMORY);
    }
    // A distinct view overlapping an existing borrowed buffer would require
    // stronger alias ordering; admit only non-overlapping placed objects.
    let stop = a.rdx.checked_add(width).ok_or(FAULT)?;
    for r in
        o.0.values()
            .filter(|x| x.cxxviii_placed_desc.is_some())
            .filter_map(|x| x.resource.as_ref())
    {
        if let Some(p) = r.upload {
            if a.rdx < p.checked_add(r.bytes as u64).ok_or(FAULT)? && p < stop {
                return Ok(INVALID);
            }
        }
    }
    let vt = o.2.clone();
    if vt.len() < 12 {
        return Err(FAULT);
    }
    let desc = ResourceDesc {
        dimension: ResourceDimension::Buffer,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: false,
    };
    let mut g = state.graphics.lock().unwrap();
    let Ok(h) = g.create_committed_resource(dev, desc, ResourceStates::COMMON, Some(a.rdx)) else {
        eprintln!(
            "[phoenix-cxxix] placed rejected reason=create-committed base={:#x} width={width}",
            a.rdx
        );
        return Ok(OUT_OF_MEMORY);
    };
    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
        Ok(Some(ptr)) => {
            let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
            obj.cxxviii_placed_desc = Some(raw);
            obj.resource = Some(ResourceInfo {
                bytes,
                upload: Some(a.rdx),
                dimension: ResourceDimension::Buffer,
                width,
                height: 1,
                mip_levels: 1,
                format: 0,
                initial_state: 0,
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            eprintln!(
                "[phoenix-cxxviii] placed buffer object={ptr:#x} base={:#x} bytes={bytes} flags={flags:#x} layout=undefined backing=borrowed-guest",
                a.rdx
            );
            Ok(0)
        }
        result => {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

/// Report the real allocation and optimized clear requirements without reducing
/// a multisample texture to a one-sample buffer or changing the guest result.
fn phoenix_v13_msaa_placed_preflight(
    raw: &[u8; 64],
    clear: u64,
    base: u64,
    layout: u64,
    m: &GuestMemory,
) -> Result<(u64, u64, u32, u32, bool), &'static str> {
    if read32(raw, 0) != 3 || !matches!(read32(raw, 36), 2 | 4 | 8) {
        return Err("not MSAA texture2D");
    }
    let desc: &[u8; 56] = raw[..56].try_into().map_err(|_| "descriptor length")?;
    let (size, alignment) = phoenix_v11_shape(desc).ok_or("allocation shape unsupported")?;
    if base % alignment != 0 {
        return Err("MSAA placement alignment");
    }
    if base.checked_add(size).is_none() {
        return Err("placement overflow");
    }
    let mut value = [0u8; 20];
    if clear != 0 {
        m.read_bytes(clear, &mut value)
            .map_err(|_| "unreadable optimized clear")?;
    }
    let fmt = read32(raw, 32);
    let flags = read32(raw, 48);
    let clear_fmt = read32(&value, 0);
    if clear != 0 {
        // DXGI 19 is R32G8X24_TYPELESS, 20 is D32_FLOAT_S8X24_UINT.
        let compatible =
            clear_fmt == fmt || (fmt == 19 && clear_fmt == 20) || (fmt == 27 && clear_fmt == 28);
        if !compatible {
            return Err("incompatible optimized clear format");
        }
        if flags & 2 != 0 && clear_fmt == 20 {
            let depth = f32::from_bits(read32(&value, 4));
            if !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
                return Err("invalid depth clear");
            }
        }
        if flags & 3 == 0 {
            return Err("clear without RT/DS flag");
        }
    }
    if layout > u32::MAX as u64 {
        return Err("layout overflow");
    }
    Ok((
        size,
        alignment,
        fmt,
        clear_fmt,
        m.cxxviii_is_physical_span(base, size),
    ))
}

// Phoenix CXLIX: bounded experimental display-resource allocation.
// Preserve observed resource metadata without claiming Xbox tiling support.
fn cxlix_create_committed_resource3_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled {
        return Err(FAULT);
    }

    let layout = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let clear = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let session = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let cast_count = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    let cast_formats = a.get(8, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(9, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(10, m).map_err(ExitReason::MemoryFault)?;

    if a.rdx == 0 || a.r9 == 0 || out == 0 || clear == 0 || iid == 0 {
        return Ok(INVALID);
    }

    let out_end = out.checked_add(8).ok_or(FAULT)?;

    let overlaps = |ptr: u64, len: u64| {
        ptr.checked_add(len)
            .is_none_or(|end| out < end && ptr < out_end)
    };

    if overlaps(a.rdx, 20) || overlaps(a.r9, 64) || overlaps(clear, 20) || overlaps(iid, 16) {
        return Ok(INVALID);
    }

    let mut o = objects.lock().unwrap();

    for &ptr in o.0.keys() {
        let len = m.heap_allocation_size(PROCESS_HEAP, ptr).ok_or(FAULT)?;

        if overlaps(ptr, len as u64) {
            return Ok(INVALID);
        }
    }

    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;

    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;

    if read_iid(m, iid)? != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }

    if a.r8 != 8 || layout != 3 || session != 0 || cast_count != 0 || cast_formats != 0 {
        eprintln!("[CXLIX] unsupported creation arguments");
        return Ok(UNSUPPORTED);
    }

    let mut heap = [0u8; 20];
    let mut raw = [0u8; 64];
    let mut optimized_clear = [0u8; 20];

    m.read_bytes(a.rdx, &mut heap)
        .map_err(ExitReason::MemoryFault)?;

    m.read_bytes(a.r9, &mut raw)
        .map_err(ExitReason::MemoryFault)?;

    m.read_bytes(clear, &mut optimized_clear)
        .map_err(ExitReason::MemoryFault)?;

    if read32(&heap, 0) != 1
        || read32(&heap, 4) != 0
        || read32(&heap, 8) != 0
        || read32(&heap, 12) != 1
        || read32(&heap, 16) != 1
    {
        eprintln!("[CXLIX] unsupported heap properties");
        return Ok(UNSUPPORTED);
    }

    let width = read64(&raw, 16);
    let height = read32(&raw, 24);
    let flags = read32(&raw, 48);

    if read32(&raw, 0) != 3
        || read64(&raw, 8) != 0
        || !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || read16(&raw, 28) != 1
        || read16(&raw, 30) != 1
        || read32(&raw, 32) != 28
        || read32(&raw, 36) != 1
        || read32(&raw, 40) != 0
        || read32(&raw, 44) != 0
        || flags != 0x00300005
        || raw[52..].iter().any(|&b| b != 0)
    {
        eprintln!(
            "[CXLIX] unsupported resource description width={width} height={height} flags={flags:#x}"
        );
        return Ok(UNSUPPORTED);
    }

    if read32(&optimized_clear, 0) != 28 || optimized_clear[4..].iter().any(|&b| b != 0) {
        eprintln!("[CXLIX] unsupported optimized clear value");
        return Ok(UNSUPPORTED);
    }

    let bytes = width
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(4))
        .ok_or(FAULT)?;

    const MAX_DISPLAY_RESOURCE: u64 = 64 * 1024 * 1024;
    const MAX_DISPLAY_TOTAL: u64 = 256 * 1024 * 1024;

    if bytes > MAX_DISPLAY_RESOURCE {
        return Ok(OUT_OF_MEMORY);
    }

    let total: u64 =
        o.0.values()
            .filter(|x| x.cxxviii_placed_desc.is_none())
            .filter_map(|x| x.resource.as_ref())
            .map(|r| r.bytes as u64)
            .sum();

    if total.saturating_add(bytes) > MAX_DISPLAY_TOTAL {
        eprintln!("[CXLIX] display resource budget exhausted");
        return Ok(OUT_OF_MEMORY);
    }

    let Some(device) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };

    if device.kind != Kind::Device {
        return Ok(INVALID);
    }

    if device.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }

    let dev = device.handle;
    let vt = o.2.clone();

    if vt.len() < 12 {
        return Err(FAULT);
    }

    let desc = ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width,
        height,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: true,
    };

    // Public enhanced-barrier mapping:
    // layout 3 = UNORDERED_ACCESS.
    let initial = ResourceStates::UNORDERED_ACCESS;

    let mut g = state.graphics.lock().unwrap();

    let handle = match g.create_committed_resource(dev, desc, initial, None) {
        Ok(h) => h,
        Err(error) => {
            eprintln!("[CXLIX] allocation failed: {error:?}");
            return Ok(OUT_OF_MEMORY);
        }
    };

    match allocate(m, &mut o, Kind::Resource, handle, Some(a.rcx), &vt) {
        Ok(Some(ptr)) => {
            o.0.get_mut(&ptr).ok_or(FAULT)?.resource = Some(ResourceInfo {
                bytes: bytes as usize,
                upload: None,
                dimension: ResourceDimension::Texture2D,
                width,
                height,
                mip_levels: 1,
                format: 28,
                initial_state: initial.0,
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });

            if let Err(error) = m.write_u64(out, ptr) {
                g.destroy_resource(handle).map_err(|_| FAULT)?;
                o.0.remove(&ptr);
                o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                m.release_heap_allocation(PROCESS_HEAP, ptr);
                return Err(ExitReason::MemoryFault(error));
            }

            eprintln!(
                "[CXLIX] committed texture object={ptr:#x} handle={handle:?} width={width} height={height} bytes={bytes} flags={flags:#x} layout={layout} state={:#x}",
                initial.0
            );

            Ok(0)
        }
        other => {
            g.destroy_resource(handle).map_err(|_| FAULT)?;

            match other {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

fn new_resource(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let initial = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let clear = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    if out != 0 {
        m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    }
    if read_iid(m, iid)? != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 || a.r9 == 0 {
        return Ok(INVALID);
    }

    if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
        let mut heap = [0u8; 20];
        let mut desc = [0u8; 56];

        if m.read_bytes(a.rdx, &mut heap).is_ok() && m.read_bytes(a.r9, &mut desc).is_ok() {
            eprintln!(
                "[CXCIV-resource] heap={heap:02x?} desc={desc:02x?} heap_flags={:#x} initial={initial:#x} clear={clear:#x} dimension={} width={} height={} depth={} mips={} format={} layout={} flags={:#x}",
                a.r8,
                read32(&desc, 0),
                read64(&desc, 16),
                read32(&desc, 24),
                read16(&desc, 28),
                read16(&desc, 30),
                read32(&desc, 32),
                read32(&desc, 44),
                read32(&desc, 48),
            );
        }
    }

    if a.r8 as u32 != 0 || clear != 0 {
        return Ok(UNSUPPORTED);
    }
    let mut heap = [0u8; 20];
    let mut raw = [0u8; 56];
    m.read_bytes(a.rdx, &mut heap)
        .map_err(ExitReason::MemoryFault)?;
    m.read_bytes(a.r9, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let heap_type = read32(&heap, 0);
    if !matches!(heap_type, 1 | 2 | 3)
        || read32(&heap, 4) != 0
        || read32(&heap, 8) != 0
        || read32(&heap, 12) > 1
        || read32(&heap, 16) > 1
    {
        return Ok(UNSUPPORTED);
    }
    let width = read64(&raw, 16);
    let height = read32(&raw, 24);
    let depth = read16(&raw, 28);
    let mips = read16(&raw, 30);
    let actual_mips = if mips == 0 { 1 } else { mips };
    let format = read32(&raw, 32);
    let layout = read32(&raw, 44);
    let flags = read32(&raw, 48);
    let v366_rt = std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
        && heap_type == 1
        && read32(&raw, 0) == 3
        && actual_mips == 1
        && flags & 1 != 0
        && format != 28
        && crate::graphics_pipeline::phoenix_v36_6_color_bpp(format).is_some();

    // PHOENIX_GRAPHICS_BATCH_V4: shared layout decision for resource creation.
    let experimental_r8 = if super::xg_linear_computer::experimental_xg_enabled() {
        super::xg_linear_computer::phoenix_v4_surface_mode(&raw)
    } else {
        None
    };

    if (!matches!(read64(&raw, 8), 0 | 65536) && experimental_r8.is_none())
        || depth != 1
        || !(1..=12).contains(&actual_mips)
        || read32(&raw, 36) != 1
        || read32(&raw, 40) != 0
    {
        return Ok(UNSUPPORTED);
    }
    // READBACK heaps require a buffer in COPY_DEST state.
    if heap_type == 3
        && (read32(&raw, 0) != 1
            || initial != 0x400
            || flags != 0
            || mips != 1
            || width == 0
            || width > 16 * 1024 * 1024)
    {
        return Ok(UNSUPPORTED);
    }

    // Experimental authored layout mapping only. Not a verified Scarlett ABI.
    // Keep this disabled by default; unknown layouts and flags stay rejected.
    let standard_swizzle = if experimental_r8.is_some()
        || std::env::var_os("XENORA_EXPERIMENTAL_STANDARD_TILED_TEXTURES").is_some_and(|v| v == "1")
    {
        use xenora_texture::SwizzleMode;
        match experimental_r8.unwrap_or(layout) {
            0x101 => Some(SwizzleMode::Micro256BS),
            0x105 => Some(SwizzleMode::Block4KBS),
            0x109 => Some(SwizzleMode::Block64KBS),
            _ => None,
        }
    } else {
        None
    };
    let (dimension, bytes, rgba8, tex_format) = match read32(&raw, 0) {
        3 if standard_swizzle.is_some()
            && heap_type == 1
            && (1..=u64::from(crate::graphics::MAX_STANDARD_TILED_DIMENSION)).contains(&width)
            && (1..=crate::graphics::MAX_STANDARD_TILED_DIMENSION).contains(&height)
            && mips == 1
            && depth == 1
            && matches!(format, 28 | 61)
            && (flags == 0 || experimental_r8.is_some())
            && initial == 0 =>
        {
            let Some((bytes, _)) = super::xg_linear_computer::compute_surface_allocation(&raw)
                .or_else(|| {
                    experimental_r8.and_then(|_| {
                        super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
                    })
                })
            else {
                return Ok(UNSUPPORTED);
            };
            (
                ResourceDimension::Texture2D,
                bytes,
                format == 28,
                TextureFormat::from_dxgi(format),
            )
        }
        1 if width > 0
            && height == 1
            && actual_mips == 1
            && format == 0
            && layout == 1
            && matches!(flags, 0 | 4) =>
        {
            if (heap_type == 2 && initial != GENERIC_READ)
                || (heap_type == 1
                    && !matches!(initial, 0 | 1 | 2 | 8 | 0x40 | 0x80 | 0x400 | 0x800))
            {
                return Ok(UNSUPPORTED);
            }
            (ResourceDimension::Buffer, width, false, None)
        }
        3 if heap_type == 1
            && (1..=4096).contains(&width)
            && (1..=4096).contains(&height)
            && (matches!(format, 28 | 29 | 42 | 71 | 87 | 91 | 40 | 45) || v366_rt)
            && layout == 0
            && flags & !7 == 0
            && matches!(
                initial,
                0 | 4 | 8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x400 | 0x800
            ) =>
        {
            let max_dim = width.max(u64::from(height));
            if (1u64 << (actual_mips - 1)) > max_dim {
                return Ok(UNSUPPORTED);
            }
            if let Some(tf) = TextureFormat::from_dxgi(format) {
                let sz = tf.level_offset(width as u32, height, u32::from(actual_mips));
                (
                    ResourceDimension::Texture2D,
                    sz as u64,
                    format == 28,
                    Some(tf),
                )
            } else {
                (
                    ResourceDimension::Texture2D,
                    width
                        * u64::from(height)
                        * if v366_rt {
                            crate::graphics_pipeline::phoenix_v36_6_color_bpp(format).unwrap()
                                as u64
                        } else {
                            4
                        },
                    !v366_rt && matches!(format, 28 | 29 | 87 | 91),
                    None,
                )
            }
        }
        _ => return Ok(UNSUPPORTED),
    };
    if bytes > MAX_RESOURCE_BYTES as u64 {
        return Ok(OUT_OF_MEMORY);
    }
    let bytes = bytes as usize;
    let mut o = objects.lock().unwrap();
    let Some(device) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if device.kind != Kind::Device {
        return Ok(INVALID);
    }
    if device.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let dev = device.handle;
    if out == 0 {
        return Ok(1);
    }
    let total: usize =
        o.0.values()
            .filter(|x| x.cxxviii_placed_desc.is_none())
            .filter_map(|x| x.resource.as_ref().map(|r| r.bytes))
            .sum();
    if total.saturating_add(bytes) > MAX_TOTAL_RESOURCE_BYTES
        || o.0.len() >= PHOENIX_CXXIII_MAX_COM_OBJECTS
    {
        return Ok(OUT_OF_MEMORY);
    }
    let backing = if matches!(heap_type, 2 | 3) {
        let Ok(at) = m.map_com_object_allocation(bytes) else {
            return Ok(OUT_OF_MEMORY);
        };
        Some(at)
    } else {
        None
    };
    let desc = ResourceDesc {
        dimension,
        width,
        height,
        depth_or_array_size: depth,
        mip_levels: actual_mips,
        format_rgba8: rgba8,
    };
    let mut g = state.graphics.lock().unwrap();
    let use_tex_mips = tex_format.is_some()
        && (actual_mips > 1
            || (width <= u64::from(MAX_TEXTURE_DIMENSION) && height <= MAX_TEXTURE_DIMENSION));
    let created = if let Some(swizzle) = standard_swizzle {
        let mut tiled = Vec::new();
        if tiled.try_reserve_exact(bytes).is_err() {
            return Ok(OUT_OF_MEMORY);
        }
        tiled.resize(bytes, 0);
        g.create_committed_standard_texture2d_format(
            dev,
            width as u32,
            height,
            tex_format.expect("validated format"),
            swizzle,
            &tiled,
        )
    } else if use_tex_mips {
        g.create_committed_texture2d_mips(
            dev,
            width as u32,
            height,
            u32::from(actual_mips),
            format,
            ResourceStates(initial),
            backing,
        )
    } else {
        g.create_committed_resource_with_texture_format(
            dev,
            desc,
            tex_format,
            ResourceStates(initial),
            backing,
        )
    };
    let h = match created {
        Ok(h) => h,
        Err(_) => {
            if let Some(at) = backing {
                m.release_heap_allocation(PROCESS_HEAP, at);
            }
            return Ok(UNSUPPORTED);
        }
    };
    if v366_rt {
        if standard_swizzle.is_some() || g.phoenix_v36_6_set_attachment_format(h, format).is_err() {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            return Ok(UNSUPPORTED);
        }
        eprintln!("[PHOENIX-V36.6-RESOURCE] dxgi={format} extent={width}x{height} bytes={bytes}");
    }
    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), vt) {
        Ok(Some(ptr)) => {
            o.0.get_mut(&ptr).unwrap().resource = Some(ResourceInfo {
                bytes,
                upload: backing,
                dimension,
                width,
                height,
                mip_levels: actual_mips,
                format,
                initial_state: initial,
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            if let Some(at) = backing
                && !m.release_heap_allocation(PROCESS_HEAP, at)
            {
                return Err(FAULT);
            }
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
fn valid_range(m: &GuestMemory, ptr: u64, size: usize) -> Result<bool, ExitReason> {
    if ptr == 0 {
        return Ok(true);
    }
    let mut raw = [0u8; 16];
    m.read_bytes(ptr, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    Ok(read64(&raw, 0) <= size as u64 && read64(&raw, 8) <= size as u64)
}
fn resource_map(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    if a.rdx as u32 != 0 {
        return Ok(INVALID);
    }
    let mut o = objects.lock().unwrap();
    let Some(info) = o.0.get_mut(&a.rcx).and_then(|x| x.resource.as_mut()) else {
        return Ok(INVALID);
    };
    let Some(at) = info.upload else {
        return Ok(UNSUPPORTED);
    };
    if !valid_range(m, a.r8, info.bytes)? {
        return Ok(INVALID);
    }
    let Some(next) = info.maps.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    if a.r9 != 0 {
        m.write_u64(a.r9, at).map_err(ExitReason::MemoryFault)?;
    }
    info.maps = next;
    Ok(0)
}
fn resource_unmap(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let mut o = objects.lock().unwrap();
    let Some(info) = o.0.get_mut(&a.rcx).and_then(|x| x.resource.as_mut()) else {
        return Err(FAULT);
    };
    if a.rdx as u32 != 0
        || info.upload.is_none()
        || info.maps == 0
        || !valid_range(m, a.r8, info.bytes)?
    {
        return Err(FAULT);
    }
    info.maps -= 1;
    Ok(0)
}
fn list_copy_buffer(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let src_offset = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let count = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let alloc =
        o.0.get(&list.parent.ok_or(FAULT)?)
            .filter(|x| x.kind == Kind::Allocator)
            .ok_or(FAULT)?;
    let dst =
        o.0.get(&a.rdx)
            .filter(|x| x.kind == Kind::Resource)
            .ok_or(FAULT)?;
    let src =
        o.0.get(&a.r9)
            .filter(|x| x.kind == Kind::Resource)
            .ok_or(FAULT)?;
    let di = dst.resource.as_ref().ok_or(FAULT)?;
    let si = src.resource.as_ref().ok_or(FAULT)?;
    if dst.parent != alloc.parent
        || src.parent != alloc.parent
        || di.dimension != ResourceDimension::Buffer
        || si.dimension != ResourceDimension::Buffer
        || count == 0
    {
        return Err(FAULT);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .phoenix_v27_cmd_copy_buffer_region(
            list.handle,
            dst.handle,
            a.r8,
            src.handle,
            src_offset,
            count,
        )
        .map_err(|_| FAULT)?;
    Ok(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeapDescriptor {
    heap_type: u32,
    count: u32,
    flags: u32,
    node_mask: u32,
    requested_address: u64,
    byte_span: u64,
}

/// Input layout of the descriptor a caller passes to `CreateDescriptorHeap`.
///
/// The layout is chosen by the caller, never by how the bytes look. A caller
/// that declares the public 16-byte `D3D12_DESCRIPTOR_HEAP_DESC` owns exactly
/// those 16 bytes, and a caller that declares the experimental 32-byte
/// candidate owns all 32. Bytes past a caller's descriptor are not read to
/// decide which layout it meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapLayout {
    /// The public 16-byte `D3D12_DESCRIPTOR_HEAP_DESC`: four 32-bit words for
    /// type, count, flags and node mask.
    Standard16,
    /// Experimental candidate, inferred from local traces and not a verified
    /// Xbox ABI: the standard words followed by a 64-bit requested CPU address
    /// and a 64-bit byte span.
    Extended32,
}

impl HeapLayout {
    const fn len(self) -> usize {
        match self {
            Self::Standard16 => 16,
            Self::Extended32 => 32,
        }
    }

    const fn trace_name(self) -> &'static str {
        match self {
            Self::Standard16 => "Standard16",
            Self::Extended32 => "Extended32",
        }
    }
}

fn parse_heap_descriptor(raw: &[u8], layout: HeapLayout) -> Option<HeapDescriptor> {
    if raw.len() < layout.len() {
        return None;
    }
    let read64 = |offset| Some(u64::from_le_bytes(raw[offset..offset + 8].try_into().ok()?));
    Some(HeapDescriptor {
        heap_type: read32(raw, 0),
        count: read32(raw, 4),
        flags: read32(raw, 8),
        node_mask: read32(raw, 12),
        requested_address: if layout == HeapLayout::Extended32 {
            read64(16)?
        } else {
            0
        },
        byte_span: if layout == HeapLayout::Extended32 {
            read64(24)?
        } else {
            0
        },
    })
}

/// How the heap-start vtable methods return their eight-byte handles. This is
/// a property of the whole session: every heap shares one vtable, so a caller
/// reads a handle the same way whichever input layout created the heap. It is
/// deliberately independent of [`HeapLayout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapHandleAbi {
    /// The Win64 aggregate return: `GetCPUDescriptorHandleForHeapStart`
    /// returns the eight-byte handle in `RAX`.
    Register,
    /// The authored desktop fixture form: the handle is written through the
    /// caller's output pointer, which is returned.
    OutputPointer,
}

/// Which input layout each `CreateDescriptorHeap` call site declares.
///
/// A call site is identified by the guest return address found just above its
/// stack frame when the service is entered. Unlisted call sites use the
/// session default. The layout is never inferred from the descriptor bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HeapLayoutPolicy {
    default: HeapLayout,
    standard_callers: Vec<u64>,
    extended_callers: Vec<u64>,
}

const HEAP_LAYOUT_VAR: &str = "XENORA_CLXXII_HEAP_LAYOUT";
const HEAP_STANDARD_CALLERS_VAR: &str = "XENORA_CLXXII_STANDARD_HEAP_CALLERS";
const HEAP_EXTENDED_CALLERS_VAR: &str = "XENORA_CLXXII_EXTENDED_HEAP_CALLERS";
const HEAP_HANDLE_ABI_VAR: &str = "XENORA_CLXXII_HEAP_HANDLE_ABI";

/// Comma-separated guest return addresses. Each entry is hexadecimal with an
/// optional `0x` prefix or decimal, exactly as the heap trace prints it.
fn parse_caller_list(raw: &str) -> Result<Vec<u64>, String> {
    raw.split(',')
        .filter(|entry| !entry.trim().is_empty())
        .map(|entry| {
            let entry = entry.trim();
            let digits = entry
                .strip_prefix("0x")
                .or_else(|| entry.strip_prefix("0X"));
            match digits {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => entry.parse(),
            }
            .map_err(|_| format!("unrecognized guest address {entry:?}"))
        })
        .collect()
}

/// The older switches are enabled by any value, including `0`. Keep that
/// meaning so an existing command line behaves exactly as before.
fn env_var_present(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

impl HeapLayoutPolicy {
    /// Read the explicit per-call-site policy. A malformed list is reported
    /// once and disables that list rather than silently dropping entries.
    fn from_env() -> Self {
        let read_list = |name: &str, what: &str| {
            let Some(raw) = std::env::var_os(name) else {
                return Vec::new();
            };
            let text = raw.to_string_lossy();
            match parse_caller_list(&text) {
                Ok(list) => list,
                Err(error) => {
                    eprintln!("[phoenix-clxxii] ignoring {name}={text:?}: {error} ({what})");
                    Vec::new()
                }
            }
        };
        Self {
            default: session_heap_layout(),
            standard_callers: read_list(
                HEAP_STANDARD_CALLERS_VAR,
                "expected the public 16-byte callers",
            ),
            extended_callers: read_list(
                HEAP_EXTENDED_CALLERS_VAR,
                "expected the 32-byte candidate callers",
            ),
        }
    }

    fn select(&self, return_address: Option<u64>) -> HeapLayout {
        let Some(address) = return_address else {
            return self.default;
        };
        if self.standard_callers.contains(&address) {
            HeapLayout::Standard16
        } else if self.extended_callers.contains(&address) {
            HeapLayout::Extended32
        } else {
            self.default
        }
    }
}

/// Session default when a call site is not listed and no explicit layout is
/// configured. Without `XENORA_CLXXII_HEAP_LAYOUT`, the older
/// `XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning so existing
/// command lines are unchanged.
fn session_heap_layout() -> HeapLayout {
    if let Some(raw) = std::env::var_os(HEAP_LAYOUT_VAR) {
        return match raw.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "standard" | "standard16" => HeapLayout::Standard16,
            "extended" | "extended32" => HeapLayout::Extended32,
            _ => {
                eprintln!(
                    "[phoenix-clxxii] ignoring {HEAP_LAYOUT_VAR}={raw:?}: expected standard or extended"
                );
                HeapLayout::Standard16
            }
        };
    }
    if env_var_present("XENORA_CXXX_EXTENDED_HEAP") {
        HeapLayout::Extended32
    } else {
        HeapLayout::Standard16
    }
}

/// Session-wide handle-return ABI. Without `XENORA_CLXXII_HEAP_HANDLE_ABI`,
/// the older `XENORA_CXXX_EXTENDED_HEAP` switch keeps its historical meaning.
fn session_heap_handle_abi() -> HeapHandleAbi {
    if let Some(raw) = std::env::var_os(HEAP_HANDLE_ABI_VAR) {
        return match raw.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "rax" | "register" => HeapHandleAbi::Register,
            "out-pointer" | "pointer" => HeapHandleAbi::OutputPointer,
            _ => {
                eprintln!(
                    "[phoenix-clxxii] ignoring {HEAP_HANDLE_ABI_VAR}={raw:?}: expected rax or out-pointer"
                );
                HeapHandleAbi::OutputPointer
            }
        };
    }
    if env_var_present("XENORA_CXXX_EXTENDED_HEAP") {
        HeapHandleAbi::Register
    } else {
        HeapHandleAbi::OutputPointer
    }
}

/// The guest return address of the service call, or `None` when the stack
/// slot is unreadable or holds no code address.
fn caller_return_address(m: &GuestMemory, a: &Win64Args) -> Option<u64> {
    m.read_u64(a.rsp).ok().filter(|address| *address != 0)
}

/// `8efb471d-616c-4f49-90f7-127b7b63fa51`, the text order of a GUID in memory.
fn guid_text(iid: &[u8; 16]) -> String {
    let word = |at| u16::from_le_bytes([iid[at], iid[at + 1]]);
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_le_bytes([iid[0], iid[1], iid[2], iid[3]]),
        word(4),
        word(6),
        iid[8],
        iid[9],
        iid[10],
        iid[11],
        iid[12],
        iid[13],
        iid[14],
        iid[15]
    )
}

fn new_rtv_heap(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let trace = std::env::var_os("XENORA_CXXX_HEAP_TRACE").is_some();
    let policy = HeapLayoutPolicy::from_env();
    let return_address = caller_return_address(m, a);
    let layout = policy.select(return_address);
    let mut reason = "none";
    let result = new_rtv_heap_core(state, objects, vt, a, m, layout, &mut reason);
    if trace {
        eprintln!(
            "[phoenix-cxxx] CreateDescriptorHeap device={:#x} layout={} return={return_address:#x?} desc_ptr={:#x} iid={} output={:#x} {} hresult={} reason={reason}",
            a.rcx,
            layout.trace_name(),
            a.rdx,
            heap_caller_identity(m, a),
            a.r9,
            HeapCallerBytes::read(m, a.rdx),
            match &result {
                Ok(hr) => format!("{hr:#010x}"),
                Err(error) => format!("trap={error:?}"),
            }
        );
    }
    result
}

/// Interface identity of a heap creation call, for the trace only: the
/// requested IID in text order, or why it could not be read.
fn heap_caller_identity(m: &GuestMemory, a: &Win64Args) -> String {
    if a.r8 == 0 {
        return "iid=none".to_owned();
    }
    let mut iid = [0u8; 16];
    match m.read_bytes(a.r8, &mut iid) {
        Ok(()) => format!("iid={}", guid_text(&iid)),
        Err(_) => "iid=unreadable".to_owned(),
    }
}

/// The bytes at the descriptor pointer, for the trace only. The first four
/// words are every layout's descriptor. The last four are read when mapped so
/// the log shows what follows a `Standard16` caller's descriptor, but they
/// never take part in selecting or validating a layout.
struct HeapCallerBytes {
    head: [Option<u32>; 4],
    tail: [Option<u32>; 4],
}

impl HeapCallerBytes {
    fn read(m: &GuestMemory, at: u64) -> Self {
        let word = |index: usize| {
            let mut bytes = [0u8; 4];
            at.checked_add((index * 4) as u64)
                .and_then(|address| m.read_bytes(address, &mut bytes).ok())
                .map(|_| u32::from_le_bytes(bytes))
        };
        let all: Vec<Option<u32>> = (0..8).map(word).collect();
        Self {
            head: [all[0], all[1], all[2], all[3]],
            tail: [all[4], all[5], all[6], all[7]],
        }
    }
}

impl std::fmt::Display for HeapCallerBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "desc_words=[")?;
        for (index, word) in self.head.iter().enumerate() {
            if index > 0 {
                write!(f, ",")?;
            }
            match word {
                Some(value) => write!(f, "{value:08x}")?,
                None => write!(f, "unreadable")?,
            }
        }
        write!(f, "] following=[")?;
        for (index, word) in self.tail.iter().enumerate() {
            if index > 0 {
                write!(f, ",")?;
            }
            match word {
                Some(value) => write!(f, "{value:08x}")?,
                None => write!(f, "unreadable")?,
            }
        }
        write!(f, "]")
    }
}

#[cfg(test)]
fn new_rtv_heap_inner(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    layout: HeapLayout,
) -> Result<u64, ExitReason> {
    let mut reason = "none";
    new_rtv_heap_core(state, objects, vt, a, m, layout, &mut reason)
}

fn new_rtv_heap_core(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    layout: HeapLayout,
    reason: &mut &'static str,
) -> Result<u64, ExitReason> {
    macro_rules! reject {
        ($hr:expr, $why:literal) => {{
            *reason = $why;
            return Ok($hr);
        }};
    }
    if a.r9 == 0 {
        reject!(INVALID, "null output pointer");
    }
    m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    if read_iid(m, a.r8)? != Some(RTV_HEAP) {
        reject!(NO_INTERFACE, "unsupported descriptor heap IID");
    }
    if a.rdx == 0 {
        reject!(INVALID, "null heap descriptor");
    }
    let mut d = [0u8; 32];
    // Read exactly the bytes the caller's declared layout owns.
    m.read_bytes(a.rdx, &mut d[..layout.len()])
        .map_err(ExitReason::MemoryFault)?;
    let desc = parse_heap_descriptor(&d, layout).ok_or(FAULT)?;
    let HeapDescriptor {
        heap_type,
        count,
        flags,
        node_mask,
        requested_address,
        byte_span,
    } = desc;
    if !(1..=MAX_COM_HEAP_DESCRIPTORS).contains(&count) {
        reject!(
            UNSUPPORTED,
            "descriptor count outside experimental capacity"
        );
    }
    if node_mask > 1 {
        reject!(UNSUPPORTED, "unsupported node mask");
    }
    if layout == HeapLayout::Extended32 {
        let expected = u64::from(count) * RTV_INCREMENT;
        if byte_span != 0 && byte_span != expected
            || requested_address != 0 && byte_span != expected
        {
            reject!(
                INVALID,
                "byte span differs from descriptor count times increment"
            );
        }
        if requested_address != 0 {
            if requested_address % RTV_INCREMENT != 0 {
                reject!(INVALID, "requested address is not increment aligned");
            }
            if requested_address.checked_add(byte_span).is_none() {
                reject!(INVALID, "requested range overflows guest address space");
            }
            let Ok(size) = usize::try_from(byte_span) else {
                reject!(INVALID, "byte span does not fit host size")
            };
            if m.check_write(requested_address, size).is_err() {
                reject!(
                    INVALID,
                    "requested range is not wholly writable guest memory"
                );
            }
        }
        if requested_address >= 0x6000_0000_0000 {
            reject!(INVALID, "requested address overlaps reserved token space");
        }
    }
    if matches!(heap_type, 2 | 3) {
        if flags != 0 {
            reject!(UNSUPPORTED, "RTV or DSV heap cannot be shader visible");
        }
    } else if matches!(heap_type, 0 | 1) {
        if flags > 1 {
            reject!(UNSUPPORTED, "unsupported shader heap flags");
        }
    } else {
        reject!(UNSUPPORTED, "unsupported heap type");
    }
    let mut o = objects.lock().unwrap();
    let Some(dev) = o.0.get(&a.rcx) else {
        reject!(INVALID, "device object not found");
    };
    if dev.kind != Kind::Device {
        reject!(INVALID, "receiver is not a device");
    }
    if dev.references == u32::MAX {
        reject!(OUT_OF_MEMORY, "device reference count exhausted");
    }
    let dev_handle = dev.handle;
    // In the extended form, a zero requested address and a complete span
    // requests a new writable guest range. The COM object owns its lifetime.
    // A standard descriptor names no range, so it never owns guest backing.
    let backing = if layout == HeapLayout::Extended32 && requested_address == 0 && byte_span != 0 {
        let Ok(size) = usize::try_from(byte_span) else {
            reject!(INVALID, "byte span does not fit host size");
        };
        match m.map_com_object_allocation(size) {
            Ok(address) => Some(address),
            Err(_) => reject!(OUT_OF_MEMORY, "writable guest backing allocation failed"),
        }
    } else {
        None
    };
    let cpu_address = backing.unwrap_or(requested_address);
    macro_rules! refuse_heap {
        ($hr:expr, $why:literal) => {{
            *reason = $why;
            if let Some(address) = backing {
                m.release_heap_allocation(PROCESS_HEAP, address);
            }
            return Ok($hr);
        }};
    }
    let requested_span = u64::from(count) * RTV_INCREMENT;
    if cpu_address != 0
        && o.0
            .values()
            .filter_map(|obj| obj.rtv.as_ref())
            .any(|other| {
                let end = other.base + other.slots.len() as u64 * RTV_INCREMENT;
                cpu_address < end && other.base < cpu_address + requested_span
            })
    {
        refuse_heap!(INVALID, "CPU range overlaps an RTV or DSV heap");
    }
    if cpu_address != 0
        && state
            .graphics
            .lock()
            .unwrap()
            .cpu_descriptor_range_overlaps(cpu_address, requested_span)
    {
        refuse_heap!(INVALID, "CPU range overlaps a shader descriptor heap");
    }
    if matches!(heap_type, 0 | 1) {
        let mut g = state.graphics.lock().unwrap();
        let h = match g.create_com_descriptor_heap_at(
            dev_handle,
            heap_type,
            count,
            flags == 1,
            (cpu_address != 0).then_some(cpu_address),
        ) {
            Ok(handle) => handle,
            Err(GraphicsError::InvalidDescriptor) => {
                refuse_heap!(INVALID, "graphics heap address conflict")
            }
            Err(GraphicsError::Unsupported("descriptor heap allocation failed")) => {
                refuse_heap!(OUT_OF_MEMORY, "graphics descriptor slot allocation failed");
            }
            Err(_) => refuse_heap!(UNSUPPORTED, "graphics heap model rejected descriptor"),
        };
        match allocate(m, &mut o, Kind::ViewHeap, h, Some(a.rcx), vt) {
            Ok(Some(ptr)) => {
                o.0.get_mut(&ptr).ok_or(FAULT)?.descriptor_backing = backing;
                m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
                return Ok(0);
            }
            result => {
                *reason = "COM heap object allocation failed";
                g.destroy_descriptor_heap(h).map_err(|_| FAULT)?;
                if let Some(address) = backing {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                }
                return match result {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }
    // Extended RTV/DSV ranges use validated guest addresses as CPU handles.
    // Desktop heaps retain opaque monotonically assigned CPU tokens.
    let Some(token_base) =
        o.1.checked_mul(4096)
            .and_then(|x| x.checked_add(0x6000_0000_0000))
    else {
        refuse_heap!(OUT_OF_MEMORY, "RTV token space exhausted");
    };
    let span = u64::from(count) * RTV_INCREMENT;
    let token_pages = span.div_ceil(4096).max(1);
    let Some(next) = o.1.checked_add(token_pages) else {
        refuse_heap!(OUT_OF_MEMORY, "RTV token space exhausted");
    };
    let base = if cpu_address != 0 {
        cpu_address
    } else {
        token_base
    };
    if o.0
        .values()
        .filter_map(|obj| obj.rtv.as_ref())
        .any(|other| {
            let other_end = other
                .base
                .saturating_add(other.slots.len() as u64 * RTV_INCREMENT);
            base < other_end && other.base < base.saturating_add(span)
        })
    {
        refuse_heap!(INVALID, "RTV or DSV CPU range overlaps existing heap");
    }
    let mut slots = Vec::new();
    if slots.try_reserve_exact(count as usize).is_err() {
        refuse_heap!(OUT_OF_MEMORY, "RTV or DSV slots allocation failed");
    }
    slots.resize(count as usize, None);
    let result = allocate(
        m,
        &mut o,
        Kind::RtvHeap,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    );
    let ptr = match result {
        Ok(Some(ptr)) => ptr,
        Ok(None) => refuse_heap!(OUT_OF_MEMORY, "COM heap object allocation failed"),
        Err(error) => {
            if let Some(address) = backing {
                m.release_heap_allocation(PROCESS_HEAP, address);
            }
            return Err(error);
        }
    };
    o.1 = next;
    o.0.get_mut(&ptr).unwrap().rtv = Some(RtvInfo {
        heap_type,
        base,
        dsv_views: vec![None; count as usize],
        slots,
    });
    o.0.get_mut(&ptr).unwrap().descriptor_backing = backing;
    m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn rtv_slot(o: &Objects, token: u64) -> Option<(u64, usize)> {
    o.0.iter().find_map(|(&ptr, obj)| {
        let heap = obj.rtv.as_ref()?;
        let delta = token.checked_sub(heap.base)?;
        if delta % RTV_INCREMENT != 0 {
            return None;
        }
        let i = usize::try_from(delta / RTV_INCREMENT).ok()?;
        (i < heap.slots.len()).then_some((ptr, i))
    })
}
/// Formats this compatibility layer can name in a render-target or depth
/// view description. The list mirrors the resource formats `new_resource`
/// admits plus the two sampled formats the renderer already handles.
fn known_view_format(format: u32) -> bool {
    matches!(format, 0 | 40 | 45 | 91) || TextureFormat::from_dxgi(format).is_some()
}

// Phoenix CXLIII: experimentally observed GPU-address-backed
// raw buffer SRV. This is not a verified public Xbox ABI.
fn cxliii_parse_raw_srv(raw: &[u8; 48]) -> Option<(u64, u64, u32)> {
    let format = read32(raw, 0);
    let dimension = read32(raw, 4);
    let mapping = read32(raw, 8);
    let first = read64(raw, 16);
    let count = read32(raw, 24);
    let stride = read32(raw, 28);
    let flags = read32(raw, 32);
    let extension = read32(raw, 36);
    let base = read64(raw, 40);

    if format != 39
        || dimension != 1
        || mapping != 5768
        || stride != 0
        || flags != 1
        // PHOENIX_GRAPHICS_BATCH_V3: observed raw views use both extension values.
        || !matches!(extension, 0 | 0xffff)
        || count == 0
        || base == 0
        || base % 16 != 0
    {
        return None;
    }

    let offset = first.checked_mul(4)?;

    if offset % 16 != 0 {
        return None;
    }

    let bytes = u64::from(count).checked_mul(4)?;
    base.checked_add(offset.checked_add(bytes)?)?;

    Some((base, offset, count))
}

// Phoenix CLXXV: bounded R16_UINT buffer SRV candidate.
fn clxxv_parse_r16_srv(raw: &[u8; 48]) -> Option<(u64, u64, u32)> {
    let format = read32(raw, 0);
    let dimension = read32(raw, 4);
    let mapping = read32(raw, 8);
    let first = read64(raw, 16);
    let count = read32(raw, 24);
    let stride = read32(raw, 28);
    let flags = read32(raw, 32);
    let extension = read32(raw, 36);
    let base = read64(raw, 40);

    if format != 57
        || dimension != 1
        || mapping != 5768
        || stride != 0
        || flags != 0
        || extension != 0
        || count == 0
        || base == 0
        || base % 16 != 0
    {
        return None;
    }

    let offset = first.checked_mul(2)?;
    let bytes = u64::from(count).checked_mul(2)?;
    base.checked_add(offset.checked_add(bytes)?)?;

    Some((base, offset, count))
}

// Phoenix CLXXVI: resolve a described buffer subrange
// without creating or taking ownership of backing storage.
fn clxxvi_buffer_relative_offset(
    parent_base: u64,
    parent_width: u64,
    view_base: u64,
    view_width: u64,
    element_offset: u64,
    element_bytes: u64,
) -> Option<u64> {
    if view_width == 0 || element_bytes == 0 {
        return None;
    }

    parent_base.checked_add(parent_width)?;
    view_base.checked_add(view_width)?;

    let relative = view_base.checked_sub(parent_base)?;

    if relative.checked_add(view_width)? > parent_width {
        return None;
    }

    if element_offset.checked_add(element_bytes)? > view_width {
        return None;
    }

    relative.checked_add(element_offset)
}

fn cxliii_create_raw_srv_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled {
        return Err(FAULT);
    }

    let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

    let result = (|| -> Result<(), &'static str> {
        if a.rdx == 0 || a.r8 == 0 {
            return Err("missing resource or view description");
        }

        let mut resource_desc = [0u8; 52];
        let mut view_desc = [0u8; 48];

        m.read_bytes(a.rdx, &mut resource_desc)
            .map_err(|_| "unreadable resource description")?;

        m.read_bytes(a.r8, &mut view_desc)
            .map_err(|_| "unreadable extended SRV description")?;

        // V22: distinct 1D sRGB SRV. No implicit 2D or UNORM conversion.
        let mut srgb_raw = [0u8; 56];
        srgb_raw[..52].copy_from_slice(&resource_desc);
        if super::xg_linear_computer::experimental_xg_enabled()
            && super::xg_linear_computer::phoenix_v22_1d_mode(&srgb_raw).is_some()
        {
            if read32(&view_desc, 0) != 29
                || read32(&view_desc, 4) != 2
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
                || read32(&view_desc, 24) != 0
            {
                return Err("V22 unsupported sRGB 1D view");
            }
            let width = read64(&srgb_raw, 16) as u32;
            let base = read64(&view_desc, 40);
            if super::xg_linear_computer::phoenix_v4_surface_allocation(&srgb_raw)
                != Some((65536, 65536))
            {
                return Err("V22 allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V22 invalid device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V22 invalid SRV destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v22_create_srgb_1d_srv(dev, m, base, width, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V22 sRGB 1D descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V22-SRGB-1D] width={width} base={base:#x} bytes=65536 slot={slot:?} guest_execution=unsupported"
            );
            return Ok(());
        }

        // V21: generalized whole-resource singleton arrays; distinguish cubes
        // from ordinary array views. Reject partial/multi-mip unions here.
        let mut array_raw = [0u8; 56];
        array_raw[..52].copy_from_slice(&resource_desc);
        if super::xg_linear_computer::experimental_xg_enabled()
            && super::xg_linear_computer::phoenix_v21_array_mode(&array_raw).is_some()
        {
            let layers = u32::from(read16(&array_raw, 28));
            let dim = read32(&view_desc, 4);
            if read32(&view_desc, 0) != 28
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
                || read32(&view_desc, 24) != 0
            {
                return Err("V21 array format/mapping/mip mismatch");
            }
            match dim {
                5 if read32(&view_desc, 28) == layers
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                9 if layers == 6 => {}
                10 if layers >= 12
                    && layers % 6 == 0
                    && read32(&view_desc, 28) == layers / 6
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                _ => return Err("V21 unsupported array view union"),
            }
            let base = read64(&view_desc, 40);
            let bytes = u64::from(layers) * 4096;
            if super::xg_linear_computer::phoenix_v4_surface_allocation(&array_raw)
                != Some((bytes, 4096))
            {
                return Err("V21 array allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V21 invalid array device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V21 invalid array destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v21_create_array_srv(dev, m, base, dim, layers, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V21 array descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V21-ARRAY-SRV] base={base:#x} bytes={bytes} layers={layers} dimension={dim} slot={slot:?} guest_execution=unsupported"
            );
            return Ok(());
        }

        // V19: retain exact cube/array view identity for the six-slice host
        // layout. This is descriptor admission, not a working cube sampler.
        let mut cube_raw = [0u8; 56];
        cube_raw[..52].copy_from_slice(&resource_desc);
        if super::xg_linear_computer::experimental_xg_enabled()
            && super::xg_linear_computer::phoenix_v19_cube_mode(&cube_raw).is_some()
        {
            if read16(&cube_raw, 28) == 12 {
                let dim = read32(&view_desc, 4);
                if read32(&view_desc, 0) != 28
                    || read32(&view_desc, 8) != 5768
                    || read32(&view_desc, 16) != 0
                    || read32(&view_desc, 20) != 1
                    || read32(&view_desc, 24) != 0
                    || read32(&view_desc, 32) != 0
                    || read32(&view_desc, 36) != 0
                {
                    return Err("V20 cube-array format/mapping/mip/range mismatch");
                }
                match dim {
                    10 if read32(&view_desc, 28) == 2 => {} // whole TextureCubeArray: two cubes
                    5 if read32(&view_desc, 28) == 12 => {} // whole Texture2DArray: twelve slices
                    _ => return Err("V20 unsupported cube-array view union"),
                }
                let base = read64(&view_desc, 40);
                if super::xg_linear_computer::phoenix_v4_surface_allocation(&cube_raw)
                    != Some((49152, 4096))
                {
                    return Err("V20 cube-array allocation mismatch");
                }
                let o = objects.lock().unwrap();
                let device =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or("V20 invalid device")?
                        .handle;
                let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                    .ok_or("V20 invalid destination")?;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v20_create_cube_array_srv(
                        device,
                        m,
                        base,
                        dim,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "V20 cube-array descriptor rejected")?;
                eprintln!(
                    "[PHOENIX-V20-CUBE-ARRAY-SRV] base={base:#x} bytes=49152 faces=12 dimension={dim} slot={slot:?} execution=unsupported"
                );
                return Ok(());
            }
            let dim = read32(&view_desc, 4);
            if read32(&view_desc, 0) != 28
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
            {
                return Err("V19 cube format/mapping/mip mismatch");
            }
            match dim {
                9 if read32(&view_desc, 24) == 0 => {} // TextureCube: min LOD 0
                5 if read32(&view_desc, 24) == 0
                    && read32(&view_desc, 28) == 6
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                _ => return Err("V19 unsupported cube/array view union"),
            }
            let base = read64(&view_desc, 40);
            let shape = super::xg_linear_computer::phoenix_v4_surface_allocation(&cube_raw)
                .ok_or("V19 cube allocation")?;
            if shape != (24576, 4096) {
                return Err("V19 cube allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let device =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V19 invalid cube device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V19 invalid cube destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v19_create_cube_srv(device, m, base, dim, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V19 cube descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V19-CUBE-SRV] base={base:#x} bytes=24576 faces=6 dimension={dim} slot={slot:?} execution=unsupported"
            );
            return Ok(());
        }

        // Phoenix CLXXIV: bounded raw SRV diagnostics.
        if trace {
            eprintln!(
                "[CLXXIV] RawSrvX caller={:#x?} resource_words={:08x?} view_words={:08x?}",
                m.read_u64(a.rsp).ok(),
                (0..13)
                    .map(|i| read32(&resource_desc, i * 4))
                    .collect::<Vec<_>>(),
                (0..12)
                    .map(|i| read32(&view_desc, i * 4))
                    .collect::<Vec<_>>(),
            );

            eprintln!(
                "[CLXXIV] RawSrvX format={} dimension={} mapping={:#x} first={} count={} stride={} flags={:#x} extension={:#x} base={:#x} width={}",
                read32(&view_desc, 0),
                read32(&view_desc, 4),
                read32(&view_desc, 8),
                read64(&view_desc, 16),
                read32(&view_desc, 24),
                read32(&view_desc, 28),
                read32(&view_desc, 32),
                read32(&view_desc, 36),
                read64(&view_desc, 40),
                read64(&resource_desc, 16),
            );
        }

        // PHOENIX_V70_RAWNULL_SRV: the guest creates a placeholder RawSrvX
        // for an R9G9B9E5 (DXGI 67) 1280x720 layout-0x102 texture with view
        // base 0 and no backing resource anywhere in the session (rerun
        // #23). That is a null descriptor: install an unbound Texture2D SRV
        // (reads return zero on the executing path's null handling) instead
        // of rejecting the whole call. Bounded to the observed shape.
        if super::xg_linear_computer::experimental_xg_enabled()
            && read32(&resource_desc, 0) == 3
            && read32(&resource_desc, 32) == 67
            && read32(&resource_desc, 36) == 1
            && read32(&resource_desc, 40) == 0
            && read32(&resource_desc, 44) == 0x102
            && read16(&resource_desc, 28) == 1
            && read16(&resource_desc, 30) == 1
            && (1..=16384).contains(&read64(&resource_desc, 16))
            && (1..=16384).contains(&u64::from(read32(&resource_desc, 24)))
            && read32(&view_desc, 0) == 67
            && read32(&view_desc, 4) == 4
            && read32(&view_desc, 8) == 5768
            && read32(&view_desc, 16) == 0
            && read32(&view_desc, 20) == 1
            && read32(&view_desc, 24) == 0
            && read32(&view_desc, 28) == 0
            && read32(&view_desc, 32) == 0
            && read32(&view_desc, 36) == 0
            && read64(&view_desc, 40) == 0
        {
            let o = objects.lock().unwrap();
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V70 null RawSrvX destination")?;
            drop(o);
            state
                .graphics
                .lock()
                .unwrap()
                .create_null_shader_resource_view(
                    crate::graphics::SrvDimension::Texture2D,
                    67,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "V70 null RawSrvX descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V70-RAWNULL-SRV] format=67 base=0 null=true slot={slot:?} execution=unsupported"
            );
            return Ok(());
        }

        // PHOENIX_GRAPHICS_BATCH_V6: bounded R8/RGBA8 borrowed texture admission.
        // Do not interpret Texture2D union members as buffer fields.
        if matches!(read32(&resource_desc, 0), 3 | 4) {
            if !super::xg_linear_computer::experimental_xg_enabled() {
                return Err("experimental texture SRV disabled");
            }

            let mut raw = [0u8; 56];
            raw[..52].copy_from_slice(&resource_desc);

            let mode = super::xg_linear_computer::phoenix_v4_surface_mode(&raw)
                .ok_or("unsupported address texture resource")?;

            // PHOENIX_GRAPHICS_BATCH_V7: UINT view identity is not normalized sampling.
            let volume = read32(&raw, 0) == 4;
            let format = match read32(&raw, 32) {
                28 if volume => None,
                61 => Some(TextureFormat::R8Unorm),
                28 => Some(TextureFormat::Rgba8Unorm),
                29 | 30 | 41 | 42 | 43 | 87 | 91 => None, // PHOENIX_NATIVE_BATCH_V9: distinct typed metadata
                _ => return Err("unsupported address texture format"),
            };
            if mode != 0x105
                || read32(&view_desc, 0) != read32(&raw, 32)
                || read32(&view_desc, 4) != if volume { 8 } else { 4 }
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
                || read32(&view_desc, 24) != 0
                || read32(&view_desc, 28) != 0
                || read32(&view_desc, 32) != 0
                || read32(&view_desc, 36) != 0
            {
                return Err("unsupported sampled texture view description");
            }

            let base = read64(&view_desc, 40);

            let (bytes, alignment) = super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
                .ok_or("invalid address texture allocation")?;

            if base == 0 || base % alignment != 0 || base.checked_add(bytes).is_none() {
                return Err("invalid address texture backing");
            }

            if !m.cxxviii_is_physical_span(base, bytes)
                && m.clxxvii_sparse_backing(base, bytes).is_none()
            {
                return Err("no live allocation for address texture");
            }

            let o = objects.lock().unwrap();

            let device =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("invalid texture SRV device")?
                    .handle;

            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("invalid texture SRV destination")?;

            if format.is_none() {
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v9_create_typed_texture_srv(
                        device,
                        m,
                        base,
                        bytes,
                        read64(&raw, 16) as u32,
                        read32(&raw, 24),
                        read32(&raw, 32),
                        read32(&raw, 0),
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "UINT texture view rejected")?;
                eprintln!(
                    "[PHOENIX-V9-TYPED-SRV] format={} base={base:#x} bytes={bytes} slot={slot:?} execution=unsupported",
                    read32(&raw, 32)
                );
                return Ok(());
            }
            let format = format.ok_or("missing texture format")?;
            state
                .graphics
                .lock()
                .unwrap()
                .create_address_texture_srv(
                    device,
                    m,
                    base,
                    read64(&raw, 16) as u32,
                    read32(&raw, 24),
                    format,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "borrowed sampled texture SRV rejected")?;

            eprintln!(
                "[PHOENIX-V6-SRV] format={format:?} base={base:#x} bytes={bytes} mode={mode:#x} slot={slot:?}"
            );

            return Ok(());
        }

        let width = read64(&resource_desc, 16);

        if read32(&resource_desc, 0) != 1
            || width == 0
            || read32(&resource_desc, 24) != 1
            || read16(&resource_desc, 28) != 1
            || read16(&resource_desc, 30) != 1
            || read32(&resource_desc, 32) != 0
            || read32(&resource_desc, 36) != 1
            || read32(&resource_desc, 40) != 0
            || read32(&resource_desc, 44) != 1
        {
            return Err("unsupported buffer resource description");
        }

        // V23: structured SRV (UNKNOWN format, nonzero structure stride).
        // Preserve byte stride; do not reinterpret as R32_TYPELESS raw view.
        if read32(&view_desc, 0) == 0 && read32(&view_desc, 4) == 1 && read32(&view_desc, 28) != 0 {
            if std::env::var_os("XENORA_CLXXVII_ADDRESS_SRV").as_deref()
                != Some(std::ffi::OsStr::new("1"))
            {
                return Err("structured address SRV disabled");
            }
            let first = read64(&view_desc, 16);
            let count = read32(&view_desc, 24);
            let stride = read32(&view_desc, 28);
            let base = read64(&view_desc, 40);
            // PHOENIX_V70_V23_EXT: rerun #31 carries extension word 0x800100
            // (count=6/stride=32 shape); record it in the descriptor rather
            // than rejecting or silently dropping it. Semantics beyond the
            // recorded byte range remain unmodeled.
            let extension = read32(&view_desc, 36);
            if read32(&view_desc, 8) != 5768
                || read32(&view_desc, 32) != 0
                || !matches!(extension, 0 | 0x800100)
                || read32(&resource_desc, 48) != 0
            {
                return Err("V23 structured SRV flags/mapping");
            }
            let (address, bytes) = crate::graphics::GraphicsContext::phoenix_v23_structured_range(
                base, width, first, count, stride,
            )
            .ok_or("V23 structured SRV range")?;
            let end = base.checked_add(width).ok_or("V23 buffer range overflow")?;
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V23 invalid device")?
                    .handle;
            let slot =
                decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or("V23 invalid destination")?;
            // A borrowed view may refer to a containing same-device buffer,
            // but cannot overlap a texture, foreign resource or partial buffer.
            if o.0.values().any(|obj| {
                obj.resource.as_ref().is_some_and(|info| {
                    info.upload.is_some_and(|lo| {
                        let Some(hi) = lo.checked_add(info.bytes as u64) else {
                            return true;
                        };
                        base < hi
                            && lo < end
                            && !(info.device_ptr == a.rcx
                                && info.dimension == ResourceDimension::Buffer
                                && lo <= base
                                && end <= hi)
                    })
                })
            }) {
                return Err("V23 structured buffer conflicts with live resource");
            }
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v23_create_structured_srv(
                    dev,
                    m,
                    base,
                    width,
                    first,
                    count,
                    stride,
                    extension,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "V23 structured view backing or destination rejected")?;
            eprintln!(
                "[PHOENIX-V23-STRUCTURED-SRV] base={base:#x} address={address:#x} bytes={bytes} stride={stride} count={count} extension={extension:#x} slot={slot:?} guest_execution=unsupported"
            );
            return Ok(());
        }

        let typed = read32(&view_desc, 0) == 57
            && std::env::var_os("XENORA_CLXXV_TYPED_SRV").is_some_and(|v| v == "1");

        let (base, offset, count) = if typed {
            clxxv_parse_r16_srv(&view_desc).ok_or("unsupported R16_UINT SRV layout")?
        } else {
            cxliii_parse_raw_srv(&view_desc).ok_or("unsupported extended raw SRV layout")?
        };

        let element_bytes = if typed { 2 } else { 4 };

        let bytes = u64::from(count)
            .checked_mul(element_bytes)
            .ok_or("view size overflow")?;

        let end = offset.checked_add(bytes).ok_or("view range overflow")?;

        if end > width {
            return Err("view exceeds described buffer");
        }

        let o = objects.lock().unwrap();

        if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
            return Err("invalid device");
        }

        let slot =
            decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or("invalid destination heap slot")?;

        // Resolve only an existing, matching placed buffer.
        // Never manufacture a resource for an unknown GPU address.

        let mut candidates = o.0.values().filter_map(|obj| {
            let info = obj.resource.as_ref()?;
            let parent_base = info.upload?;

            if obj.cxxviii_placed_desc.is_none()
                || info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Buffer
            {
                return None;
            }

            if typed || read32(&view_desc, 36) == 0 {
                let capacity = info.width.min(info.bytes as u64);

                let relative = clxxvi_buffer_relative_offset(
                    parent_base,
                    capacity,
                    base,
                    width,
                    offset,
                    bytes,
                )?;

                Some((obj.handle, relative))
            } else if parent_base == base && info.width == width && end <= info.bytes as u64 {
                Some((obj.handle, offset))
            } else {
                None
            }
        });

        let candidate = candidates.next();

        // Address-backed raw views with extension zero use the same bounded
        // non-owning allocation provenance as the existing R16 path.
        if (typed || read32(&view_desc, 36) == 0)
            && candidate.is_none()
            && std::env::var_os("XENORA_CLXXVII_ADDRESS_SRV").is_some_and(|v| v == "1")
        {
            let described_end = base.checked_add(width).ok_or("described buffer overflow")?;

            // Do not reinterpret another live resource as an
            // independent sparse-memory descriptor.
            let overlaps_resource = o.0.values().any(|obj| {
                obj.resource.as_ref().is_some_and(|info| {
                    info.upload.is_some_and(|lo| {
                        lo.checked_add(info.bytes as u64)
                            .is_none_or(|hi| base < hi && lo < described_end)
                    })
                })
            });

            if overlaps_resource {
                return Err("sparse view overlaps existing resource");
            }

            let (allocation_base, allocation_size) = m
                .clxxvii_sparse_backing(base, width)
                .ok_or("no readable sparse allocation backing")?;

            let address = base
                .checked_add(offset)
                .ok_or("typed view address overflow")?;

            let device_handle =
                o.0.get(&a.rcx)
                    .filter(|obj| obj.kind == Kind::Device)
                    .ok_or("invalid sparse view device")?
                    .handle;

            let mut graphics = state.graphics.lock().unwrap();
            if typed {
                graphics
                    .clxxvii_create_sparse_r16_srv(
                        device_handle,
                        allocation_base,
                        allocation_size,
                        address,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "sparse R16_UINT descriptor rejected")?;
            } else {
                graphics
                    .phoenix_v3_create_sparse_raw_srv(
                        device_handle,
                        allocation_base,
                        allocation_size,
                        address,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "sparse raw descriptor rejected")?;
                if trace {
                    eprintln!(
                        "[PHOENIX-V3-RAW] sparse address={address:#x} count={count} bytes={bytes} execution=unsupported"
                    );
                }
            }

            if trace && typed {
                eprintln!(
                    "[CLXXVII] SparseR16UintSrv allocation={allocation_base:#x} allocation_size={allocation_size:#x} address={address:#x} count={count} bytes={bytes} slot={slot:?} execution=unsupported"
                );
            }

            return Ok(());
        }

        let (handle, resource_offset) =
            candidate.ok_or_else(|| {

                if trace && typed {
                    let physical =
                        m.cxxviii_is_physical_span(base, width);

                    let writable = usize::try_from(width)
                        .ok()
                        .is_some_and(|n| m.check_write(base, n).is_ok());

                    eprintln!(
                        "[CLXXVI] unresolved typed backing base={base:#x} width={width} physical={physical} writable={writable}"
                    );

                    for obj in o.0.values().filter(|obj| {
                        obj.resource.as_ref().is_some_and(|info| {
                            info.upload.is_some_and(|lo| {
                                lo.checked_add(info.bytes as u64)
                                    .is_some_and(|hi| {
                                        base < hi
                                            && base.checked_add(width)
                                                .is_some_and(|end| end > lo)
                                    })
                            })
                        })
                    }).take(16) {
                        let info = obj.resource.as_ref().unwrap();

                        eprintln!(
                            "[CLXXVI] overlapping resource handle={:?} base={:#x?} width={} bytes={} device={:#x} placed={}",
                            obj.handle,
                            info.upload,
                            info.width,
                            info.bytes,
                            info.device_ptr,
                            obj.cxxviii_placed_desc.is_some(),
                        );
                    }
                }

                "no matching live placed buffer"
            })?;

        if candidates.next().is_some() {
            return Err("ambiguous placed buffer");
        }

        if trace && typed {
            eprintln!(
                "[CLXXVI] typed buffer resolved handle={handle:?} base={base:#x} relative_offset={resource_offset} bytes={bytes}"
            );
        }

        if !m.cxxviii_is_physical_span(base, width) {
            return Err("placed buffer backing is no longer valid");
        }

        {
            let mut graphics = state.graphics.lock().unwrap();

            if typed {
                graphics
                    .create_r16_uint_buffer_shader_resource_view(
                        handle,
                        resource_offset,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "typed SRV installation rejected")?;
            } else {
                graphics
                    .create_raw_buffer_shader_resource_view(
                        handle,
                        resource_offset,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "raw SRV installation rejected")?;
            }
        }

        if trace && typed {
            eprintln!(
                "[CLXXV] R16_UINT SRV installed base={base:#x} offset={offset} count={count} bytes={bytes} execution=unsupported"
            );
        }

        if trace {
            eprintln!(
                "[CXLIII] RawSrvX base={base:#x} offset={offset} count={count} bytes={bytes} resource={handle:?} slot={slot:?}"
            );
        }

        Ok(())
    })();

    if trace {
        eprintln!(
            "[CXLIII] Slot70 resource_desc={:#x} view_desc={:#x} dest={:#x} result={result:?}",
            a.rdx, a.r8, a.r9
        );
    }

    result.map_err(|_| FAULT)?;
    Ok(0)
}

fn resolve_upload_buffer(
    o: &Objects,
    device: u64,
    va: u64,
    size: usize,
) -> Option<(GraphicsHandle, usize)> {
    o.0.values().find_map(|res| {
        let info = res.resource.as_ref()?;
        let base = info.upload?;
        let off = usize::try_from(va.checked_sub(base)?).ok()?;
        (info.device_ptr == device
            && info.dimension == ResourceDimension::Buffer
            && off.checked_add(size).is_some_and(|end| end <= info.bytes))
        .then_some((res.handle, off))
    })
}
fn decode_view_heap_slot(
    o: &Objects,
    state: &ServicesState,
    device: u64,
    cpu_addr: u64,
) -> Option<(GraphicsHandle, u32)> {
    let (handle, index) = state
        .graphics
        .lock()
        .ok()?
        .decode_cpu_descriptor_handle(cpu_addr)?;
    o.0.values()
        .any(|obj| obj.kind == Kind::ViewHeap && obj.parent == Some(device) && obj.handle == handle)
        .then_some((handle, index))
}

/// Number of defined 32-bit words in the active `D3D12_UNORDERED_ACCESS_VIEW_DESC`
/// union member, or `None` for an undocumented dimension. The values come from
/// the documented `D3D12_*_UAV` structures, not from a guessed padded size.
fn uav_union_words(dimension: u32) -> Option<usize> {
    Some(match dimension {
        1 => 7, // D3D12_BUFFER_UAV: FirstElement(2), NumElements, Stride, CounterOffset(2), Flags
        2 => 1, // D3D12_TEX1D_UAV: MipSlice
        3 => 3, // D3D12_TEX1D_ARRAY_UAV: MipSlice, FirstArraySlice, ArraySize
        4 => 2, // D3D12_TEX2D_UAV: MipSlice, PlaneSlice
        5 => 4, // D3D12_TEX2D_ARRAY_UAV: MipSlice, FirstArraySlice, ArraySize, PlaneSlice
        6 => 1, // D3D12_TEX2DMS_UAV: UnusedField_NothingToDefine
        7 => 2, // D3D12_TEX2DMS_ARRAY_UAV: FirstArraySlice, ArraySize
        8 => 3, // D3D12_TEX3D_UAV: MipSlice, FirstWSlice, WSize
        _ => return None,
    })
}

/// Read a UAV description bounded to the words its dimension actually defines.
/// `fields[0]` is the format, `fields[1]` the dimension, and the rest hold the
/// active union member; undefined union words stay zero and are never read from
/// guest memory.
fn read_uav_fields(m: &GuestMemory, addr: u64, dimension: u32) -> Result<[u32; 9], ExitReason> {
    let mut fields = [0u32; 9];
    let count = 2 + uav_union_words(dimension).unwrap_or(0);
    let mut raw = [0u8; 8 + 7 * 4];
    m.read_bytes(addr, &mut raw[..count * 4])
        .map_err(ExitReason::MemoryFault)?;
    for (index, field) in fields.iter_mut().enumerate().take(count) {
        *field = read32(&raw, index * 4);
    }
    Ok(fields)
}

/// The experimental zero-filled null UAV policy.
///
/// A NULL resource UAV is a null descriptor whose reads return zero and whose
/// writes are discarded. The observed guest fills the description with the
/// `R32_UINT` format and leaves every defined union word zero, including a
/// `BUFFER` view. Only the words the dimension defines are compared, so stale
/// bytes beyond the active union member cannot reject an otherwise valid null
/// descriptor. This remains an explicit Xenora compatibility experiment, not a
/// verified Xbox ABI, and it never applies to a non-NULL resource.
fn experimental_zero_filled_null_uav(
    enabled: bool,
    format: u32,
    dimension: u32,
    fields: &[u32; 9],
) -> bool {
    enabled
        && format == 42
        && matches!(dimension, 1..=8)
        && uav_union_words(dimension)
            .is_some_and(|words| fields[2..2 + words].iter().all(|&word| word == 0))
}

/// Decode and validate the destination of a UAV creation. The handle must land
/// on a slot boundary inside a `CBV_SRV_UAV` heap owned by this device.
fn decode_uav_destination(
    o: &Objects,
    state: &ServicesState,
    device: u64,
    cpu_addr: u64,
) -> Result<(GraphicsHandle, u32), &'static str> {
    let slot = decode_view_heap_slot(o, state, device, cpu_addr)
        .ok_or("destination is not a slot in this device's view heap")?;
    let heap_type = state
        .graphics
        .lock()
        .map_err(|_| "graphics lock unavailable")?
        .descriptor_heap_info(slot.0)
        .map_err(|_| "destination heap is unknown")?
        .0;
    if heap_type != 0 {
        return Err("destination heap is not CBV/SRV/UAV");
    }
    Ok(slot)
}

/// Desktop Win64 uses a 16-byte SRV header. The older 12-byte experimental
/// encoding remains available only by explicit opt-in.
// Phoenix CXXXVI/CXXXIX: experimental zero-filled null SRV views.
//
// D3D12 treats a NULL resource as a null descriptor whose shader loads read
// zero. The desktop debug layer accepts an all-zero union for a null view,
// while a non-null resource with a zero mip count remains invalid. Xenora keeps
// that strict split: the zero union is admitted only when the resource is NULL,
// only for the observed `R32_UINT` format and default component mapping, and
// only behind an explicit opt-in. This is a Xenora compatibility experiment,
// not a verified Xbox ABI.
fn experimental_zero_mip_null_srv(
    enabled: bool,
    format: u32,
    dimension: u32,
    mapping: u32,
    union_words: &[u32; 5],
) -> bool {
    enabled
        && format == 42
        && matches!(dimension, 1..=10)
        && mapping == 5768
        && union_words.iter().all(|&word| word == 0)
}

fn srv_dimension_from_d3d12(dimension: u32) -> Option<SrvDimension> {
    Some(match dimension {
        1 => SrvDimension::Buffer,
        2 => SrvDimension::Texture1D,
        3 => SrvDimension::Texture1DArray,
        4 => SrvDimension::Texture2D,
        5 => SrvDimension::Texture2DArray,
        6 => SrvDimension::Texture2DMs,
        7 => SrvDimension::Texture2DMsArray,
        8 => SrvDimension::Texture3D,
        9 => SrvDimension::TextureCube,
        10 => SrvDimension::TextureCubeArray,
        11 => SrvDimension::RaytracingAccelerationStructure,
        _ => return None,
    })
}

fn srv_union_offset(packed_experimental: bool) -> u64 {
    if packed_experimental { 12 } else { 16 }
}

// D3D12 permits the X32_TYPELESS_G8X24_UINT stencil SRV on the second
// plane of an R32G8X24_TYPELESS Texture2D. A typed depth/stencil resource,
// buffer or multisample texture is not this bounded descriptor case.
fn stencil_srv_resource_compatible(
    resource_format: u32,
    dimension: ResourceDimension,
    samples: Option<u32>,
) -> bool {
    resource_format == 19 && dimension == ResourceDimension::Texture2D && samples == Some(1)
}

// V77-D P0 (maintainer PE run, phoenix-v76-after-3098.log): the second
// CreateDsv on the single-sample R32G8X24_TYPELESS placed depth resource
// faulted the guest after its plane-one stencil SRV succeeded. The V36.8
// attachment branch admitted only format 20 with every remaining
// descriptor word zero.
//
// Reviewed against Microsoft's public D3D12/DXGI specifications
// (DXGI_FORMAT in dxgiformat.h via Microsoft Learn; D3D12_DSV_FLAGS;
// ID3D12Device::CreateDepthStencilView and D3D12_DEPTH_STENCIL_VIEW_DESC
// remarks):
// - A DSV cannot use a typeless format. DXGI_FORMAT_R32G8X24_TYPELESS is
//   19, DXGI_FORMAT_D32_FLOAT_S8X24_UINT is 20,
//   DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS is 21 (typeless: SRV only),
//   DXGI_FORMAT_X32_TYPELESS_G8X24_UINT is 22 (typeless: SRV only), and
//   DXGI_FORMAT_D32_FLOAT is 40.
// - Valid DSV formats are typed depth formats only: D16_UNORM,
//   D24_UNORM_S8_UINT, D32_FLOAT, D32_FLOAT_S8X24_UINT (and UNKNOWN,
//   which inherits a non-typeless resource format — not applicable to
//   this typeless resource). For an R32G8X24_TYPELESS Texture2D the
//   compatible typed DSV formats are therefore 20 (depth+stencil) and
//   40 (depth only).
// - Flags combine D3D12_DSV_FLAG_READ_ONLY_DEPTH (1) and
//   READ_ONLY_STENCIL (2). The stencil read-only bit is meaningless on a
//   format with no stencil plane (40) and is rejected there.
// - ViewDimension Texture2D (3) selects the TEX2D union member, whose
//   only defined word is MipSlice; it must be inside the resource.
//
// Acceptance here is descriptor validation only. The recorded
// DsvViewMeta preserves format/flags/mip-slice identity per slot (see
// RtvInfo::dsv_views); a mip slice other than 0 or a read-only view is
// recorded, not silently treated as the default view, and execution
// paths that cannot honor it refuse explicitly.
fn v368_typeless_dsv_view_accepted(
    format: u32,
    dimension: u32,
    flags: u32,
    mip_slice: u32,
    mip_levels: u32,
) -> bool {
    let depth_only = format == 40; // DXGI_FORMAT_D32_FLOAT (no stencil)
    (format == 20 || depth_only)
        && dimension == 3
        && flags & !3 == 0
        && !(flags & 2 != 0 && depth_only)
        && mip_slice < mip_levels.max(1)
}

fn read_srv_fields(
    memory: &GuestMemory,
    address: u64,
    dimension: u32,
    packed_experimental: bool,
) -> Result<[u32; 5], &'static str> {
    // Exact union sizes from the documented D3D12_SHADER_RESOURCE_VIEW_DESC
    // layout. Words past the declared union stay zero so the caller can verify
    // every field that the dimension actually defines.
    // Buffer SRV: UINT64 FirstElement, NumElements, StructureByteStride, Flags.
    let len = match (dimension, packed_experimental) {
        (1, _) => 20,
        (2, _) => 12,      // Texture1D
        (3, true) => 16,   // Experimental packed Texture2D
        (3, false) => 16,  // Texture1DArray
        (4, false) => 16,  // Texture2D
        (5, false) => 20,  // Texture2DArray (incl. PlaneSlice)
        (6, false) => 4,   // Texture2DMS
        (7, false) => 8,   // Texture2DMSArray
        (8, false) => 8,   // Texture3D
        (9, false) => 8,   // TextureCube
        (10, false) => 16, // TextureCubeArray
        (11, false) => 8,  // Raytracing acceleration structure (UINT64)
        _ => return Err("unsupported SRV dimension"),
    };
    let start = address
        .checked_add(srv_union_offset(packed_experimental))
        .ok_or("SRV description address overflow")?;
    let mut raw = [0u8; 24];
    memory
        .read_bytes(start, &mut raw[..len])
        .map_err(|_| "unreadable SRV dimension fields")?;
    Ok(std::array::from_fn(|i| read32(&raw, i * 4)))
}
fn list_device(o: &Objects, ptr: u64) -> Option<u64> {
    let list = o.0.get(&ptr).filter(|x| x.kind == Kind::List)?;
    o.0.get(&list.parent?)
        .filter(|x| x.kind == Kind::Allocator)?
        .parent
}
fn rtv_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let mut o = objects.lock().unwrap();
    match name {
        "RtvIncrement" => {
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            Ok(if (a.rdx as u32) <= 3 {
                RTV_INCREMENT
            } else {
                0
            })
        }
        "HeapGetDesc" => {
            if a.rdx == 0 {
                return Err(FAULT);
            }
            m.check_write(a.rdx, 16).map_err(ExitReason::MemoryFault)?;
            let obj = o.0.get(&a.rcx).ok_or(FAULT)?;
            let (ty, count, flags) = match obj.kind {
                Kind::RtvHeap => {
                    let heap = obj.rtv.as_ref().ok_or(FAULT)?;
                    (heap.heap_type, heap.slots.len() as u32, 0u32)
                }
                Kind::ViewHeap => {
                    let (ty, count, sv) = state
                        .graphics
                        .lock()
                        .unwrap()
                        .descriptor_heap_info(obj.handle)
                        .map_err(|_| FAULT)?;
                    (ty, count, u32::from(sv))
                }
                _ => return Err(FAULT),
            };
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&count.to_le_bytes());
            raw[8..12].copy_from_slice(&flags.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(a.rdx, &raw)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rdx)
        }
        "RtvCpuStart" | "HeapCpuStartAbi" => {
            if name == "RtvCpuStart" && a.rdx == 0 {
                return Err(FAULT);
            }
            let obj = o.0.get(&a.rcx).ok_or(FAULT)?;
            let start = match obj.kind {
                Kind::RtvHeap => obj.rtv.as_ref().ok_or(FAULT)?.base,
                Kind::ViewHeap => {
                    state
                        .graphics
                        .lock()
                        .unwrap()
                        .cpu_descriptor_handle_for_heap_start(obj.handle)
                        .map_err(|_| FAULT)?
                        .0
                }
                _ => return Err(FAULT),
            };
            if name == "RtvCpuStart" {
                m.write_u64(a.rdx, start).map_err(ExitReason::MemoryFault)?;
                Ok(a.rdx)
            } else {
                Ok(start)
            }
        }
        "HeapGpuStart" | "HeapGpuStartAbi" => {
            if name == "HeapGpuStart" && a.rdx == 0 {
                return Err(FAULT);
            }
            let obj =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::ViewHeap)
                    .ok_or(FAULT)?;
            let start = state
                .graphics
                .lock()
                .unwrap()
                .gpu_descriptor_handle_for_heap_start(obj.handle)
                .map_err(|_| FAULT)?
                .0;
            if name == "HeapGpuStart" {
                m.write_u64(a.rdx, start).map_err(ExitReason::MemoryFault)?;
                Ok(a.rdx)
            } else {
                Ok(start)
            }
        }
        "CreateCbv" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r8);

            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) || slot.is_none() {
                if trace {
                    eprintln!(
                        "[CXLI] CreateCbv invalid device or destination dest={:#x} slot={slot:?}",
                        a.r8
                    );
                }
                return Err(FAULT);
            }

            let mut va = 0u64;
            let mut size = 0u32;

            if a.rdx != 0 {
                let mut raw = [0u8; 16];

                m.read_bytes(a.rdx, &mut raw)
                    .map_err(ExitReason::MemoryFault)?;

                va = read64(&raw, 0);
                size = read32(&raw, 8);
            }

            let experimental = std::env::var_os("XENORA_CXLI_NULL_CBV").is_some();

            let explicit_null = experimental && a.rdx != 0 && va == 0 && size == 0;

            let result = (|| -> Result<(), &'static str> {
                if a.rdx == 0 || explicit_null {
                    state
                        .graphics
                        .lock()
                        .unwrap()
                        .create_null_constant_buffer_view(CpuDescriptorHandle(a.r8))
                        .map_err(|_| "null CBV destination rejected")?;

                    return Ok(());
                }

                let console_128 = size == 128
                    && std::env::var_os("XENORA_EXPERIMENTAL_CONSOLE_CBV128")
                        .is_some_and(|value| value == "1");
                let valid_shape = if console_128 {
                    va.is_multiple_of(128)
                } else {
                    va.is_multiple_of(256) && size != 0 && size.is_multiple_of(256) && size <= 65536
                };
                if !valid_shape {
                    return Err("CBV address or size violates the 256-byte D3D12 contract");
                }
                let device = o.0.get(&a.rcx).ok_or("CBV device missing")?.handle;
                let mapped = state
                    .graphics
                    .lock()
                    .unwrap()
                    .translate_gpu_address(device, va, u64::from(size))
                    .ok();
                let (resource, offset, created) = if let Some(mapped) = mapped {
                    if resolve_upload_buffer(&o, a.rcx, va, size as usize).is_none()
                        && m.clxxvii_sparse_backing(va, u64::from(size)).is_none()
                    {
                        return Err("CBV mapped guest backing is no longer live");
                    }
                    (mapped.0, mapped.1, false)
                } else if let Some(upload) = resolve_upload_buffer(&o, a.rcx, va, size as usize) {
                    (upload.0, upload.1, false)
                } else {
                    // Register only a live, readable committed XMem span. The
                    // resource borrows guest memory; read_resource validates
                    // that backing again when a submitted draw consumes it.
                    m.clxxvii_sparse_backing(va, u64::from(size))
                        .ok_or("CBV GPU address is not a live mapped guest range")?;
                    let mut graphics = state.graphics.lock().unwrap();
                    let resource = graphics
                        .create_committed_resource(
                            device,
                            ResourceDesc {
                                dimension: ResourceDimension::Buffer,
                                width: u64::from(size),
                                height: 1,
                                depth_or_array_size: 1,
                                mip_levels: 1,
                                format_rgba8: false,
                            },
                            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                            Some(va),
                        )
                        .map_err(|_| "CBV guest buffer registration failed")?;
                    if let Err(_) = graphics.reserve_gpu_address(device, va, u64::from(size)) {
                        let _ = graphics.destroy_resource(resource);
                        return Err("CBV GPU address reservation conflicts");
                    }
                    if graphics
                        .map_gpu_address(device, va, u64::from(size), resource, 0)
                        .is_err()
                    {
                        let _ = graphics.release_gpu_address(device, va);
                        let _ = graphics.destroy_resource(resource);
                        return Err("CBV guest buffer mapping failed");
                    }
                    (resource, 0, true)
                };

                let mut graphics = state.graphics.lock().unwrap();
                let desc = ConstantBufferViewDesc {
                    offset_bytes: offset as u64,
                    size_bytes: size,
                };
                let result = if console_128 {
                    graphics.create_console_constant_buffer_view_128(
                        resource,
                        &desc,
                        CpuDescriptorHandle(a.r8),
                    )
                } else {
                    graphics.create_constant_buffer_view(resource, &desc, CpuDescriptorHandle(a.r8))
                };
                if result.is_err() {
                    if created {
                        let _ = graphics.unmap_gpu_address(device, va);
                        let _ = graphics.release_gpu_address(device, va);
                        let _ = graphics.destroy_resource(resource);
                    }
                    return Err("CBV resource or range rejected");
                }

                Ok(())
            })();

            if trace {
                eprintln!(
                    "[CXLI] CreateCbv desc={:#x} dest={:#x} va={:#x} size={} slot={slot:?} explicit_null={} result={result:?}",
                    a.rdx, a.r8, va, size, explicit_null
                );
            }

            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateSrv" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();
            let mut format = 0;
            let mut dimension = 0;
            let mut mapping = 0;
            let mut fields = [0u32; 4];
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9);
            let result = (|| -> Result<(), &'static str> {
                if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                    return Err("invalid device");
                }
                if slot.is_none() {
                    return Err("destination is not a slot in this device's view heap");
                }
                if a.rdx == 0 && a.r8 == 0 {
                    return Err("null resource requires explicit description");
                }
                let srv_desc = if a.r8 == 0 {
                    ShaderResourceViewDesc {
                        format: 28,
                        view_dimension: SrvDimension::Texture2D,
                        most_detailed_mip: 0,
                        mip_levels: u32::MAX,
                    }
                } else {
                    let mut header = [0u8; 12];
                    m.read_bytes(a.r8, &mut header)
                        .map_err(|_| "unreadable SRV description header")?;
                    format = read32(&header, 0);
                    dimension = read32(&header, 4);
                    mapping = read32(&header, 8);
                    let packed = std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some();
                    if trace {
                        let mut words = [None; 10];
                        for (i, word) in words.iter_mut().enumerate() {
                            let mut bytes = [0u8; 4];
                            if let Some(addr) = a.r8.checked_add((i * 4) as u64) {
                                if m.read_bytes(addr, &mut bytes).is_ok() {
                                    *word = Some(u32::from_le_bytes(bytes));
                                }
                            }
                        }
                        eprintln!("[CXXXV] SRV raw words={words:08x?}");
                        eprintln!(
                            "[CXXXV] packed mip={:?} levels={:?} lod={:?}; aligned mip={:?} levels={:?} lod={:?}",
                            words[3], words[4], words[5], words[4], words[5], words[6]
                        );
                    }
                    let parsed = read_srv_fields(m, a.r8, dimension, packed)?;
                    let view_dimension = if packed && dimension == 3 {
                        SrvDimension::Texture2D
                    } else {
                        srv_dimension_from_d3d12(dimension).ok_or("unsupported SRV dimension")?
                    };
                    // V36.9: the native A8 resource owns an R8 storage texture.
                    // A typed view preserves A8 semantics; no RGBA8 alias or
                    // fabricated pixels are installed by descriptor creation.
                    if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                        && matches!(format, 65 | 87)
                        && a.rdx != 0
                    {
                        fields.copy_from_slice(&parsed[..4]);
                        if view_dimension != SrvDimension::Texture2D
                            || dimension != 4
                            || mapping != 5768
                            || fields != [0, 1, 0, 0]
                        {
                            return Err("unsupported A8 SRV shape");
                        }
                        let res = o.0.get(&a.rdx).ok_or("unknown A8 resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("missing A8 resource metadata")?;
                        let raw = res
                            .cxxviii_placed_desc
                            .as_ref()
                            .ok_or("missing A8 placed descriptor")?;
                        if info.device_ptr != a.rcx
                            || info.dimension != ResourceDimension::Texture2D
                            || info.format != format
                            || info.mip_levels != 1
                            || read32(raw, 36) != 1
                            || read16(raw, 28) != 1
                            || info.flags & 8 != 0
                        {
                            return Err("incompatible A8 resource");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v370_create_color_srv(
                                res.handle,
                                format,
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "A8 SRV destination or native resource rejected")?;
                        eprintln!(
                            "[PHOENIX-V37.0-COLOR-SRV] resource={:#x} dest={:#x} format={format} mip=0 levels=1",
                            a.rdx, a.r9
                        );
                        return Ok(());
                    }
                    if a.rdx != 0 && view_dimension == SrvDimension::Texture2DMs {
                        // The MSAA view union has one unused word, not a mip range.
                        // The view is an explicit descriptor on a retained native
                        // texture. No synthetic null SRV or regular 2D substitution.
                        fields.copy_from_slice(&parsed[..4]);
                        if mapping != 5768 {
                            return Err("unsupported MSAA component mapping");
                        }
                        let res = o.0.get(&a.rdx).ok_or("unknown MSAA resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("MSAA resource metadata missing")?;
                        if info.device_ptr != a.rcx
                            || info.dimension != ResourceDimension::Texture2D
                        {
                            return Err("foreign or invalid MSAA resource");
                        }
                        let raw = res
                            .cxxviii_placed_desc
                            .as_ref()
                            .ok_or("MSAA placement description missing")?;
                        if read32(raw, 36) <= 1 || read16(raw, 28) != 1 || read16(raw, 30) != 1 {
                            return Err("not a single-layer MSAA texture");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v17_create_msaa_srv(
                                res.handle,
                                format,
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "MSAA view format or destination rejected")?;
                        eprintln!(
                            "[PHOENIX-V17-MSAA-SRV] resource={:#x} format={format} samples={} dest={:#x}",
                            a.rdx,
                            read32(raw, 36),
                            a.r9
                        );
                        return Ok(());
                    }
                    if view_dimension == SrvDimension::RaytracingAccelerationStructure {
                        return Err("raytracing acceleration structure SRV unsupported");
                    }
                    let texture2d = view_dimension == SrvDimension::Texture2D;
                    let texture1d = view_dimension == SrvDimension::Texture1D;
                    let buffer = view_dimension == SrvDimension::Buffer;
                    fields.copy_from_slice(&parsed[..4]);
                    if a.rdx == 0 && mapping != 5768 {
                        return Err("unsupported component mapping");
                    }
                    let zero_null = a.rdx == 0
                        && experimental_zero_mip_null_srv(
                            std::env::var_os("XENORA_CXXXVI_NULL_HEADER").is_some(),
                            format,
                            dimension,
                            mapping,
                            &parsed,
                        );
                    if zero_null {
                        if trace {
                            eprintln!(
                                "[CXXXIX] experimental zero-filled null SRV admitted dimension={dimension} format={format}"
                            );
                        }
                    } else if a.rdx == 0 {
                        // A null view without the experimental zero-union policy
                        // still has to describe one of the supported families.
                        if texture1d {
                            if format != 42 {
                                return Err("unsupported Texture1D null SRV format");
                            }
                            if fields[1] == 0 {
                                return Err("zero Texture1D SRV mip count");
                            }
                            let lod = f32::from_bits(fields[2]);
                            if !lod.is_finite() || lod < 0.0 {
                                return Err("invalid Texture1D SRV minimum LOD clamp");
                            }
                        } else if texture2d {
                            if fields[1] == 0 {
                                return Err("zero SRV mip count");
                            }
                            if fields[2] != 0 {
                                return Err("unsupported SRV plane slice");
                            }
                            if !f32::from_bits(fields[3]).is_finite()
                                || f32::from_bits(fields[3]) < 0.0
                            {
                                return Err("invalid SRV minimum LOD clamp");
                            }
                            // PHOENIX_V70_SRV_FMT42: R32_UINT (42) admitted for
                            // the guest's observed SW_256B_D placed texture;
                            // rerun #22 stopped at CreateSrv on this whitelist.
                            // PHOENIX_V70_SRV_FMT26: R11G11B10_FLOAT (26) likewise for
                            // the guest's mipmapped SW_256B_D texture (rerun #26).
                            // PHOENIX_V70_SRV_FMT62: R8_UINT (62) for the
                            // guest's placed 640x360 texture (rerun #30).
                            // PHOENIX_V70_SRV_FMT21: typeless depth-companion
                            // SRV (21) over the placed fmt19 depth texture.
                            // PHOENIX_V77_SRV_FMT34: R16G16_FLOAT (34) for the
                            // guest's placed 256x256 texture (run 50); the
                            // resource-backed whitelist below mirrors this.
                            if !matches!(
                                format,
                                2 | 3
                                    | 4
                                    | 10
                                    | 11
                                    | 12
                                    | 13
                                    | 14
                                    | 16
                                    | 17
                                    | 18
                                    | 21
                                    | 24
                                    | 25
                                    | 26
                                    | 28
                                    | 29
                                    | 30
                                    | 31
                                    | 32
                                    | 34
                                    | 35
                                    | 36
                                    | 37
                                    | 38
                                    | 41
                                    | 42
                                    | 43
                                    | 49
                                    | 50
                                    | 51
                                    | 52
                                    | 54
                                    | 56
                                    | 57
                                    | 58
                                    | 59
                                    | 61
                                    | 62
                                    | 63
                                    | 64
                                    | 65
                                    | 71
                                    | 87
                                    | 91
                            ) {
                                return Err("unsupported Texture2D SRV format");
                            }
                        } else if buffer {
                            // Buffer null views are retained as typed descriptors,
                            // but buffer shader execution remains outside the
                            // supported graphics subset.
                            if (parsed[4] & !1) != 0 || fields[2] == 0 {
                                return Err("invalid or unsupported buffer SRV fields");
                            }
                            if format == 0 && fields[3] == 0 {
                                return Err("structured buffer SRV requires stride");
                            }
                            if format != 0 && fields[3] != 0 {
                                return Err("typed buffer SRV must have zero stride");
                            }
                        } else {
                            return Err("unsupported null SRV dimension");
                        }
                    } else if buffer {
                        // PHOENIX_V71_STRUCTURED_SRV: structured buffer view
                        // (UNKNOWN format, nonzero stride) over a placed
                        // buffer resource; range validated in graphics.
                        // fields[] follows the Xbox SRV layout (first u64,
                        // count, stride) as in the RawSrvX trace.
                        // PHOENIX_V77_TYPED_BUFFER_SRV: R32_UINT typed view
                        // (stride zero, element count nonzero) over a placed
                        // buffer; run 59 witness over the 16-byte UAV buffer.
                        if format == 42 && fields[3] == 0 && fields[2] != 0 {
                            let first_elem = u64::from(fields[0]) | (u64::from(fields[1]) << 32);
                            let offset = first_elem
                                .checked_mul(4)
                                .ok_or("typed buffer SRV offset overflow")?;
                            let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                            let info = res
                                .resource
                                .as_ref()
                                .ok_or("SRV object is not a resource")?;
                            if info.device_ptr != a.rcx {
                                return Err("resource belongs to another device");
                            }
                            if info.dimension != ResourceDimension::Buffer {
                                return Err("typed buffer SRV resource is not a buffer");
                            }
                            state
                                .graphics
                                .lock()
                                .unwrap()
                                .create_r32_uint_buffer_shader_resource_view(
                                    res.handle,
                                    offset,
                                    fields[2],
                                    CpuDescriptorHandle(a.r9),
                                )
                                .map_err(|_| "typed buffer SRV range or destination rejected")?;
                            return Ok(());
                        }
                        if format != 0 || fields[3] == 0 || fields[2] == 0 {
                            return Err("unsupported resource-backed buffer SRV form");
                        }
                        let first = u64::from(fields[0]) | (u64::from(fields[1]) << 32);
                        let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("SRV object is not a resource")?;
                        if info.device_ptr != a.rcx {
                            return Err("resource belongs to another device");
                        }
                        if info.dimension != ResourceDimension::Buffer {
                            return Err("structured SRV resource is not a buffer");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .create_structured_buffer_shader_resource_view(
                                res.handle,
                                first,
                                fields[2],
                                fields[3],
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "structured SRV range or destination rejected")?;
                        return Ok(());
                    } else {
                        // Resource-backed views remain restricted to the
                        // single-slice Texture2D subset the renderer executes.
                        if !texture2d {
                            return Err("resource-backed SRV of unsupported dimension");
                        }
                        if fields[1] == 0 {
                            return Err("zero SRV mip count");
                        }
                        let stencil_plane = format == 22 && fields[2] == 1;
                        if fields[2] != 0 && !stencil_plane {
                            return Err("unsupported SRV plane slice");
                        }
                        if stencil_plane {
                            let res = o.0.get(&a.rdx).ok_or("unknown stencil SRV resource")?;
                            let info = res
                                .resource
                                .as_ref()
                                .ok_or("stencil SRV object is not a resource")?;
                            if info.device_ptr != a.rcx
                                || !stencil_srv_resource_compatible(
                                    info.format,
                                    info.dimension,
                                    res.cxxviii_placed_desc.as_ref().map(|raw| read32(raw, 36)),
                                )
                            {
                                return Err(
                                    "stencil SRV requires a single-sample typeless depth/stencil resource",
                                );
                            }
                        }
                        if !f32::from_bits(fields[3]).is_finite() || f32::from_bits(fields[3]) < 0.0
                        {
                            return Err("invalid SRV minimum LOD clamp");
                        }
                        // PHOENIX_V70_SRV_FMT42/26: see null-SRV whitelist above.
                        // PHOENIX_V77_SRV_FMT34: R16G16_FLOAT likewise.
                        if !matches!(
                            format,
                            2 | 3
                                | 4
                                | 10
                                | 11
                                | 12
                                | 13
                                | 14
                                | 16
                                | 17
                                | 18
                                | 21
                                | 24
                                | 25
                                | 26
                                | 28
                                | 29
                                | 30
                                | 31
                                | 32
                                | 34
                                | 35
                                | 36
                                | 37
                                | 38
                                | 41
                                | 42
                                | 43
                                | 49
                                | 50
                                | 51
                                | 52
                                | 54
                                | 56
                                | 57
                                | 58
                                | 59
                                | 61
                                | 62
                                | 63
                                | 64
                                | 65
                                | 71
                                | 87
                                | 91
                        ) && !stencil_plane
                        {
                            return Err("unsupported Texture2D SRV format");
                        }
                    }
                    ShaderResourceViewDesc {
                        format,
                        view_dimension,
                        most_detailed_mip: fields[0],
                        mip_levels: fields[1],
                    }
                };
                let mut graphics = state.graphics.lock().unwrap();
                if a.rdx == 0 {
                    graphics
                        .create_null_shader_resource_view(
                            srv_desc.view_dimension,
                            format,
                            CpuDescriptorHandle(a.r9),
                        )
                        .map_err(|_| "null SRV destination rejected")
                } else {
                    let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                    let info = res
                        .resource
                        .as_ref()
                        .ok_or("SRV object is not a resource")?;
                    if info.device_ptr != a.rcx {
                        return Err("resource belongs to another device");
                    }
                    if info.dimension != ResourceDimension::Texture2D {
                        return Err("unsupported resource dimension");
                    }
                    graphics
                        .create_shader_resource_view(
                            res.handle,
                            &srv_desc,
                            CpuDescriptorHandle(a.r9),
                        )
                        .map_err(|error| {
                            if trace {
                                eprintln!("[CLI] CreateSrv graphics error: {error:?}");
                            }
                            "SRV format, mip range or destination rejected"
                        })
                }
            })();
            if trace {
                eprintln!(
                    "[CXXXII] CreateSrv resource={:#x} desc={:#x} format={} dimension={} mapping={:#x} fields={fields:?} dest={:#x} heap_slot={slot:?} result={:?}",
                    a.rdx,
                    a.r8,
                    format,
                    dimension,
                    mapping,
                    a.r9,
                    result.as_ref().err().copied().unwrap_or("ok")
                );
            }
            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateUav" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();
            // The fifth Win64 argument carries the destination descriptor.
            let dest = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let destination = decode_uav_destination(&o, state, a.rcx, dest);
            let slot = destination.ok();
            let packed = std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some();
            let mut format = 0;
            let mut dimension = 0;
            let mut fields = [0u32; 9];
            let result = (|| -> Result<(), &'static str> {
                if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                    return Err("invalid device");
                }
                // The counter resource precedes the description in the
                // provider ABI. A null resource never names a counter.
                if a.r8 != 0 {
                    return Err("counter resources are unsupported");
                }
                if a.r9 == 0 {
                    return Err("UAV description is required");
                }
                // A null resource still needs a description to name the view
                // type; only the resource-backed path may omit it.
                if let Err(reason) = destination {
                    return Err(reason);
                }
                let mut header = [0u8; 8];
                m.read_bytes(a.r9, &mut header)
                    .map_err(|_| "unreadable UAV description header")?;
                format = read32(&header, 0);
                dimension = read32(&header, 4);
                if uav_union_words(dimension).is_none() {
                    return Err("unsupported UAV dimension");
                }
                fields = read_uav_fields(m, a.r9, dimension)
                    .map_err(|_| "unreadable UAV description union")?;
                if a.rdx == 0 {
                    // The zero-filled null policy mirrors the SRV experiment. A
                    // null resource never takes a resource-backed path, and the
                    // admission is gated on the explicit opt-in.
                    if experimental_zero_filled_null_uav(
                        std::env::var_os("XENORA_CXXXVI_NULL_HEADER").is_some(),
                        format,
                        dimension,
                        &fields,
                    ) {
                        state
                            .graphics
                            .lock()
                            .map_err(|_| "graphics lock unavailable")?
                            .create_null_unordered_access_view(
                                dimension,
                                format,
                                CpuDescriptorHandle(dest),
                            )
                            .map_err(|_| "null UAV destination rejected")?;
                        return Ok(());
                    }
                    match dimension {
                        // Texture2D, mip zero, no plane selection. The packed
                        // experimental encoding names Texture2D as value 3.
                        dim if dim == 4 || (dim == 3 && packed) => {
                            // PHOENIX_V77_NULL_UAV_FMT: any typed format the
                            // texture table names (run 55 batch formats).
                            if TextureFormat::from_dxgi(format).is_none() {
                                return Err("null Texture2D UAV requires a typed format");
                            }
                            if fields[2] != 0 {
                                return Err("null Texture2D UAV requires mip zero");
                            }
                            if fields[3] != 0 {
                                return Err("null Texture2D UAV requires plane zero");
                            }
                        }
                        // Structured buffer with a nonzero element count and stride.
                        1 => {
                            if format != 0 {
                                return Err("null Buffer UAV requires UNKNOWN format");
                            }
                            if fields[4] == 0 || fields[5] == 0 {
                                return Err("null Buffer UAV requires nonzero elements and stride");
                            }
                            if fields[6] != 0 || fields[7] != 0 {
                                return Err("null Buffer UAV requires zero counter offset");
                            }
                            if fields[8] != 0 {
                                return Err("null Buffer UAV requires zero flags");
                            }
                        }
                        _ => {
                            return Err(
                                "experimental null UAV dimension requires XENORA_CXXXVI_NULL_HEADER",
                            );
                        }
                    }
                    state
                        .graphics
                        .lock()
                        .map_err(|_| "graphics lock unavailable")?
                        .create_null_unordered_access_view(
                            dimension,
                            format,
                            CpuDescriptorHandle(dest),
                        )
                        .map_err(|_| "null UAV destination rejected")?;
                    return Ok(());
                }
                let res = o.0.get(&a.rdx).ok_or("unknown UAV resource")?;
                let info = res
                    .resource
                    .as_ref()
                    .ok_or("UAV object is not a resource")?;
                if info.device_ptr != a.rcx {
                    return Err("resource belongs to another device");
                }
                if info.flags & 4 == 0 {
                    return Err("resource was not created with ALLOW_UNORDERED_ACCESS");
                }
                let desc = match (dimension, info.dimension) {
                    (1, ResourceDimension::Buffer) => {
                        if fields[6] != 0 || fields[7] != 0 {
                            return Err("counter offset requires a counter resource");
                        }
                        // Phoenix CXLV: resource-backed raw buffer UAV.
                        if fields[8] == 1 {
                            if format != 39 {
                                return Err("raw UAV requires R32_TYPELESS");
                            }

                            if fields[5] != 0 {
                                return Err("raw UAV requires zero structure stride");
                            }

                            if fields[4] == 0 {
                                return Err("raw UAV requires nonzero elements");
                            }

                            let first = u64::from(fields[2]) | (u64::from(fields[3]) << 32);

                            let offset = first.checked_mul(4).ok_or("raw UAV offset overflow")?;

                            let count = fields[4];

                            let bytes = u64::from(count)
                                .checked_mul(4)
                                .ok_or("raw UAV size overflow")?;

                            let end = offset.checked_add(bytes).ok_or("raw UAV range overflow")?;

                            if end > info.bytes as u64 {
                                return Err("raw UAV exceeds resource");
                            }

                            state
                                .graphics
                                .lock()
                                .map_err(|_| "graphics lock unavailable")?
                                .create_raw_buffer_unordered_access_view(
                                    res.handle,
                                    offset,
                                    count,
                                    CpuDescriptorHandle(dest),
                                )
                                .map_err(|_| "raw UAV installation rejected")?;

                            if trace {
                                eprintln!(
                                    "[CXLV] RawUav resource={:?} offset={} count={} bytes={} dest={:#x}",
                                    res.handle, offset, count, bytes, dest
                                );
                            }

                            return Ok(());
                        }

                        if fields[8] != 0 {
                            return Err("buffer UAV flags are unsupported");
                        }
                        if fields[4] == 0 {
                            return Err("buffer UAV requires a nonzero element count");
                        }
                        // PHOENIX_V77_TYPED_BUFFER_UAV: R32_UINT typed view
                        // (zeroDxbc stride word, 4-byte elements; run 60
                        // witness over the 16-byte placed buffer).
                        if format == 42 && fields[5] == 0 {
                            UnorderedAccessViewDesc {
                                element_count: fields[4],
                                stride_bytes: 4,
                            }
                        } else if format != 0 {
                            return Err("typed buffer UAVs are unsupported");
                        } else if fields[5] == 0 {
                            return Err("buffer UAV requires a nonzero structure stride");
                        } else {
                            UnorderedAccessViewDesc {
                                element_count: fields[4],
                                stride_bytes: fields[5],
                            }
                        }
                    }
                    (4, ResourceDimension::Texture2D) => UnorderedAccessViewDesc {
                        element_count: 1,
                        stride_bytes: 4,
                    },
                    (3, ResourceDimension::Texture2D)
                        if std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some() =>
                    {
                        UnorderedAccessViewDesc {
                            element_count: 1,
                            stride_bytes: 4,
                        }
                    }
                    (1, _) => return Err("buffer UAV requires a buffer resource"),
                    (_, ResourceDimension::Texture2D) => {
                        return Err("unsupported Texture2D UAV dimension");
                    }
                    _ => return Err("unsupported UAV resource dimension"),
                };
                state
                    .graphics
                    .lock()
                    .map_err(|_| "graphics lock unavailable")?
                    .create_unordered_access_view(res.handle, &desc, CpuDescriptorHandle(dest))
                    .map_err(|_| "UAV range or destination rejected")?;
                Ok(())
            })();
            if trace {
                eprintln!(
                    "[CXL] CreateUav resource={:#x} counter={:#x} desc={:#x} dest={:#x} format={} dimension={} words={:?} slot={slot:?} result={:?}",
                    a.rdx,
                    a.r8,
                    a.r9,
                    dest,
                    format,
                    dimension,
                    &fields[..],
                    result.as_ref().err().copied().unwrap_or("ok")
                );
            }
            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateSampler" => {
            if a.rdx == 0 {
                return Err(FAULT);
            }
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            let mut raw = [0u8; 52];
            m.read_bytes(a.rdx, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            let desc = SamplerDesc {
                filter: read32(&raw, 0),
                address_u: read32(&raw, 4),
                address_v: read32(&raw, 8),
                address_w: read32(&raw, 12),
                mip_lod_bias: f32::from_bits(read32(&raw, 16)),
                min_lod: f32::from_bits(read32(&raw, 44)),
                max_lod: f32::from_bits(read32(&raw, 48)),
                border_color: [
                    f32::from_bits(read32(&raw, 28)),
                    f32::from_bits(read32(&raw, 32)),
                    f32::from_bits(read32(&raw, 36)),
                    f32::from_bits(read32(&raw, 40)),
                ],
            };
            state
                .graphics
                .lock()
                .unwrap()
                .create_sampler(&desc, CpuDescriptorHandle(a.r8))
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "CopyDescriptorsSimple" => {
            let ty = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            let count = a.rdx as u32;
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            if matches!(ty, 0 | 1) {
                let (dst_h, dst_i) = decode_view_heap_slot(&o, state, a.rcx, a.r8).ok_or(FAULT)?;
                let (src_h, src_i) = decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or(FAULT)?;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .copy_descriptors(dst_h, dst_i, src_h, src_i, count)
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            if matches!(ty, 2 | 3) {
                if count == 0 {
                    return Ok(0);
                }
                let (dst_hp, dst_i) = rtv_slot(&o, a.r8).ok_or(FAULT)?;
                let (src_hp, src_i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
                let cnt = count as usize;
                let (src_slice, src_views) = {
                    let sh = o.0.get(&src_hp).ok_or(FAULT)?;
                    let sr = sh.rtv.as_ref().ok_or(FAULT)?;
                    if sh.parent != Some(a.rcx)
                        || sr.heap_type != ty
                        || src_i
                            .checked_add(cnt)
                            .is_none_or(|end| end > sr.slots.len())
                    {
                        return Err(FAULT);
                    }
                    (
                        sr.slots[src_i..src_i + cnt].to_vec(),
                        sr.dsv_views[src_i..src_i + cnt].to_vec(),
                    )
                };
                let dh = o.0.get_mut(&dst_hp).ok_or(FAULT)?;
                if dh.parent != Some(a.rcx) {
                    return Err(FAULT);
                }
                let dr = dh.rtv.as_mut().ok_or(FAULT)?;
                if dr.heap_type != ty
                    || dst_i
                        .checked_add(cnt)
                        .is_none_or(|end| end > dr.slots.len())
                {
                    return Err(FAULT);
                }
                dr.slots[dst_i..dst_i + cnt].copy_from_slice(&src_slice);
                dr.dsv_views[dst_i..dst_i + cnt].copy_from_slice(&src_views);
                return Ok(0);
            }
            Err(FAULT)
        }
        "CopyDescriptors" => {
            let num_src = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32 as usize;
            let src_starts_ptr = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let src_sizes_ptr = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            let ty = a.get(7, m).map_err(ExitReason::MemoryFault)? as u32;
            let num_dst = a.rdx as u32 as usize;
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) || !matches!(ty, 0 | 1) {
                return Err(FAULT);
            }
            if num_dst == 0
                || num_src == 0
                || num_dst > 16
                || num_src > 16
                || a.r8 == 0
                || src_starts_ptr == 0
            {
                return Err(FAULT);
            }
            let mut dst_slots = Vec::new();
            for i in 0..num_dst {
                let start = m
                    .read_u64(a.r8 + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let cnt = if a.r9 == 0 {
                    1
                } else {
                    m.read_u32(a.r9 + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?
                };
                if cnt > 64 {
                    return Err(FAULT);
                }
                let (hp, base_idx) = decode_view_heap_slot(&o, state, a.rcx, start).ok_or(FAULT)?;
                for j in 0..cnt {
                    dst_slots.push((hp, base_idx + j));
                }
            }
            let mut src_slots = Vec::new();
            for i in 0..num_src {
                let start = m
                    .read_u64(src_starts_ptr + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let cnt = if src_sizes_ptr == 0 {
                    1
                } else {
                    m.read_u32(src_sizes_ptr + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?
                };
                if cnt > 64 {
                    return Err(FAULT);
                }
                let (hp, base_idx) = decode_view_heap_slot(&o, state, a.rcx, start).ok_or(FAULT)?;
                for j in 0..cnt {
                    src_slots.push((hp, base_idx + j));
                }
            }
            if dst_slots.len() != src_slots.len() {
                return Err(FAULT);
            }
            let mut g = state.graphics.lock().unwrap();
            for ((dh, di), (sh, si)) in dst_slots.into_iter().zip(src_slots) {
                g.copy_descriptors(dh, di, sh, si, 1).map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        "CreateRtv" => {
            let (hp, i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(a.rcx) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) {
                return Err(FAULT);
            }
            if a.rdx == 0 {
                // A null render target still requires an explicit view
                // description. It owns no resource and later binds/clears as a
                // null slot.
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let mut view = [0u8; 12];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let mip = read32(&view, 8);
                if !known_view_format(format) || dimension != 4 || mip != 0 {
                    return Err(FAULT);
                }
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] =
                    Some((0, GraphicsHandle::NULL));
                return Ok(0);
            }
            let res = o.0.get(&a.rdx).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Texture2D
                || (info.flags & 1 == 0 && info.initial_state != 4)
            {
                return Err(FAULT);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
                && matches!(info.format, 65 | 87)
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if a.r8 != 0 {
                    let mut v = [0u8; 12];
                    m.read_bytes(a.r8, &mut v)
                        .map_err(ExitReason::MemoryFault)?;
                    if read32(&v, 0) != info.format
                        || read32(&v, 4) != 4
                        || v[8..].iter().any(|&b| b != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let h = res.handle;
                let dev =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_validate_single_attachment(dev, h, false, info.format)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, h));
                return Ok(0);
            }
            // V18: MSAA views retain the existing native placement identity.
            if let Some(raw) = res
                .cxxviii_placed_desc
                .as_ref()
                .filter(|r| read32(*r, 36) > 1)
            {
                let depth = false;
                let format = if depth { 20 } else { 28 };
                let dimension = if depth { 5 } else { 6 };
                let samples = read32(raw, 36);
                if read16(raw, 28) != 1
                    || read16(raw, 30) != 1
                    || samples != 4
                    || info.format != (if depth { 19 } else { 28 })
                {
                    return Err(FAULT);
                }
                if a.r8 != 0 {
                    let mut view = [0u8; 16];
                    let len = if depth { 16 } else { 12 };
                    m.read_bytes(a.r8, &mut view[..len])
                        .map_err(ExitReason::MemoryFault)?;
                    eprintln!(
                        "[PHOENIX-V18-ATTACHMENT] kind=CreateRtv format={} dimension={} flags_or_unused={} union={}",
                        read32(&view, 0),
                        read32(&view, 4),
                        read32(&view, 8),
                        read32(&view, 12)
                    );
                    // Read-only depth/stencil views are not a writable view.
                    if read32(&view, 0) != format
                        || read32(&view, 4) != dimension
                        || (depth && read32(&view, 8) != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let handle = res.handle;
                let device =
                    o.0.get(&a.rcx)
                        .filter(|d| d.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_validate_attachment(device, handle, depth, format)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
                eprintln!(
                    "[PHOENIX-V18-ATTACHMENT] kind=CreateRtv resource={:#x} samples={samples} dest={:#x} result=ok",
                    a.rdx, a.r9
                );
                return Ok(0);
            }
            if a.r8 != 0 {
                let mut view = [0u8; 12];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let mip = read32(&view, 8);
                if format != info.format || dimension != 4 || mip >= u32::from(info.mip_levels) {
                    return Err(FAULT);
                }
            }
            let handle = res.handle;
            o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
            Ok(0)
        }
        "CreateDsv" => {
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            let (hp, i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(a.rcx) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 3) {
                return Err(FAULT);
            }
            if a.rdx == 0 {
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let mut view = [0u8; 16];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let flags = read32(&view, 8);
                let mip = read32(&view, 12);
                if !known_view_format(format) || dimension != 3 || flags & !3 != 0 || mip != 0 {
                    return Err(FAULT);
                }
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] =
                    Some((0, GraphicsHandle::NULL));
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().dsv_views[i] = Some(DsvViewMeta {
                    format,
                    flags,
                    mip_slice: mip,
                });
                return Ok(0);
            }
            let res = o.0.get(&a.rdx).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Texture2D
                || info.flags & 2 == 0
            {
                return Err(FAULT);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
                && matches!(info.format, 19 | 20)
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                let mut meta = DsvViewMeta {
                    format: 20,
                    flags: 0,
                    mip_slice: 0,
                };
                if a.r8 != 0 {
                    let mut v = [0u8; 16];
                    m.read_bytes(a.r8, &mut v)
                        .map_err(ExitReason::MemoryFault)?;
                    meta = DsvViewMeta {
                        format: read32(&v, 0),
                        flags: read32(&v, 8),
                        mip_slice: read32(&v, 12),
                    };
                    if !v368_typeless_dsv_view_accepted(
                        read32(&v, 0),
                        read32(&v, 4),
                        read32(&v, 8),
                        read32(&v, 12),
                        u32::from(info.mip_levels),
                    ) {
                        eprintln!(
                            "[PHOENIX-V77-D-DSV] rejected typeless depth view format={} dimension={} flags={} mip_slice={} resource_format={} mip_levels={}",
                            read32(&v, 0),
                            read32(&v, 4),
                            read32(&v, 8),
                            read32(&v, 12),
                            info.format,
                            info.mip_levels
                        );
                        return Err(FAULT);
                    }
                }
                let h = res.handle;
                let dev =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_validate_single_attachment(dev, h, true, 20)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, h));
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().dsv_views[i] = Some(meta);
                return Ok(0);
            }
            // V18: MSAA views retain the existing native placement identity.
            if let Some(raw) = res
                .cxxviii_placed_desc
                .as_ref()
                .filter(|r| read32(*r, 36) > 1)
            {
                let depth = true;
                let format = if depth { 20 } else { 28 };
                let dimension = if depth { 5 } else { 6 };
                let samples = read32(raw, 36);
                if read16(raw, 28) != 1
                    || read16(raw, 30) != 1
                    || samples != 4
                    || info.format != (if depth { 19 } else { 28 })
                {
                    return Err(FAULT);
                }
                let mut meta = DsvViewMeta {
                    format,
                    flags: 0,
                    mip_slice: 0,
                };
                if a.r8 != 0 {
                    let mut view = [0u8; 16];
                    let len = if depth { 16 } else { 12 };
                    m.read_bytes(a.r8, &mut view[..len])
                        .map_err(ExitReason::MemoryFault)?;
                    meta.flags = read32(&view, 8);
                    eprintln!(
                        "[PHOENIX-V18-ATTACHMENT] kind=CreateDsv format={} dimension={} flags_or_unused={} union={}",
                        read32(&view, 0),
                        read32(&view, 4),
                        read32(&view, 8),
                        read32(&view, 12)
                    );
                    // Read-only depth/stencil views are not a writable view.
                    if read32(&view, 0) != format
                        || read32(&view, 4) != dimension
                        || (depth && read32(&view, 8) != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let handle = res.handle;
                let device =
                    o.0.get(&a.rcx)
                        .filter(|d| d.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_validate_attachment(device, handle, depth, format)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().dsv_views[i] = Some(meta);
                eprintln!(
                    "[PHOENIX-V18-ATTACHMENT] kind=CreateDsv resource={:#x} samples={samples} dest={:#x} result=ok",
                    a.rdx, a.r9
                );
                return Ok(0);
            }
            let mut meta = DsvViewMeta {
                format: info.format,
                flags: 0,
                mip_slice: 0,
            };
            if a.r8 != 0 {
                let mut view = [0u8; 16];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let flags = read32(&view, 8);
                let mip = read32(&view, 12);
                // Typeless depth family (Microsoft Learn, DXGI_FORMAT /
                // D3D12_DEPTH_STENCIL_VIEW_DESC): an R32G8X24_TYPELESS
                // (19) or D32_FLOAT_S8X24_UINT (20) Texture2D admits the
                // typed DSV formats 20 (depth+stencil) and 40
                // (D32_FLOAT, depth only). READ_ONLY_STENCIL requires the
                // stencil-carrying format 20. Typeless formats (19/21/22)
                // are never admitted as DSV formats.
                let typeless_depth_compat = matches!(info.format, 19 | 20)
                    && matches!(format, 20 | 40)
                    && !(format == 40 && flags & 2 != 0);
                if (format != info.format && !typeless_depth_compat)
                    || dimension != 3
                    || flags & !3 != 0
                    || mip >= u32::from(info.mip_levels)
                {
                    return Err(FAULT);
                }
                meta = DsvViewMeta {
                    format,
                    flags,
                    mip_slice: mip,
                };
            }
            let handle = res.handle;
            o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
            o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().dsv_views[i] = Some(meta);
            Ok(0)
        }
        "ListClearDsv" => {
            let depth = f32::from_bits(a.r9 as u32);
            let num_rects = a.get(5, m).map_err(ExitReason::MemoryFault)? as u32;
            let clear_flags = a.r8 as u32;
            if clear_flags == 0
                || clear_flags & !3 != 0
                || !depth.is_finite()
                || !(0.0..=1.0).contains(&depth)
                || num_rects != 0
            {
                return Err(FAULT);
            }
            let device = list_device(&o, a.rcx).ok_or(FAULT)?;
            let (hp, i) = rtv_slot(&o, a.rdx).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(device) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 3) {
                return Err(FAULT);
            }
            let (ptr, handle) = heap.rtv.as_ref().unwrap().slots[i].ok_or(FAULT)?;
            if ptr == 0 {
                // Clearing a null depth view has no effect.
                return Ok(0);
            }
            let res = o.0.get(&ptr).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if res.handle != handle || info.device_ptr != device {
                return Err(FAULT);
            }
            // Read-only semantics are preserved per slot: clearing a plane
            // the view declared read-only is refused, never silently
            // performed as a writable clear.
            let meta = heap.rtv.as_ref().unwrap().dsv_views[i];
            if let Some(meta) = meta {
                if (clear_flags & 1 != 0 && meta.flags & 1 != 0)
                    || (clear_flags & 2 != 0 && meta.flags & 2 != 0)
                {
                    return Err(FAULT);
                }
            }
            if res.cxxviii_placed_desc.as_ref().is_some_and(|r| {
                read32(r, 36) > 1
                    || (std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS")
                        .is_some_and(|v| v == "1")
                        && matches!(info.format, 19 | 20)
                        && read32(r, 36) == 1)
            }) {
                let list =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let stencil = a.get(4, m).map_err(ExitReason::MemoryFault)? as u8;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_cmd_clear_depth(list.handle, handle, clear_flags, depth, stencil)
                    .map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        "ListClearRtv" => {
            if a.r9 as u32 != 0 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let device = list_device(&o, a.rcx).ok_or(FAULT)?;
            let (hp, i) = rtv_slot(&o, a.rdx).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(device) {
                return Err(FAULT);
            }
            let (ptr, handle) = heap.rtv.as_ref().ok_or(FAULT)?.slots[i].ok_or(FAULT)?;
            if ptr == 0 {
                // Clearing a null render target has no effect.
                return Ok(0);
            }
            let res = o.0.get(&ptr).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if res.handle != handle || info.device_ptr != device {
                return Err(FAULT);
            }
            let mut raw = [0u8; 16];
            m.read_bytes(a.r8, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                && info.format == 65
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) || info.flags & 1 == 0 {
                    return Err(FAULT);
                }
                let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                if color.iter().any(|f| !f.is_finite()) {
                    return Err(FAULT);
                }
                let alpha = (color[3].clamp(0., 1.) * 255.).round() as u8;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v369_record_alpha_clear(list.handle, handle, alpha)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.9-A8-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                && info.format == 87
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) || info.flags & 1 == 0 {
                    return Err(FAULT);
                }
                let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                if color.iter().any(|f| !f.is_finite()) {
                    return Err(FAULT);
                }
                let rgba = color.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v370_record_bgra_clear(list.handle, handle, rgba)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V37.0-BGRA-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            if info.format != 28
                && info.flags & 1 != 0
                && std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
                && crate::graphics_pipeline::phoenix_v36_6_color_bpp(info.format).is_some()
            {
                let color = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v36_6_record_color_clear(list.handle, handle, color)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.6-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            let mut color = [0u8; 4];
            for (i, x) in color.iter_mut().enumerate() {
                let f = f32::from_bits(read32(&raw, i * 4));
                if !f.is_finite() {
                    return Err(FAULT);
                }
                *x = (f.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_clear_render_target(list.handle, handle, color)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ResourceGpuVa" => {
            let info =
                o.0.get(&a.rcx)
                    .and_then(|x| x.resource.as_ref())
                    .ok_or(FAULT)?;
            // Upload-backed buffers only. This bounded ABI uses the existing
            // guest backing address as its opaque GPU address, not a host VA.
            Ok(info.upload.unwrap_or(0))
        }
        "ListVertexBuffers" => {
            if a.rdx as u32 != 0 || a.r8 as u32 != 1 {
                return Err(FAULT);
            }
            let mut v = [0u8; 16];
            m.read_bytes(a.r9, &mut v)
                .map_err(ExitReason::MemoryFault)?;
            let addr = read64(&v, 0);
            let size = read32(&v, 8) as usize;
            let stride = read32(&v, 12) as usize;
            if size == 0 || stride < 16 || stride > size {
                return Err(FAULT);
            }
            let device = list_device(&o, a.rcx).ok_or(FAULT)?;
            let list = o.0.get(&a.rcx).ok_or(FAULT)?;
            let (res, offset) =
                o.0.values()
                    .find_map(|res| {
                        let info = res.resource.as_ref()?;
                        let base = info.upload?;
                        let off = usize::try_from(addr.checked_sub(base)?).ok()?;
                        // Existing GraphicsContext bounds reads against the entire
                        // resource; admit only a view covering its remaining bytes.
                        (info.device_ptr == device
                            && off.checked_add(size).is_some_and(|end| end <= info.bytes))
                        .then_some((res, off))
                    })
                    .ok_or(FAULT)?;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_vertex_buffer(list.handle, res.handle, offset, stride)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListViewport" => {
            if a.rdx as u32 != 1 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let mut v = [0u8; 24];
            m.read_bytes(a.r8, &mut v)
                .map_err(ExitReason::MemoryFault)?;
            let f = |i: usize| f32::from_bits(read32(&v, i * 4));
            let (w, h) = (f(2), f(3));
            if f(0) != 0.0
                || f(1) != 0.0
                || f(4) != 0.0
                || f(5) != 1.0
                || !(1.0..=4096.0).contains(&w)
                || !(1.0..=4096.0).contains(&h)
                || w.fract() != 0.0
                || h.fract() != 0.0
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_viewport(list.handle, w as usize, h as usize)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListScissor" => {
            if a.rdx as u32 != 1 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let mut v = [0u8; 16];
            m.read_bytes(a.r8, &mut v)
                .map_err(ExitReason::MemoryFault)?;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_scissor_rect(
                    list.handle,
                    read32(&v, 0) as i32,
                    read32(&v, 4) as i32,
                    read32(&v, 8) as i32,
                    read32(&v, 12) as i32,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

fn new_empty_root(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let iid = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if read_iid(m, iid)? != Some(EMPTY_ROOT) {
        return Ok(NO_INTERFACE);
    }
    // PHOENIX_NATIVE_BATCH_V10: permit the same bounded RTS0 payload as
    // the serializer, plus the canonical 44-byte DXBC envelope.
    if a.rdx > 1
        || a.r8 == 0
        || !(16..=(crate::root_signature_codec::MAX_PAYLOAD as u64 + 44)).contains(&a.r9)
    {
        if std::env::var_os("XENORA_ROOT_SIGNATURE_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V10-ROOT] rejected envelope bytes={} node={}",
                a.r9, a.rdx
            );
        }
        return Ok(UNSUPPORTED);
    }
    let mut raw = vec![0u8; a.r9 as usize];
    m.read_bytes(a.r8, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let model = if raw.len() >= 44
        && &raw[..4] == b"DXBC"
        && read32(&raw, 20) == 1
        && read32(&raw, 24) as usize == raw.len()
        && read32(&raw, 28) == 1
        && read32(&raw, 32) == 36
        && &raw[36..40] == b"RTS0"
        && read32(&raw, 40) as usize == raw.len() - 44
    {
        let Ok(model) = crate::root_signature_codec::RootSignature::decode_rts0(&raw[44..]) else {
            return Ok(INVALID);
        };
        if super::d3d_root_blob::container(&model).ok().as_deref() != Some(raw.as_slice()) {
            return Ok(INVALID);
        }
        model
    } else if &raw[..4] == b"RTS0" {
        let Ok(model) = crate::root_signature_codec::RootSignature::decode_rts0(&raw) else {
            return Ok(INVALID);
        };
        model
    } else {
        return Ok(UNSUPPORTED);
    };

    if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
        eprintln!(
            "[CXCIV-root] node={:#x} bytes={} model={model:?}",
            a.rdx, a.r9
        );
    }

    // CXCVII: admit the documented SM 6.6 direct heap-indexing flags the
    // observed signature carries. The codec's structural validation already
    // bounded the field to 0x0fff; this policy rejects the bits nothing
    // public or observed names. Admission covers object creation only:
    // direct heap indexing from executing shaders is unsupported.
    if model.flags & !crate::graphics::ADMITTED_ROOT_SIGNATURE_FLAGS != 0 {
        if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
            eprintln!("[CXCIV-root-reject] flags={:#x}", model.flags);
        }
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let dev_handle = d.handle;
    if model.parameters.is_empty() && model.static_samplers.is_empty() {
        let Some(ptr) = allocate(
            m,
            &mut o,
            Kind::EmptyRoot,
            GraphicsHandle::NULL,
            Some(a.rcx),
            vt,
        )?
        else {
            return Ok(OUT_OF_MEMORY);
        };
        m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
        return Ok(0);
    }
    let mut g = state.graphics.lock().unwrap();

    let h = match g.create_com_root_signature_model(dev_handle, model) {
        Ok(h) => h,
        Err(error) => {
            if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
                eprintln!("[CXCIV-root-reject] {error:?}");
            }
            return Ok(UNSUPPORTED);
        }
    };
    match allocate(m, &mut o, Kind::RootSignature, h, Some(a.rcx), vt) {
        Ok(Some(ptr)) => {
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_root_signature(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
/// Name a shader container by its public magic where one is known.

// CXCVIII: bounded DirectX container directory parser.
// Format reference: LLVM DirectX/DXContainer documentation.
// Structural validation only; not cryptographic validation.

fn cxcviii_dxcontainer_parts(bytes: &[u8]) -> Option<Vec<([u8; 4], usize, usize)>> {
    fn word(bytes: &[u8], at: usize) -> Option<usize> {
        let end = at.checked_add(4)?;
        let raw: [u8; 4] = bytes.get(at..end)?.try_into().ok()?;
        Some(u32::from_le_bytes(raw) as usize)
    }

    if bytes.len() < 32 || bytes.len() > 1024 * 1024 || !bytes.starts_with(b"DXBC") {
        return None;
    }

    let total = word(bytes, 24)?;
    let count = word(bytes, 28)?;

    if total != bytes.len() || count == 0 || count > 128 {
        return None;
    }

    let directory_end = 32usize.checked_add(count.checked_mul(4)?)?;

    if directory_end > total {
        return None;
    }

    let mut parts = Vec::with_capacity(count);
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);

    for i in 0..count {
        let offset = word(bytes, 32 + i * 4)?;

        if offset < directory_end {
            return None;
        }

        let payload = offset.checked_add(8)?;
        let tag: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;

        let size = word(bytes, offset + 4)?;
        let end = payload.checked_add(size)?;

        if end > total || spans.iter().any(|&(a, b)| offset < b && a < end) {
            return None;
        }

        spans.push((offset, end));
        parts.push((tag, payload, size));
    }

    Some(parts)
}

#[cfg(test)]
mod phoenix_cxcviii_tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let mut b = vec![0u8; 48];
        b[..4].copy_from_slice(b"DXBC");
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[24..28].copy_from_slice(&48u32.to_le_bytes());
        b[28..32].copy_from_slice(&1u32.to_le_bytes());
        b[32..36].copy_from_slice(&36u32.to_le_bytes());
        b[36..40].copy_from_slice(b"SHDR");
        b[40..44].copy_from_slice(&4u32.to_le_bytes());
        b
    }

    #[test]
    fn phoenix_cxcviii_valid_directory() {
        assert_eq!(
            cxcviii_dxcontainer_parts(&fixture()),
            Some(vec![(*b"SHDR", 44, 4)])
        );
    }

    #[test]
    fn phoenix_cxcviii_truncated_payload() {
        let mut b = fixture();
        b[40..44].copy_from_slice(&100u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }

    #[test]
    fn phoenix_cxcviii_invalid_directory() {
        let mut b = fixture();
        b[32..36].copy_from_slice(&16u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }

    #[test]
    fn phoenix_cxcviii_overlapping_parts() {
        let mut b = fixture();
        b.resize(64, 0);
        b[24..28].copy_from_slice(&64u32.to_le_bytes());
        b[28..32].copy_from_slice(&2u32.to_le_bytes());
        b[32..36].copy_from_slice(&40u32.to_le_bytes());
        b[36..40].copy_from_slice(&40u32.to_le_bytes());
        b[40..44].copy_from_slice(b"SHDR");
        b[44..48].copy_from_slice(&4u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }
}

// CXCIX: public DXIL program envelope.
// Validates bounds and stage, not LLVM instruction semantics.

#[derive(Debug, PartialEq, Eq)]
struct CxcixDxilProgram {
    shader_kind: u16,
    shader_model: u8,
    dxil_version: u32,
    bitcode_offset: usize,
    bitcode_size: usize,
}

fn cxcix_parse_dxil_program(bytes: &[u8]) -> Option<CxcixDxilProgram> {
    fn word(b: &[u8], at: usize) -> Option<u32> {
        let raw: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;

        Some(u32::from_le_bytes(raw))
    }

    if bytes.len() < 24 || bytes.len() > 1048576 {
        return None;
    }

    let version = word(bytes, 0)?;
    let program_size = (word(bytes, 4)? as usize).checked_mul(4)?;

    if program_size != bytes.len() || bytes.get(8..12)? != b"DXIL" {
        return None;
    }

    let dxil_version = word(bytes, 12)?;

    // Bitcode offset is relative to the BitcodeHeader at +8.
    let relative_offset = word(bytes, 16)? as usize;
    let bitcode_size = word(bytes, 20)? as usize;

    if relative_offset < 16 || bitcode_size < 4 {
        return None;
    }

    let start = 8usize.checked_add(relative_offset)?;
    let end = start.checked_add(bitcode_size)?;

    let bitcode = bytes.get(start..end)?;

    if !bitcode.starts_with(b"BC\xc0\xde") {
        return None;
    }

    Some(CxcixDxilProgram {
        shader_kind: (version >> 16) as u16,
        shader_model: (version & 0xff) as u8,
        dxil_version,
        bitcode_offset: start,
        bitcode_size,
    })
}

#[cfg(test)]
mod phoenix_cxcix_tests {
    use super::*;

    // Authored program envelope, not an executable shader.
    fn fixture() -> Vec<u8> {
        let mut b = vec![0u8; 32];

        for (at, value) in [(0, 0x00010060u32), (4, 8), (12, 0x100), (16, 16), (20, 8)] {
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }

        b[8..12].copy_from_slice(b"DXIL");
        b[24..28].copy_from_slice(b"BC\xc0\xde");

        b
    }

    #[test]
    fn phoenix_cxcix_valid_envelope() {
        let p = cxcix_parse_dxil_program(&fixture()).unwrap();

        assert_eq!(p.shader_kind, 1);
        assert_eq!(p.shader_model, 0x60);
        assert_eq!(p.bitcode_offset, 24);
        assert_eq!(p.bitcode_size, 8);
    }

    #[test]
    fn phoenix_cxcix_invalid_offset() {
        let mut b = fixture();
        b[16..20].copy_from_slice(&0u32.to_le_bytes());

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_invalid_size() {
        let mut b = fixture();
        b[20..24].copy_from_slice(&100u32.to_le_bytes());

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_invalid_bitcode_magic() {
        let mut b = fixture();
        b[24] = 0;

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_truncated_program() {
        let mut b = fixture();
        b.truncate(28);

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }
}

fn shader_container_kind(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"XR2S") {
        "XR2S"
    } else if bytes.starts_with(b"DXBC") {
        "DXBC"
    } else if bytes.starts_with(b"DXIL") {
        "DXIL"
    } else {
        "unknown"
    }
}

/// FNV-1a fingerprint of a shader blob. It identifies a pipeline cache entry
/// by content within diagnostics; it is not a signature or security boundary.
fn shader_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn new_dxil_pipeline(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    if read_iid(m, a.r8)? != Some(DXIL_PIPELINE) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 {
        return Ok(INVALID);
    }
    // Public D3D12_GRAPHICS_PIPELINE_STATE_DESC, Win64 ABI (656 bytes).
    let mut raw = [0u8; 656];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let mut shaders = Vec::new();
    for offset in [8usize, 24] {
        let ptr = read64(&raw, offset);
        let n = read64(&raw, offset + 8);
        if ptr == 0 || !(20..=1024 * 1024).contains(&n) {
            return Ok(INVALID);
        }
        let mut bytes = vec![0u8; n as usize];
        m.read_bytes(ptr, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push(bytes);
    }
    let shader_trace = std::env::var_os("XENORA_CXXXIX_SHADER_TRACE").is_some();
    if shader_trace {
        eprintln!(
            "[CXXXIX] CreateGraphicsPipelineState vs={} ({} bytes, {:016x}) ps={} ({} bytes, {:016x}) identical={}",
            shader_container_kind(&shaders[0]),
            shaders[0].len(),
            shader_fingerprint(&shaders[0]),
            shader_container_kind(&shaders[1]),
            shaders[1].len(),
            shader_fingerprint(&shaders[1]),
            shaders[0] == shaders[1]
        );
    }
    let is_xr2s = shaders[0].starts_with(b"XR2S") && shaders[1].starts_with(b"XR2S");
    if is_xr2s {
        let input_ptr = read64(&raw, 552);
        let input_count = read32(&raw, 560);
        if input_count > 4 || (input_count > 0 && input_ptr == 0) {
            if shader_trace {
                eprintln!(
                    "[CXXXIX] XR2S input layout rejected: count={input_count} ptr={input_ptr:#x}"
                );
            }
            return Ok(UNSUPPORTED);
        }
        if input_count > 0 {
            let mut elem = vec![0u8; input_count as usize * 32];
            m.read_bytes(input_ptr, &mut elem)
                .map_err(ExitReason::MemoryFault)?;
        }
        if read32(&raw, 572) != 3
            || read32(&raw, 576) != 1
            || !matches!(read32(&raw, 580), 28 | 87)
            || read32(&raw, 616) != 1
        {
            if shader_trace {
                eprintln!(
                    "[CXXXIX] XR2S pipeline state rejected: prim={} rtv={} format={} samples={}",
                    read32(&raw, 572),
                    read32(&raw, 576),
                    read32(&raw, 580),
                    read32(&raw, 616)
                );
            }
            return Ok(UNSUPPORTED);
        }
        let mut o = objects.lock().unwrap();
        let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
            return Ok(INVALID);
        };
        if d.references == u32::MAX {
            return Ok(OUT_OF_MEMORY);
        }
        let dev_handle = d.handle;
        if !o.0.get(&read64(&raw, 0)).is_some_and(|x| {
            matches!(x.kind, Kind::EmptyRoot | Kind::RootSignature) && x.parent == Some(a.rcx)
        }) {
            return Ok(INVALID);
        }
        let pso_handle = {
            let mut g = state.graphics.lock().unwrap();
            match g.create_rdna2_pipeline(dev_handle, &shaders[0], &shaders[1]) {
                Ok(h) => h,
                Err(error) => {
                    if shader_trace {
                        eprintln!("[CXXXIX] XR2S pipeline translation rejected: {error:?}");
                    }
                    return Ok(UNSUPPORTED);
                }
            }
        };
        if a.r9 == 0 {
            let _ = state
                .graphics
                .lock()
                .unwrap()
                .destroy_rdna2_pipeline(pso_handle);
            return Ok(1);
        }
        match allocate(m, &mut o, Kind::Rdna2Pipeline, pso_handle, Some(a.rcx), vt) {
            Ok(Some(ptr)) => {
                m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
                return Ok(0);
            }
            result => {
                let _ = state
                    .graphics
                    .lock()
                    .unwrap()
                    .destroy_rdna2_pipeline(pso_handle);
                return match result {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }
    if shaders.iter().any(|s| s.len() < 32) {
        if shader_trace {
            eprintln!("[CXXXIX] shader container shorter than 32 bytes");
        }
        return Ok(INVALID);
    }
    // Resource-free VS/PS, no stream output, no vertex inputs, one RGBA8
    // target, no blending/depth/stencil, solid no-cull, sample count one.
    if [40, 48, 56, 64, 72, 80, 88, 104, 552, 632, 640]
        .into_iter()
        .any(|i| read64(&raw, i) != 0)
        || [
            96, 112, 116, 120, 124, 128, 132, 464, 468, 472, 480, 484, 488, 492, 496, 508, 560,
            568, 612, 620, 648,
        ]
        .into_iter()
        .any(|i| read32(&raw, i) != 0)
        || read32(&raw, 448) != u32::MAX
        || read32(&raw, 452) != 3
        || read32(&raw, 456) != 1
        || read32(&raw, 460) > 1
        || read32(&raw, 476) != 1
        || raw[164] != 15
        || read32(&raw, 572) != 3
        || read32(&raw, 576) != 1
        || read32(&raw, 580) != 28
        || read32(&raw, 616) != 1
        || read32(&raw, 624) > 1
        || (584..612).step_by(4).any(|i| read32(&raw, i) != 0)
    {
        if shader_trace {
            eprintln!(
                "[CXXXIX] DXIL pipeline rejected: root={:#x} node_mask={:#x} prim={} rtv={} format={} samples={} dsv={}",
                read64(&raw, 0),
                read64(&raw, 552),
                read32(&raw, 572),
                read32(&raw, 576),
                read32(&raw, 580),
                read32(&raw, 616),
                read32(&raw, 624)
            );
        }
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    if !o
        .0
        .get(&read64(&raw, 0))
        .is_some_and(|x| x.kind == Kind::EmptyRoot && x.parent == Some(a.rcx))
    {
        return Ok(INVALID);
    }
    let Some(id) = state
        .graphics
        .lock()
        .unwrap()
        .provisioned_dxil_id(&shaders[0], &shaders[1])
    else {
        if shader_trace {
            eprintln!(
                "[CXXXIX] no provisioned DXIL renderer for vs={} ps={}",
                shader_container_kind(&shaders[0]),
                shader_container_kind(&shaders[1])
            );
        }
        return Ok(UNSUPPORTED);
    };
    if a.r9 == 0 {
        return Ok(1);
    }
    let Some(ptr) = allocate(
        m,
        &mut o,
        Kind::DxilPipeline,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    o.0.get_mut(&ptr).unwrap().dxil_pipeline = Some(id);
    m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
fn dxil_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    use crate::graphics::GraphicsCommand as C;
    let mut o = objects.lock().unwrap();
    let list_obj =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let list_handle = list_obj.handle;
    let dxil_mode = list_obj.dxil_mode;
    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
    match name {
        "ListDxilPipeline" => {
            let p =
                o.0.get(&a.rdx)
                    .filter(|x| {
                        matches!(x.kind, Kind::DxilPipeline | Kind::Rdna2Pipeline)
                            && x.parent == Some(device)
                    })
                    .ok_or(FAULT)?;
            if p.kind == Kind::Rdna2Pipeline {
                let handle = p.handle;
                o.0.get_mut(&a.rcx).unwrap().dxil_mode = false;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .cmd_set_pipeline_state(list_handle, handle)
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            let id = p.dxil_pipeline.ok_or(FAULT)?;
            o.0.get_mut(&a.rcx).unwrap().dxil_mode = true;
            state
                .graphics
                .lock()
                .unwrap()
                .record_provisioned_dxil(list_handle, C::SetProvisionedDxilPipeline { id })
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListDxilRoot" => {
            let rs = o.0.get(&a.rdx).ok_or(FAULT)?;
            if rs.parent != Some(device) {
                return Err(FAULT);
            }
            let mut g = state.graphics.lock().unwrap();
            match rs.kind {
                Kind::EmptyRoot => g
                    .record_provisioned_dxil(list_handle, C::SetProvisionedDxilRoot)
                    .map_err(|_| FAULT)?,
                Kind::RootSignature => g
                    .cmd_set_graphics_root_signature(list_handle, rs.handle)
                    .map_err(|_| FAULT)?,
                _ => return Err(FAULT),
            }
            Ok(0)
        }
        "ListDxilTopology" => {
            if a.rdx != 4 {
                return Err(FAULT);
            }
            let mut g = state.graphics.lock().unwrap();
            if dxil_mode {
                g.record_provisioned_dxil(list_handle, C::SetProvisionedDxilTopology)
                    .map_err(|_| FAULT)?;
            } else {
                g.cmd_set_primitive_topology(list_handle, a.rdx as u32)
                    .map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        "ListDxilTarget" => {
            let num_rtv = a.rdx as u32;
            let single_handle = a.r9 as u32;
            let dsv_ptr = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            if dxil_mode {
                if num_rtv != 1 || a.r8 == 0 || single_handle > 1 || dsv_ptr != 0 {
                    return Err(FAULT);
                }
            } else if num_rtv > 1 || single_handle > 1 {
                return Err(FAULT);
            }
            let mut target_handle = None;
            let mut depth_handle = None;
            if num_rtv == 1 {
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let token = m.read_u64(a.r8).map_err(ExitReason::MemoryFault)?;
                let (hp, i) = rtv_slot(&o, token).ok_or(FAULT)?;
                let heap = o
                    .0
                    .get(&hp)
                    .filter(|x| {
                        x.parent == Some(device) && x.rtv.as_ref().is_some_and(|r| r.heap_type == 2)
                    })
                    .ok_or(FAULT)?;
                let (ptr, handle) = heap.rtv.as_ref().unwrap().slots[i].ok_or(FAULT)?;
                if ptr != 0 {
                    let res = o.0.get(&ptr).ok_or(FAULT)?;
                    let info = res.resource.as_ref().ok_or(FAULT)?;
                    if res.handle != handle || info.device_ptr != device {
                        return Err(FAULT);
                    }
                    target_handle = Some(handle);
                }
            }
            if dsv_ptr != 0 {
                let dsv_token = m.read_u64(dsv_ptr).map_err(ExitReason::MemoryFault)?;
                let (hp, i) = rtv_slot(&o, dsv_token).ok_or(FAULT)?;
                let heap = o
                    .0
                    .get(&hp)
                    .filter(|x| {
                        x.parent == Some(device) && x.rtv.as_ref().is_some_and(|r| r.heap_type == 3)
                    })
                    .ok_or(FAULT)?;
                let (ptr, handle) = heap.rtv.as_ref().unwrap().slots[i].ok_or(FAULT)?;
                if ptr != 0 {
                    let res = o.0.get(&ptr).ok_or(FAULT)?;
                    let info = res.resource.as_ref().ok_or(FAULT)?;
                    if res.handle != handle || info.device_ptr != device {
                        return Err(FAULT);
                    }
                    depth_handle = Some(handle);
                }
            }
            let mut g = state.graphics.lock().unwrap();
            if dxil_mode {
                g.record_provisioned_dxil(
                    list_handle,
                    C::SetProvisionedDxilTarget {
                        target: target_handle.ok_or(FAULT)?,
                    },
                )
                .map_err(|_| FAULT)?;
            } else {
                if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1") {
                    g.phoenix_v368_set_targets(list_handle, target_handle, depth_handle)
                        .map_err(|e| {
                            eprintln!("[PHOENIX-V36.8-OM-REJECT] {e:?}");
                            FAULT
                        })?;
                } else {
                    g.cmd_set_render_targets(list_handle, target_handle, [0, 0, 0, 255])
                        .map_err(|_| FAULT)?;
                }
            }
            Ok(0)
        }
        "ListDxilDraw" => {
            let start_instance = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let mut g = state.graphics.lock().unwrap();
            if dxil_mode {
                if a.rdx != 3 || a.r8 != 1 || a.r9 != 0 || start_instance != 0 {
                    return Err(FAULT);
                }
                g.record_provisioned_dxil(list_handle, C::DrawProvisionedDxilTriangle)
                    .map_err(|_| FAULT)?;
            } else {
                g.cmd_draw_instanced(
                    list_handle,
                    a.rdx as u32,
                    a.r8 as u32,
                    a.r9 as u32,
                    start_instance as u32,
                )
                .map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

fn list_batch3_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let list_handle =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?
            .handle;
    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
    match name {
        "ListCopyTextureRegion" => {
            let dst_x = a.r8 as u32;
            let dst_y = a.r9 as u32;
            let dst_z = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            let src_loc = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let src_box = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            if a.rdx == 0 || src_loc == 0 || dst_x != 0 || dst_y != 0 || dst_z != 0 || src_box != 0
            {
                return Err(FAULT);
            }
            let mut dst_raw = [0u8; 48];
            let mut src_raw = [0u8; 48];
            m.read_bytes(a.rdx, &mut dst_raw)
                .map_err(ExitReason::MemoryFault)?;
            m.read_bytes(src_loc, &mut src_raw)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&dst_raw, 8) != 0 || read32(&src_raw, 8) != 1 {
                return Err(FAULT);
            }
            let dst_ptr = read64(&dst_raw, 0);
            let dst_mip = read32(&dst_raw, 16);
            let src_ptr = read64(&src_raw, 0);
            let src_offset = read64(&src_raw, 16);
            let row_pitch = read32(&src_raw, 40);
            let dst_res =
                o.0.get(&dst_ptr)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            let src_res =
                o.0.get(&src_ptr)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            if dst_res
                .resource
                .as_ref()
                .is_none_or(|r| r.device_ptr != device)
                || src_res
                    .resource
                    .as_ref()
                    .is_none_or(|r| r.device_ptr != device)
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_copy_buffer_to_texture_mip(
                    list_handle,
                    dst_res.handle,
                    dst_mip,
                    src_res.handle,
                    src_offset,
                    row_pitch,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListCopyResource" => {
            let dst_res =
                o.0.get(&a.rdx)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            let src_res =
                o.0.get(&a.r8)
                    .filter(|x| x.kind == Kind::Resource)
                    .ok_or(FAULT)?;
            if dst_res
                .resource
                .as_ref()
                .is_none_or(|r| r.device_ptr != device)
                || src_res
                    .resource
                    .as_ref()
                    .is_none_or(|r| r.device_ptr != device)
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v27_cmd_copy_resource(list_handle, dst_res.handle, src_res.handle)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetDescriptorHeaps" => {
            let count = a.rdx as u32 as usize;
            if count > 2 || (count > 0 && (a.r8 == 0 || !m.can_read(a.r8, count * 8))) {
                return Err(FAULT);
            }
            let mut heaps = Vec::with_capacity(count);
            for i in 0..count {
                let ptr = m
                    .read_u64(a.r8 + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let hp =
                    o.0.get(&ptr)
                        .filter(|x| x.kind == Kind::ViewHeap && x.parent == Some(device))
                        .ok_or(FAULT)?;
                heaps.push(hp.handle);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_descriptor_heaps(list_handle, &heaps)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootTable" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_descriptor_table(
                    list_handle,
                    a.rdx as u32,
                    GpuDescriptorHandle(a.r8),
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootConstant" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_32bit_constants(
                    list_handle,
                    a.rdx as u32,
                    a.r9 as u32,
                    &[a.r8 as u32],
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootConstants" => {
            let num = a.r8 as u32 as usize;
            let dest_off = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            if num == 0 || num > 64 || a.r9 == 0 || !m.can_read(a.r9, num * 4) {
                return Err(FAULT);
            }
            let mut vals = Vec::with_capacity(num);
            for i in 0..num {
                vals.push(
                    m.read_u32(a.r9 + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?,
                );
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_32bit_constants(list_handle, a.rdx as u32, dest_off, &vals)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootCbv" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_constant_buffer_view(list_handle, a.rdx as u32, a.r8)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetRootSrv" => {
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_graphics_root_shader_resource_view(list_handle, a.rdx as u32, a.r8)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListSetIndexBuffer" => {
            if a.rdx == 0 {
                return Err(FAULT);
            }
            let mut raw = [0u8; 16];
            m.read_bytes(a.rdx, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            let va = read64(&raw, 0);
            let size = read32(&raw, 8) as usize;
            let format = read32(&raw, 12);
            let (res_handle, offset) = resolve_upload_buffer(&o, device, va, size).ok_or(FAULT)?;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_index_buffer(list_handle, res_handle, offset, format)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListDrawIndexed" => {
            let start_instance = a.get(5, m).map_err(ExitReason::MemoryFault)? as u32;
            let base_vertex = a.get(4, m).map_err(ExitReason::MemoryFault)? as i32;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_draw_indexed_instanced(
                    list_handle,
                    a.rdx as u32,
                    a.r8 as u32,
                    a.r9 as u32,
                    base_vertex,
                    start_instance,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

fn object_set_name(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    if !objects.lock().unwrap().0.contains_key(&a.rcx) {
        return Err(FAULT);
    }
    if a.rdx != 0 {
        for i in 0..256u64 {
            let ch = m.read_u16(a.rdx + i * 2).map_err(ExitReason::MemoryFault)?;
            if ch == 0 {
                break;
            }
        }
    }
    Ok(0)
}

fn child_get_device(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r8 == 0 {
        return Ok(INVALID);
    }
    m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(m, a.rdx)? else {
        return Ok(INVALID);
    };
    if !is_device_iid(&iid) && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let mut o = objects.lock().unwrap();
    let Some(obj) = o.0.get(&a.rcx) else {
        return Err(FAULT);
    };
    let device_ptr = match obj.kind {
        Kind::List => list_device(&o, a.rcx).ok_or(FAULT)?,
        Kind::Device => return Ok(INVALID),
        _ => obj.parent.ok_or(FAULT)?,
    };
    let dev = o.0.get_mut(&device_ptr).ok_or(FAULT)?;
    if dev.kind != Kind::Device {
        return Err(FAULT);
    }
    let Some(next) = dev.references.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    dev.references = next;
    m.write_u64(a.r8, device_ptr)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn device_check_feature_support(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !objects
        .lock()
        .unwrap()
        .0
        .get(&a.rcx)
        .is_some_and(|x| x.kind == Kind::Device)
    {
        return Err(FAULT);
    }
    if a.r8 == 0 {
        return Ok(INVALID);
    }
    let feature = a.rdx as u32;
    let size = a.r9 as u32;
    match feature {
        // D3D12_FEATURE_D3D12_OPTIONS (64 bytes)
        0 => {
            if size != 64 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 64).map_err(ExitReason::MemoryFault)?;
            let opts: [u32; 16] = [1, 1, 2, 3, 3, 1, 1, 1, 3, 40, 0, 0, 0, 0, 1, 2];
            let mut buf = [0u8; 64];
            for (i, w) in opts.iter().enumerate() {
                buf[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_ARCHITECTURE (16 bytes)
        1 => {
            if size != 16 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 16];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&buf, 0) != 0 {
                return Ok(INVALID);
            }
            buf[4..8].copy_from_slice(&0u32.to_le_bytes()); // TileBasedRenderer = FALSE
            buf[8..12].copy_from_slice(&1u32.to_le_bytes()); // UMA = TRUE
            buf[12..16].copy_from_slice(&1u32.to_le_bytes()); // CacheCoherentUMA = TRUE
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_FEATURE_LEVELS (24 bytes)
        2 => {
            if size != 24 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 24];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let count = read32(&buf, 0) as usize;
            let requested_ptr = read64(&buf, 8);
            if count == 0 || count > 32 || requested_ptr == 0 {
                return Ok(INVALID);
            }
            let mut best = None;
            for i in 0..count {
                let lvl = m
                    .read_u32(requested_ptr + i as u64 * 4)
                    .map_err(ExitReason::MemoryFault)?;
                if matches!(
                    lvl,
                    0x9100
                        | 0x9200
                        | 0x9300
                        | 0xa000
                        | 0xa100
                        | 0xb000
                        | 0xb100
                        | 0xc000
                        | 0xc100
                        | 0xc200
                ) {
                    best = Some(best.map_or(lvl, |prev: u32| prev.max(lvl)));
                }
            }
            let Some(highest) = best else {
                return Ok(UNSUPPORTED);
            };
            m.write_u32(a.r8 + 16, highest)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_FORMAT_SUPPORT (12 bytes)
        3 => {
            if size != 12 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 12];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let fmt = read32(&buf, 0);
            let (s1, s2): (u32, u32) = match fmt {
                28 | 29 | 87 | 91 => (0x0000_ffff, 0x0000_00ff),
                71 => (0x0000_00f3, 0),
                40 | 45 => (0x0000_40f3, 0),
                42 | 57 => (0x0000_0013, 0),
                _ => (0, 0),
            };
            buf[4..8].copy_from_slice(&s1.to_le_bytes());
            buf[8..12].copy_from_slice(&s2.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS (16 bytes)
        4 => {
            if size != 16 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 16];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let sample_count = read32(&buf, 4);
            let quality_levels = if sample_count == 1 { 1u32 } else { 0u32 };
            m.write_u32(a.r8 + 12, quality_levels)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_SHADER_MODEL (4 bytes)
        7 => {
            if size != 4 {
                return Ok(INVALID);
            }
            let requested = m.read_u32(a.r8).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8, requested.min(0x66))
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS1 (24 bytes)
        8 => {
            if size != 24 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 24).map_err(ExitReason::MemoryFault)?;
            let vals: [u32; 6] = [1, 32, 64, 1024, 1, 1];
            let mut buf = [0u8; 24];
            for (i, v) in vals.iter().enumerate() {
                buf[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_ARCHITECTURE1 (20 bytes)
        16 => {
            if size != 20 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 20];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&buf, 0) != 0 {
                return Ok(INVALID);
            }
            buf[4..8].copy_from_slice(&0u32.to_le_bytes());
            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
            buf[12..16].copy_from_slice(&1u32.to_le_bytes());
            buf[16..20].copy_from_slice(&0u32.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS4 (12 bytes)
        23 => {
            if size != 12 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 12).map_err(ExitReason::MemoryFault)?;
            let mut buf = [0u8; 12];
            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        _ => Ok(UNSUPPORTED),
    }
}

fn dxgi_bytes_per_texel(fmt: u32) -> u64 {
    match fmt {
        // R8_TYPELESS..=R8_SINT, A8_UNORM
        60..=65 => 1,
        // R16_TYPELESS..=R16_SINT, R8G8_TYPELESS..=R8G8_SINT, B5G6R5_UNORM, B5G5R5A1_UNORM
        53..=59 | 48..=52 | 85 | 86 => 2,
        // R32G32B32A32_TYPELESS..=R32G32B32A32_SINT
        1..=4 => 16,
        // R32G32B32_TYPELESS..=R32G32B32_SINT
        5..=8 => 12,
        // R16G16B16A16_*, R32G32_*
        9..=18 => 8,
        // Default 4 bytes per texel (RGBA8, R32, D24S8, etc.)
        _ => 4,
    }
}

fn resource_desc_size(raw: &[u8; 56]) -> u64 {
    if super::xg_linear_computer::experimental_xg_enabled() {
        if let Some((size, alignment)) =
            super::xg_linear_computer::phoenix_v4_surface_allocation(raw)
        {
            return size.div_ceil(alignment) * alignment;
        }
    }

    let layout = read32(raw, 44);
    if matches!(layout, 0x101 | 0x105 | 0x106 | 0x109 | 0x10a) {
        if let Some((bytes, align)) =
            crate::services::xg_linear_computer::compute_surface_allocation(raw)
        {
            let a = align.max(65536);
            return bytes.div_ceil(a).saturating_mul(a);
        }
    }
    let dim = read32(raw, 0);
    let width = read64(raw, 16);
    let height = u64::from(read32(raw, 24).max(1));
    let depth = u64::from(read16(raw, 28).max(1));
    let mips = u32::from(read16(raw, 30).max(1));
    let fmt = read32(raw, 32);
    if dim == 1 {
        width.div_ceil(65536).saturating_mul(65536)
    } else if let Some(tf) = TextureFormat::from_dxgi(fmt) {
        let mut bytes = 0u64;
        for level in 0..mips {
            let (lw, lh) = TextureFormat::level_extent(
                width.min(u64::from(u32::MAX)) as u32,
                height.min(u64::from(u32::MAX)) as u32,
                level,
            );
            let ld = if dim == 4 { (depth >> level).max(1) } else { 1 };
            bytes = bytes.saturating_add((tf.level_size(lw, lh) as u64).saturating_mul(ld));
        }
        if dim != 4 {
            bytes = bytes.saturating_mul(depth);
        }
        bytes.div_ceil(65536).saturating_mul(65536)
    } else {
        let bpp = dxgi_bytes_per_texel(fmt);
        let mut bytes = 0u64;
        for level in 0..mips {
            let lw = (width >> level).max(1);
            let lh = if dim >= 3 {
                (height >> level).max(1)
            } else {
                1
            };
            let ld = if dim == 4 { (depth >> level).max(1) } else { 1 };
            bytes =
                bytes.saturating_add(lw.saturating_mul(lh).saturating_mul(ld).saturating_mul(bpp));
        }
        if dim != 4 {
            bytes = bytes.saturating_mul(depth);
        }
        bytes.div_ceil(65536).saturating_mul(65536)
    }
}

fn device_get_resource_allocation_info(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // Phoenix CXLVI: support both the existing fixture ABI
    // and the observed hidden-return-buffer-first ABI.
    let (device, out, layout) = {
        let o = objects.lock().unwrap();

        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx, "this-first"),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx, "sret-first"),
            _ => return Err(FAULT),
        }
    };

    let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

    if out == 0 || !matches!(a.r8, 0 | 1) {
        return Err(FAULT);
    }

    let out_end = out.checked_add(16).ok_or(FAULT)?;

    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)?;

    let object_end = device.checked_add(object_size as u64).ok_or(FAULT)?;

    if out < object_end && device < out_end {
        return Err(FAULT);
    }

    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;

    let num_descs = a.r9 as u32;
    let p_descs = a.get(4, m).map_err(ExitReason::MemoryFault)?;

    if trace {
        eprintln!(
            "[CXLVI] GetResourceAllocationInfo layout={layout} device={device:#x} out={out:#x} node={} count={} descs={p_descs:#x}",
            a.r8, num_descs
        );
    }

    if num_descs == 0 || num_descs > 64 || p_descs == 0 {
        return Err(FAULT);
    }

    let desc_end = p_descs
        .checked_add(u64::from(num_descs) * 56)
        .ok_or(FAULT)?;

    if out < desc_end && p_descs < out_end {
        return Err(FAULT);
    }

    let mut total_size = 0u64;
    let mut total_alignment = 65536u64;

    for index in 0..u64::from(num_descs) {
        let mut raw = [0u8; 56];

        let addr = p_descs.checked_add(index * 56).ok_or(FAULT)?;

        m.read_bytes(addr, &mut raw)
            .map_err(ExitReason::MemoryFault)?;

        let dim = read32(&raw, 0);
        let width = read64(&raw, 16);
        let height = read32(&raw, 24);
        let depth = read16(&raw, 28);
        let mips = read16(&raw, 30);
        let format = read32(&raw, 32);

        if trace {
            eprintln!(
                "[CXLVI] allocation-desc index={index} dim={dim} width={width} height={height} depth={depth} mips={mips} format={format} words={:08x?}",
                (0..14).map(|i| read32(&raw, i * 4)).collect::<Vec<_>>()
            );
        }

        // Retain existing supported sizing logic.
        // Exact Xbox texture tiling remains a separate contract.
        if !matches!(dim, 1..=4)
            || width == 0
            || width > (1u64 << 40)
            || mips > 32
            || (dim >= 2 && (height == 0 || depth == 0))
        {
            return Err(FAULT);
        }

        if num_descs == 1 && super::xg_linear_computer::experimental_xg_enabled() {
            if let Some((bytes, alignment)) =
                super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
            {
                let mut info = [0u8; 16];
                info[0..8].copy_from_slice(&bytes.to_le_bytes());
                info[8..16].copy_from_slice(&alignment.to_le_bytes());

                m.write_bytes(out, &info).map_err(ExitReason::MemoryFault)?;

                if trace {
                    eprintln!("[XG-EXPERIMENT] allocation size={bytes} alignment={alignment}");
                }

                return Ok(out);
            }
        }

        let (size, align) = if read32(&raw, 36) > 1 {
            phoenix_v11_shape(&raw).ok_or(FAULT)?
        } else {
            (resource_desc_size(&raw).max(65536), 65536)
        };
        total_size = total_size.checked_add(align - 1).ok_or(FAULT)? & !(align - 1);
        total_size = total_size.checked_add(size).ok_or(FAULT)?;
        total_alignment = total_alignment.max(align);
    }

    let mut info = [0u8; 16];

    info[0..8].copy_from_slice(&total_size.to_le_bytes());
    info[8..16].copy_from_slice(&total_alignment.to_le_bytes());

    m.write_bytes(out, &info).map_err(ExitReason::MemoryFault)?;

    if trace {
        eprintln!(
            "[CXLVI] allocation-result size={total_size} alignment={total_alignment} result=ok"
        );
    }

    Ok(out)
}

// PHOENIX_FIRST_LIGHT_V11: the console extended allocation query. The result
// is allocation metadata, NOT an allocation, resource, GPU binding or PSO.
// 72-byte DESC1 records, 24-byte {offset, alignment, size} records.
fn phoenix_v11_shape(raw: &[u8; 56]) -> Option<(u64, u64)> {
    let dim = read32(raw, 0);
    let align = read64(raw, 8);
    let w = read64(raw, 16);
    let h = u64::from(read32(raw, 24));
    let d = u64::from(read16(raw, 28));
    let mips = u32::from(read16(raw, 30));
    let fmt = read32(raw, 32);
    let samples = u64::from(read32(raw, 36));
    let quality = read32(raw, 40);
    let layout = read32(raw, 44);
    if !matches!(dim, 1..=4)
        || w == 0
        || w > (1u64 << 40)
        || h == 0
        || d == 0
        || mips > 32
        || !matches!(samples, 1 | 2 | 4 | 8)
        || quality != 0
    {
        return None;
    }
    if dim == 1 {
        if h != 1 || d != 1 || mips != 1 || samples != 1 || fmt != 0 || !matches!(align, 0 | 65536)
        {
            return None;
        }
        return Some((w.checked_add(65535)? & !65535, 65536));
    }
    if w > 16384 || h > 16384 || d > 2048 || (dim == 2 && h != 1) {
        return None;
    }
    if samples > 1 && (dim != 3 || mips != 1 || layout != 0) {
        return None;
    }
    if samples == 1 && super::xg_linear_computer::experimental_xg_enabled() {
        if let Some((bytes, a)) = super::xg_linear_computer::phoenix_v4_surface_allocation(raw) {
            return Some((bytes, a));
        }
    }
    if samples == 1 && layout == 0x102 && dim == 3 {
        return phoenix_v70_sw256bd_shape(raw);
    }
    if samples == 1 && matches!(layout, 0x101 | 0x105 | 0x106 | 0x109 | 0x10a) {
        return super::xg_linear_computer::compute_surface_allocation(raw);
    }
    // Console layout word 0x100 = mode 0 (linear): same standard
    // conservative sizing as layout 0/1 below (modes 1/5/9 and the
    // 0x102 SW_256B_D tile shape are dispatched above).
    if !matches!(layout, 0 | 1 | 0x100) {
        return None;
    }
    // Format classes are explicit; never guess an unknown format's byte size.
    let (bw, bh, bpb): (u64, u64, u64) = match fmt {
        1..=4 => (1, 1, 16),
        5..=8 => (1, 1, 12),
        9..=22 => (1, 1, 8),
        23..=32 | 39..=47 | 67 | 87..=93 => (1, 1, 4),
        33..=38 => (1, 1, 8),
        48..=59 | 85 | 86 | 115 => (1, 1, 2),
        60..=65 => (1, 1, 1),
        70..=72 | 79..=81 => (4, 4, 8),
        73..=78 | 82..=84 | 94..=99 => (4, 4, 16),
        _ => return None,
    };
    if samples > 1 && (bw != 1 || bh != 1) {
        return None;
    }
    let natural = 64 - (w.max(h).max(if dim == 4 { d } else { 1 })).leading_zeros();
    let levels = if mips == 0 { natural } else { mips };
    if levels == 0 || levels > natural {
        return None;
    }
    // Standard conservative allocation model for unknown native swizzles;
    // default MSAA placement alignment is 4 MiB, normal textures 64 KiB.
    let a = if samples > 1 {
        4u64 * 1024 * 1024
    } else {
        65536
    };
    if align != 0 && align != a {
        return None;
    }
    let mut size = 0u64;
    for level in 0..levels {
        let x = (w >> level).max(1).div_ceil(bw);
        let y = (h >> level).max(1).div_ceil(bh);
        let z = if dim == 4 { (d >> level).max(1) } else { d };
        size = size.checked_add(
            x.checked_mul(y)?
                .checked_mul(z)?
                .checked_mul(bpb)?
                .checked_mul(samples)?,
        )?;
    }
    Some((size.checked_add(a - 1)? & !(a - 1), a))
}
// PHOENIX_V70_SW256BD: layout word 0x102 is 0x100 | swizzle mode 2 in the
// console layout-word rule (public XCL/Leonida models of the console layout
// library agree: 0x100 | AddrLib mode; mode 2 = SW_256B_D). Sizing uses the
// same documented 256-byte tile geometry as the in-repo AddrLib-differential
// tiling model (xenora-texture TiledSurfaceLayout): elements per tile from
// the byte-per-element size, split ceil/floor across x/y, edge tiles padded.
// Bounded to the observed guest shape class: 2D, single sample,
// uncompressed formats, mip chains sized per level for levels larger than
// one tile (sub-tile tail packing is not modeled); alignment follows the
// existing conservative 64 KiB model. Allocation metadata only: no
// 256B_D detile/element-offset claim.
fn phoenix_v70_sw256bd_shape(raw: &[u8; 56]) -> Option<(u64, u64)> {
    let align = read64(raw, 8);
    let w = read64(raw, 16);
    let h = u64::from(read32(raw, 24));
    let d = u64::from(read16(raw, 28));
    let mips = u32::from(read16(raw, 30));
    let fmt = read32(raw, 32);
    let samples = u64::from(read32(raw, 36));
    let quality = read32(raw, 40);
    if read32(raw, 0) != 3
        || samples != 1
        || quality != 0
        || mips > 32
        || d == 0
        || w == 0
        || w > 16384
        || h == 0
        || h > 16384
    {
        return None;
    }
    if align != 0 && align != 65536 {
        return None;
    }
    let bpb: u64 = match fmt {
        1..=4 => 16,
        5..=8 => 12,
        9..=22 => 8,
        23..=32 | 39..=47 | 67 | 87..=93 => 4,
        33..=38 => 8,
        48..=59 | 85 | 86 | 115 => 2,
        60..=65 => 1,
        _ => return None,
    };
    if !bpb.is_power_of_two() {
        return None;
    }
    let elem_bits = 8 - bpb.trailing_zeros();
    let x_bits = elem_bits.div_ceil(2);
    let y_bits = elem_bits / 2;
    // PHOENIX_V70_SW256BD_MIPS: mip chains size per level with the same
    // tile geometry (rerun #24: fmt26 R11G11B10_FLOAT 1280x720, 5 mips,
    // rejected while mips==1 was required). Every level here is far larger
    // than one tile, so no sub-tile tail packing arises; levels shrink to
    // a single tile minimum through the same ceil formula.
    let natural = 64 - w.max(h).leading_zeros();
    let levels = if mips == 0 { natural } else { mips };
    if levels == 0 || levels > natural {
        return None;
    }
    let mut size = 0u64;
    for level in 0..levels {
        let lw = (w >> level).max(1);
        let lh = (h >> level).max(1);
        let tiles_x = lw.div_ceil(1u64 << x_bits);
        let tiles_y = lh.div_ceil(1u64 << y_bits);
        size = size.checked_add(tiles_x.checked_mul(tiles_y)?.checked_mul(256)?)?;
    }
    let size = size.checked_mul(d)?;
    Some((size.checked_add(65535)? & !65535, 65536))
}

// PHOENIX-V36.7: only the observed ordinary single-sample A8 RT
// extension shape. The final word's meaning is not established. This
// admits allocation metadata, not a resource or a native texture.
fn phoenix_v367_a8_allocation(desc: &[u8; 72], enabled: bool) -> Option<(u64, u64)> {
    let raw: &[u8; 56] = desc[..56].try_into().ok()?;
    if !enabled
        || read32(raw, 0) != 3
        || !matches!(read32(raw, 32), 65 | 87)
        || read32(raw, 36) != 1
        || read32(raw, 40) != 0
        || read32(raw, 44) != 0
        || read32(raw, 48) != 0x00300001
        || read16(raw, 28) != 1
        || read16(raw, 30) != 1
        || read64(raw, 8) != 0
        || desc[56..64].iter().any(|&b| b != 0)
        || read32(desc, 64) != 1
    {
        return None;
    }
    phoenix_v11_shape(raw)
}

#[cfg(test)]
#[test]
fn phoenix_v70_dxgi_format_mapping_distinct() {
    use crate::graphics::TextureFormat;
    assert!(matches!(
        TextureFormat::from_dxgi(10),
        Some(TextureFormat::Rgba16Float)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(26),
        Some(TextureFormat::R11G11B10Float)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(28),
        Some(TextureFormat::Rgba8Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(42),
        Some(TextureFormat::R32Uint)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(61),
        Some(TextureFormat::R8Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(62),
        Some(TextureFormat::R8Uint)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(21),
        Some(TextureFormat::R32FloatX8X24Typeless)
    ));
    assert_eq!(
        TextureFormat::R32FloatX8X24Typeless.level_size(2560, 1440),
        2560 * 1440 * 8
    );
    assert_eq!(TextureFormat::R8Uint.level_size(640, 360), 640 * 360);
    assert!(matches!(
        TextureFormat::from_dxgi(71),
        Some(TextureFormat::Bc1Unorm)
    ));
    assert!(
        matches!(
            TextureFormat::from_dxgi(24),
            Some(TextureFormat::Rgb10A2Unorm)
        ),
        "R10G10B10A2_UNORM must map to its own variant, not alias R16G16B16A16_FLOAT"
    );
    assert!(
        TextureFormat::from_dxgi(67).is_none(),
        "R9G9B9E5_SHAREDEXP must not alias R11G11B10_FLOAT"
    );
    assert_eq!(
        TextureFormat::R11G11B10Float.level_size(1280, 720),
        1280 * 720 * 4
    );
    assert_eq!(
        TextureFormat::Rgba16Float.level_size(1280, 720),
        1280 * 720 * 8
    );
    // Allocation table: DXGI 33 (R16G16_TYPELESS) is 8 bytes per texel.
    let mut d = [0u8; 56];
    for (o, v) in [(0, 3u32), (16, 32), (24, 32), (32, 33), (36, 1)] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(phoenix_v11_shape(&d), Some((65536, 65536)));
}

#[cfg(test)]
#[test]
fn phoenix_v70_sw256bd_allocation_bounded() {
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 1280),
        (24, 720),
        (32, 42),
        (36, 1),
        (44, 0x102),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    // R32_UINT 1280x720: 8x8-element tiles, 160x90 tiles of 256 B, padded to 64 KiB.
    let expect = (160u64 * 90 * 256).div_ceil(65536) * 65536;
    assert_eq!(phoenix_v11_shape(&d), Some((expect, 65536)));
    for (offset, value) in [(36, 2u32), (30, 99), (44, 0x103), (32, 73), (0, 2)] {
        let mut bad = d;
        if offset == 30 {
            bad[offset..offset + 2].copy_from_slice(&u16::to_le_bytes(value as u16));
        } else {
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            phoenix_v11_shape(&bad),
            None,
            "offset {offset} value {value}"
        );
    }
    // Odd extents pad to whole tiles: 1281x721 -> 161x91 tiles.
    let mut odd = d;
    odd[16..20].copy_from_slice(&1281u32.to_le_bytes());
    odd[24..28].copy_from_slice(&721u32.to_le_bytes());
    let expect_odd = (161u64 * 91 * 256).div_ceil(65536) * 65536;
    assert_eq!(phoenix_v11_shape(&odd), Some((expect_odd, 65536)));
    // Mip chain (rerun #24 shape): fmt26 1280x720, 5 mips, per-level tiles.
    {
        let mut chain = d;
        chain[32..36].copy_from_slice(&26u32.to_le_bytes());
        chain[30..32].copy_from_slice(&5u16.to_le_bytes());
        let per_level = [160u64 * 90, 80 * 45, 40 * 23, 20 * 12, 10 * 6];
        let expect = (per_level.iter().sum::<u64>() * 256).div_ceil(65536) * 65536;
        assert_eq!(phoenix_v11_shape(&chain), Some((expect, 65536)));
    }
    // Cross-check against the differential-tested xenora-texture tile model
    // (SW_256B_S shares the 256-byte tile geometry): the loader sizing must
    // equal the crate's tiled byte length padded to the 64 KiB model.
    use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
    for (w, h, fmt, bpp) in [
        (1280u64, 720u64, 42u32, 4u32),
        (1279, 719, 42, 4),
        (256, 256, 61, 1),
        (255, 129, 56, 2),
        (640, 480, 10, 8),
        (333, 77, 1, 16),
        (1, 1, 42, 4),
        (17, 9, 48, 2),
    ] {
        let mut x = d;
        x[16..20].copy_from_slice(&(w as u32).to_le_bytes());
        x[24..28].copy_from_slice(&(h as u32).to_le_bytes());
        x[32..36].copy_from_slice(&fmt.to_le_bytes());
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: w as usize,
            height: h as usize,
            element: ElementLayout::from_bytes(bpp as usize).unwrap(),
            swizzle: SwizzleMode::Micro256BS,
            pipe_bank_xor: 0,
        })
        .unwrap();
        let expect = (layout.tiled_byte_len() as u64).div_ceil(65536) * 65536;
        assert_eq!(
            phoenix_v11_shape(&x),
            Some((expect, 65536)),
            "w={w} h={h} fmt={fmt}"
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v36_7_observed_a8_allocation() {
    let mut d = [0u8; 72];
    for (o, v) in [
        (0, 3u32),
        (16, 3840),
        (24, 2160),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (48, 0x00300001),
        (64, 1),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(phoenix_v367_a8_allocation(&d, true), Some((8323072, 65536)));
    assert_eq!(phoenix_v367_a8_allocation(&d, false), None);
    // The shared sizing path must calculate the same result independently.
    let raw: &[u8; 56] = d[..56].try_into().unwrap();
    assert_eq!(phoenix_v11_shape(raw), Some((8323072, 65536)));
    for (offset, value) in [
        (32, 189u32),
        (32, 190),
        (36, 4),
        (48, 1),
        (56, 1),
        (60, 1),
        (64, 2),
        (24, 0),
    ] {
        let mut bad = d;
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(phoenix_v367_a8_allocation(&bad, true), None);
    }
    // Use the dimensions, not a constant derived from the log.
    d[16..20].copy_from_slice(&256u32.to_le_bytes());
    d[24..28].copy_from_slice(&128u32.to_le_bytes());
    assert_eq!(phoenix_v367_a8_allocation(&d, true), Some((65536, 65536)));
}

#[test]
fn phoenix_v11_layout_0x100_linear_a8_shape() {
    // Observed sustained-run reject: fmt65 2048x2048, layout word 0x100,
    // flags word 0x300000. Mode 0 (linear) sizes like the standard model:
    // 2048*2048*1bpp padded to the 64 KiB allocation alignment.
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (32, 65),
        (36, 1),
        (44, 0x100),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(phoenix_v11_shape(&d), Some((4194304, 65536)));
}

fn phoenix_v11_allocation_info2(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let (device, out) = {
        let o = objects.lock().map_err(|_| FAULT)?;
        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx),
            _ => return Err(FAULT),
        }
    };
    if out == 0 || !matches!(a.r8, 0 | 1) || !(1..=64).contains(&a.r9) {
        return Err(FAULT);
    }
    let descs = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let infos = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let count = a.r9;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!(
            "[PHOENIX-V52-ALLOC2-ENTRY] out={out:#x} device={device:#x} visible={:#x} count={count} descs={descs:#x} infos={infos:#x}",
            a.r8
        );
    }
    if descs == 0 {
        return Err(FAULT);
    }
    let disjoint = |p: u64, n: u64, q: u64, k: u64| match (p.checked_add(n), q.checked_add(k)) {
        (Some(x), Some(y)) => x <= q || y <= p,
        _ => false,
    };
    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)? as u64;
    if !disjoint(out, 16, descs, count * 72)
        || !disjoint(out, 16, device, object_size)
        || (infos != 0
            && (!disjoint(infos, count * 24, descs, count * 72)
                || !disjoint(infos, count * 24, out, 16)
                || !disjoint(infos, count * 24, device, object_size)))
    {
        return Err(FAULT);
    }
    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;
    if infos != 0 {
        m.check_write(infos, (count * 24) as usize)
            .map_err(ExitReason::MemoryFault)?;
    }
    // Snapshot and validate every input before publishing either output.
    let mut total = 0u64;
    let mut alignment = 0u64;
    let mut records = Vec::new();
    for i in 0..count {
        let mut desc = [0u8; 72];
        m.read_bytes(descs.checked_add(i * 72).ok_or(FAULT)?, &mut desc)
            .map_err(ExitReason::MemoryFault)?;
        let raw: &[u8; 56] = desc[..56].try_into().map_err(|_| FAULT)?;
        // DESC1's sampler-feedback mip region is not covered yet.
        // PHOENIX_FIRST_LIGHT_V12: ordinary multisample resources cannot be
        // feedback maps. An opaque final extension word is not allocation data
        // in this bounded case. Keep rejecting unsupported feedback regions.
        let ordinary_msaa = read32(raw, 0) == 3
            && matches!(read32(raw, 36), 2 | 4 | 8)
            && !matches!(read32(raw, 32), 189 | 190)
            && desc[56..64].iter().all(|b| *b == 0);
        let shape = if desc[56..68].iter().all(|b| *b == 0) || ordinary_msaa {
            if ordinary_msaa && desc[64..68].iter().any(|b| *b != 0) {
                eprintln!(
                    "[PHOENIX-V12-ALLOC2] ordinary MSAA opaque extension={:02x?}",
                    &desc[64..68]
                );
            }
            phoenix_v11_shape(raw)
        } else {
            // PHOENIX_V70_ALLOC2_EXT: a nonzero DESC1 extension word does not
            // by itself change the standard allocation size. Try the narrow
            // observed A8 pattern first, then the standard shape model for
            // ordinary formats. Sampler-feedback formats (189/190) stay
            // rejected: their mip-region sizing is not modeled here.
            // Word 56 set remains a rejection (existing contract); words at
            // 60/64 in the observed guest desc (0x01000000 / 1) do not by
            // themselves change standard allocation sizing.
            let word60_only = desc[56..60].iter().all(|b| *b == 0);
            let admitted = phoenix_v367_a8_allocation(
                &desc,
                std::env::var_os("XENORA_PHOENIX_V36_7_ALLOC2").is_some_and(|v| v == "1"),
            )
            .or_else(|| {
                if !word60_only || matches!(read32(raw, 32), 189 | 190) {
                    None
                } else {
                    phoenix_v11_shape(raw)
                }
            });
            if let Some((size, align)) = admitted {
                eprintln!(
                    "[PHOENIX-V37.0-ALLOC2-RT] index={i} size={size} alignment={align} opaque extension=1; allocation metadata only"
                );
            }
            admitted
        };
        let Some((size, align)) = shape else {
            let mut fail = [0u8; 16];
            fail[..8].copy_from_slice(&u64::MAX.to_le_bytes());
            m.write_bytes(out, &fail).map_err(ExitReason::MemoryFault)?;
            eprintln!(
                "[PHOENIX-V11-ALLOC2] rejected index={i} dim={} fmt={} samples={} layout={} flags={:#x} size={}x{} mips={} depth={} align={} tail={:02x?}",
                read32(raw, 0),
                read32(raw, 32),
                read32(raw, 36),
                read32(raw, 44),
                read32(raw, 48),
                read32(raw, 16),
                read32(raw, 24),
                read16(raw, 30),
                read16(raw, 28),
                read64(raw, 8),
                &desc[56..68]
            );
            return Ok(out);
        };
        if align == 0 || !align.is_power_of_two() {
            return Err(FAULT);
        }
        let offset = total.checked_add(align - 1).ok_or(FAULT)? & !(align - 1);
        total = offset.checked_add(size).ok_or(FAULT)?;
        alignment = alignment.max(align);
        records.extend_from_slice(&offset.to_le_bytes());
        records.extend_from_slice(&align.to_le_bytes());
        records.extend_from_slice(&size.to_le_bytes());
        eprintln!(
            "[PHOENIX-V11-ALLOC2] index={i} dim={} fmt={} samples={} offset={offset:#x} size={size:#x} alignment={align:#x}",
            read32(raw, 0),
            read32(raw, 32),
            read32(raw, 36)
        );
    }
    let mut aggregate = [0u8; 16];
    aggregate[..8].copy_from_slice(&total.to_le_bytes());
    aggregate[8..].copy_from_slice(&alignment.to_le_bytes());
    if infos != 0 {
        m.write_bytes(infos, &records)
            .map_err(ExitReason::MemoryFault)?;
    }
    m.write_bytes(out, &aggregate)
        .map_err(ExitReason::MemoryFault)?;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!("[PHOENIX-V52-ALLOC2-EXIT] total={total:#x} alignment={alignment:#x}");
    }
    Ok(out)
}

fn device_get_custom_heap_properties(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXVII: support the existing this-first fixture ABI and the observed
    // hidden-return-buffer-first ABI. Never select an unregistered device.
    let (device, out, layout) = {
        let o = objects.lock().unwrap();
        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx, "this-first"),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx, "sret-first"),
            _ => return Err(FAULT),
        }
    };
    // Only one node is advertised by this compatibility device.
    if out == 0 || !matches!(a.r8, 0 | 1) {
        return Err(FAULT);
    }
    let end = out.checked_add(20).ok_or(FAULT)?;
    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)?;
    let object_end = device.checked_add(object_size as u64).ok_or(FAULT)?;
    if out < object_end && device < end {
        return Err(FAULT);
    }
    // The existing ARCHITECTURE feature reports cache-coherent UMA.
    // All supported custom heap descriptions use L0; type is CUSTOM (4).
    let cpu_page: u32 = match a.r9 {
        1 => 1,     // DEFAULT: NOT_AVAILABLE
        2 | 3 => 3, // UPLOAD/READBACK: WRITE_BACK
        _ => return Err(FAULT),
    };
    let words = [4u32, cpu_page, 1, 1, 1];
    let mut props = [0u8; 20];
    for (i, word) in words.iter().enumerate() {
        props[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    m.check_write(out, props.len())
        .map_err(ExitReason::MemoryFault)?;
    m.write_bytes(out, &props)
        .map_err(ExitReason::MemoryFault)?;
    if std::env::var_os("XENORA_CXVII_HEAP_TRACE").is_some() {
        eprintln!(
            "[phoenix-cxvii] GetCustomHeapProperties layout={layout} device={device:#x} out={out:#x} node={} heap={} props={words:?}",
            a.r8, a.r9
        );
    }
    Ok(out)
}

fn device_get_copyable_footprints(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !objects
        .lock()
        .unwrap()
        .0
        .get(&a.rcx)
        .is_some_and(|x| x.kind == Kind::Device)
    {
        return Err(FAULT);
    }
    if a.rdx == 0 {
        return Ok(0);
    }
    let mut desc = [0u8; 56];
    m.read_bytes(a.rdx, &mut desc)
        .map_err(ExitReason::MemoryFault)?;
    let dim = read32(&desc, 0);
    let base_w = read64(&desc, 16).max(1);
    let base_h = read32(&desc, 24).max(1);
    let base_depth = read16(&desc, 28).max(1);
    let fmt = read32(&desc, 32);
    let first = a.r8 as u32;
    let count = (a.r9 as u32).min(32);
    let base_offset = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let p_layouts = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let p_num_rows = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let p_row_size = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    let p_total = a.get(8, m).map_err(ExitReason::MemoryFault)?;

    let mut cur_offset = base_offset;
    let mut total_bytes = 0u64;
    for idx in 0..count {
        let sub = first + idx;
        let (w, h, d, rows, row_bytes, pitch) = if dim == 1 {
            let row_bytes = base_w;
            let pitch = ((row_bytes + 255) / 256 * 256).min(u64::from(u32::MAX)) as u32;
            (
                base_w.min(u64::from(u32::MAX)) as u32,
                1u32,
                1u32,
                1u32,
                row_bytes,
                pitch,
            )
        } else {
            let shift = sub.min(30);
            let w = ((base_w >> shift).max(1)).min(u64::from(u32::MAX)) as u32;
            let h = (base_h >> shift).max(1);
            let d = u32::from(base_depth);
            let (rows, row_bytes) = if fmt == 71 {
                // BC1: 4x4 blocks, 8 bytes/block
                (h.div_ceil(4), u64::from(w.div_ceil(4)) * 8)
            } else {
                (h, u64::from(w) * 4)
            };
            let pitch = ((row_bytes + 255) / 256 * 256).min(u64::from(u32::MAX)) as u32;
            (w, h, d, rows, row_bytes, pitch)
        };
        let aligned_offset = cur_offset.div_ceil(512) * 512;
        if p_layouts != 0 {
            let mut layout = [0u8; 32];
            layout[0..8].copy_from_slice(&aligned_offset.to_le_bytes());
            layout[8..12].copy_from_slice(&fmt.to_le_bytes());
            layout[12..16].copy_from_slice(&w.to_le_bytes());
            layout[16..20].copy_from_slice(&h.to_le_bytes());
            layout[20..24].copy_from_slice(&d.to_le_bytes());
            layout[24..28].copy_from_slice(&pitch.to_le_bytes());
            m.write_bytes(p_layouts + u64::from(idx) * 32, &layout)
                .map_err(ExitReason::MemoryFault)?;
        }
        if p_num_rows != 0 {
            m.write_u32(p_num_rows + u64::from(idx) * 4, rows)
                .map_err(ExitReason::MemoryFault)?;
        }
        if p_row_size != 0 {
            m.write_u64(p_row_size + u64::from(idx) * 8, row_bytes)
                .map_err(ExitReason::MemoryFault)?;
        }
        let sub_bytes = u64::from(pitch) * u64::from(rows.saturating_sub(1)) * u64::from(d)
            + u64::from(pitch) * u64::from(d.saturating_sub(1))
            + row_bytes;
        total_bytes = aligned_offset
            .saturating_sub(base_offset)
            .saturating_add(sub_bytes);
        cur_offset = aligned_offset.saturating_add(sub_bytes);
    }
    if p_total != 0 {
        m.write_u64(p_total, total_bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

fn queue_get_desc(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let (queue, out, obj) = match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
        (Some(x), None) if x.kind == Kind::Queue => (a.rcx, a.rdx, x),
        (None, Some(x)) if x.kind == Kind::Queue => (a.rdx, a.rcx, x),
        _ => return Err(FAULT),
    };
    let end = out.checked_add(16).ok_or(FAULT)?;
    let size = m.heap_allocation_size(PROCESS_HEAP, queue).ok_or(FAULT)?;
    if out == 0 || (out < queue.checked_add(size as u64).ok_or(FAULT)? && queue < end) {
        return Err(FAULT);
    }
    // Existing QueueX path stores no descriptor; retain its old default.
    let raw = obj.cxviii_queue_desc.unwrap_or([0u8; 16]);
    let _ = state;
    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;
    m.write_bytes(out, &raw).map_err(ExitReason::MemoryFault)?;
    Ok(out)
}

fn resource_get_desc(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Resource) else {
        return Err(FAULT);
    };
    let info = obj.resource.as_ref().ok_or(FAULT)?;
    let out = a.rdx;
    if out == 0 {
        return Err(FAULT);
    }
    m.check_write(out, 56).map_err(ExitReason::MemoryFault)?;
    if let Some(raw) = obj.cxxviii_placed_desc.as_ref() {
        m.write_bytes(out, &raw[..56])
            .map_err(ExitReason::MemoryFault)?;
        return Ok(out);
    }
    let mut raw = [0u8; 56];
    let dim = match info.dimension {
        ResourceDimension::Buffer => 1u32,
        ResourceDimension::Texture2D => 3u32,
        _ => 0u32,
    };
    let width = if info.width != 0 {
        info.width
    } else {
        info.bytes as u64
    };
    let height = info.height.max(1);
    raw[0..4].copy_from_slice(&dim.to_le_bytes());
    raw[16..24].copy_from_slice(&width.to_le_bytes());
    raw[24..28].copy_from_slice(&height.to_le_bytes());
    raw[28..30].copy_from_slice(&1u16.to_le_bytes());
    raw[30..32].copy_from_slice(&info.mip_levels.max(1).to_le_bytes());
    raw[32..36].copy_from_slice(&info.format.to_le_bytes());
    raw[36..40].copy_from_slice(&1u32.to_le_bytes());
    raw[44..48].copy_from_slice(&u32::from(dim == 1).to_le_bytes());
    raw[48..52].copy_from_slice(&info.flags.to_le_bytes());
    m.write_bytes(out, &raw).map_err(ExitReason::MemoryFault)?;
    Ok(out)
}

fn create_queue_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtable: &[u64],
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if args.rdx == 0 || args.r9 == 0 {
        return Ok(INVALID);
    }
    memory
        .check_write(args.r9, 8)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(args.r9, 0)
        .map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(memory, args.r8)? else {
        return Ok(INVALID);
    };
    if iid != QUEUE && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let ty = match memory.read_u32(args.rdx).map_err(ExitReason::MemoryFault)? {
        0 => CommandListType::Direct,
        2 => CommandListType::Compute,
        3 => CommandListType::Copy,
        _ => return Ok(UNSUPPORTED),
    };
    let mut objects = objects.lock().unwrap();
    let Some(owner) = objects.0.get(&args.rcx) else {
        return Ok(INVALID);
    };
    if owner.kind != Kind::Device {
        return Ok(INVALID);
    }
    let mut graphics = state.graphics.lock().unwrap();
    let handle = graphics
        .create_command_queue(owner.handle, ty)
        .map_err(|_| FAULT)?;
    let Some(at) = allocate(
        memory,
        &mut objects,
        Kind::Queue,
        handle,
        Some(args.rcx),
        vtable,
    )?
    else {
        graphics.destroy_command_queue(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

/// Allocate an Xbox-extended `ID3D12Device` COM object sharing `d3d12_device`'s
/// `Objects` registry and vtable (including `CreateCommandQueueX` and frame pacing slots).
pub(super) fn create_xbox_device_object(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    memory: &mut GuestMemory,
    iid: &[u8; 16],
    out_ptr: u64,
) -> Result<u64, ExitReason> {
    if !is_device_iid(iid) && *iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let mut o = objects.lock().unwrap();
    let vtable = o.3.clone();
    if vtable.is_empty() {
        return Ok(UNSUPPORTED);
    }
    let mut g = state.graphics.lock().unwrap();
    let handle = g.create_device().map_err(|_| FAULT)?;
    // 0x58-byte Xbox Device header (vtable at 0x00, out_of_line[0]=1 at 0x18) followed by vtable.
    let total_bytes = 0x58 + vtable.len() * 8;
    let Ok(at) = memory.map_com_object_allocation(total_bytes) else {
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Ok(OUT_OF_MEMORY);
    };
    let write = (|| {
        memory
            .write_bytes(at, &[0u8; 0x58])
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(at, at + 0x58)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(at + 0x18, 1)
            .map_err(ExitReason::MemoryFault)?;
        for (i, entry) in vtable.iter().enumerate() {
            memory
                .write_u64(at + 0x58 + i as u64 * 8, *entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok::<_, ExitReason>(())
    })();
    if let Err(err) = write {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Err(err);
    }
    o.0.insert(
        at,
        Object {
            kind: Kind::Device,
            references: 1,
            handle,
            parent: None,
            resource: None,
            rtv: None,
            descriptor_backing: None,
            fence_completed_cell: None,
            dxil_pipeline: None,
            dxil_mode: false,
            cxviii_queue_desc: None,
            cxx_list_desc: None,
            cxxviii_placed_desc: None,
            clxxi_query_heap: None,
            clxxix_signature: None,
            clxxxvi_page_pools: ClxxxviPagePools::default(),
            clxvi_backing: None,
            phoenix_v28_callback: None,
            dxgi: None,
        },
    );
    if let Err(err) = memory.write_u64(out_ptr, at) {
        o.0.remove(&at);
        memory.release_heap_allocation(PROCESS_HEAP, at);
        g.destroy_device(handle).map_err(|_| FAULT)?;
        return Err(ExitReason::MemoryFault(err));
    }
    Ok(0)
}

/// Slot 86: the console `CreatePipelineState` variant that takes a
/// `{SIZE_T Size; const void *pPipelineStateSubobjectStream;}` descriptor.
///
/// The stream is parsed structurally, its VS and PS containers are ingested by
/// the bounded console-shader frontend, and the fixed-function state plus input
/// layout are validated before any graphics object is created. A pipeline
/// handle is returned only after a native program was translated into an
/// executable Metal pipeline. A container that carries no native program, or a
/// state the bounded backend cannot execute, is rejected with a trace line that
/// names the rejected input instead of allocating a dummy pipeline.

// PHOENIX_COMPUTE_BATCH_V8: slot 62 is the six-argument extended compute
// creator, not the four-argument graphics stream method. Parse only the
// common compute descriptor prefix and never allocate an unusable PSO.
fn phoenix_v8_compute_pso(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    extended: bool,
) -> Result<u64, ExitReason> {
    const POINTER: u64 = 0x8000_4003;
    const NOTIMPL: u64 = 0x8000_4001;
    let (iid, out, extensions, extension_ptr) = if extended {
        let Ok(iid) = a.get(4, m) else {
            return Ok(POINTER);
        };
        let Ok(out) = a.get(5, m) else {
            return Ok(POINTER);
        };
        (iid, out, a.r8 as u32, a.r9)
    } else {
        (a.r8, a.r9, 0, 0)
    };
    if !objects
        .lock()
        .map_err(|_| FAULT)?
        .0
        .get(&a.rcx)
        .is_some_and(|o| o.kind == Kind::Device)
    {
        return Ok(INVALID);
    }
    if out == 0 || m.check_write(out, 8).is_err() {
        return Ok(POINTER);
    }
    let disjoint = |p: u64, n: u64, q: u64, k: u64| match (p.checked_add(n), q.checked_add(k)) {
        (Some(x), Some(y)) => x <= q || y <= p,
        _ => false,
    };
    if !disjoint(out, 8, a.rcx, 8)
        || (a.rdx != 0 && !disjoint(out, 8, a.rdx, 24))
        || (iid != 0 && !disjoint(out, 8, iid, 16))
    {
        return Ok(INVALID);
    }
    // Snapshot prefix/IID before clearing output; also reject overlap with
    // shader input bytes (never modify the caller's shader container).
    let mut desc = [0u8; 24];
    let desc_ok = a.rdx != 0 && m.read_bytes(a.rdx, &mut desc).is_ok();
    let read = |i: usize| u64::from_le_bytes(desc[i..i + 8].try_into().unwrap());
    let (root, code, size) = (read(0), read(8), read(16));
    if desc_ok
        && size != 0
        && (!disjoint(out, 8, code, size) || (root != 0 && !disjoint(out, 8, root, 8)))
    {
        return Ok(INVALID);
    }
    let iid_ok = matches!(read_iid(m,iid),Ok(Some(v)) if v==DXIL_PIPELINE);
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if !iid_ok {
        return Ok(NO_INTERFACE);
    }
    if !desc_ok || code == 0 || size == 0 || size > crate::cci::MAX_CONTAINER_BYTES as u64 {
        return Ok(INVALID);
    }
    if root != 0
        && !objects
            .lock()
            .map_err(|_| FAULT)?
            .0
            .get(&root)
            .is_some_and(|o| {
                matches!(o.kind, Kind::RootSignature | Kind::EmptyRoot) && o.parent == Some(a.rcx)
            })
    {
        return Ok(INVALID);
    }
    if extensions > 64 || (extensions != 0 && extension_ptr == 0) {
        return Ok(INVALID);
    }
    let mut bytes = vec![0u8; size as usize];
    if m.read_bytes(code, &mut bytes).is_err() {
        return Ok(INVALID);
    }
    if crate::cci::DxbcContainer::parse(&bytes).is_err() {
        return Ok(INVALID);
    }
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!(
            "[PHOENIX-V8-COMPUTE] slot={} root={root:#x} code_bytes={size} extensions={extensions} out=null hr=0x80004001",
            if extended { 62 } else { 11 }
        );
        for l in crate::cci::structure_lines(&bytes) {
            eprintln!("[PHOENIX-V8-COMPUTE] {l}");
        }
        crate::cci::phoenix_v8_probe_native(&bytes, crate::cci::ShaderStage::Compute, true);
    }

    // V37.3: classify real compute resource requirements before the existing
    // E_NOTIMPL return. No compute handle is created until dispatch is wired.
    if std::env::var_os("XENORA_PHOENIX_V37_3_RESOURCE_TRACE").is_some_and(|v| v == "1") {
        match crate::cci::phoenix_v3_extract_numeric_programs(
            &bytes,
            crate::cci::ShaderStage::Compute,
        ) {
            Ok(programs) => {
                for p in programs {
                    eprintln!(
                        "[PHOENIX-V37.3-COMPUTE-PLAN] stage={} wave32={} plan={:?}",
                        p.record.slot,
                        p.record.wave32,
                        p.record.phoenix_v373_resource_plan()
                    );
                }
            }
            Err(e) => eprintln!("[PHOENIX-V37.3-COMPUTE-PLAN] extraction rejected: {e}"),
        }
    }
    // Correct failure contract until compute ABI, kernel resources and
    // command-list Dispatch are implemented together. No phantom handles.
    Ok(NOTIMPL)
}

fn slot86_create_pipeline_state(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let trace = std::env::var_os("XENORA_SLOT86_TRACE").is_some();
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    } else {
        // The pipeline handle has nowhere to go; refuse before compiling.
        if trace {
            eprintln!("[SLOT86] descriptor validation rejected: null output pointer");
        }
        return Ok(INVALID);
    }
    if read_iid(m, a.r8)? != Some(DXIL_PIPELINE) {
        if trace {
            eprintln!("[SLOT86] IID rejection: requested interface is not the pipeline-state IID");
        }
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 {
        if trace {
            eprintln!("[SLOT86] descriptor validation rejected: null stream descriptor");
        }
        return Ok(INVALID);
    }
    let size = m.read_u64(a.rdx).map_err(ExitReason::MemoryFault)? as usize;
    let stream_at = m
        .read_u64(a.rdx.checked_add(8).ok_or(FAULT)?)
        .map_err(ExitReason::MemoryFault)?;
    if !(16..=crate::pipeline_stream::MAX_PIPELINE_STREAM_BYTES).contains(&size)
        || !size.is_multiple_of(8)
        || stream_at == 0
        || !m.can_read(stream_at, size)
    {
        if trace {
            eprintln!(
                "[SLOT86] descriptor validation rejected: size={size} stream={stream_at:#x} (size, alignment, pointer or readability)"
            );
        }
        return Ok(INVALID);
    }
    if a.r9 != 0 {
        let out_end = a.r9.checked_add(8).ok_or(FAULT)?;
        let stream_end = stream_at.checked_add(size as u64).ok_or(FAULT)?;
        if a.r9 < stream_end && stream_at < out_end {
            if trace {
                eprintln!(
                    "[SLOT86] descriptor validation rejected: output pointer overlaps pipeline stream"
                );
            }
            return Ok(INVALID);
        }
    }
    let mut raw = vec![0u8; size];
    m.read_bytes(stream_at, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let parsed = match crate::pipeline_stream::PipelineStream::parse(&raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] pipeline stream rejected: {error}");
            }
            return Ok(INVALID);
        }
    };

    let mut shaders = Vec::new();
    for (slot, expected) in [
        (
            crate::pipeline_stream::ShaderStageSlot::Vertex,
            crate::cci::ShaderStage::Vertex,
        ),
        (
            crate::pipeline_stream::ShaderStageSlot::Pixel,
            crate::cci::ShaderStage::Pixel,
        ),
    ] {
        let Some(bytecode) = parsed.shader(slot) else {
            if trace {
                eprintln!("[SLOT86] pipeline stream has no {} shader", expected.name());
            }
            return Ok(INVALID);
        };
        if bytecode.pointer == 0 || !(16..=1024 * 1024).contains(&bytecode.length) {
            if trace {
                eprintln!(
                    "[SLOT86] {} shader descriptor pointer={:#x} length={} is out of range",
                    expected.name(),
                    bytecode.pointer,
                    bytecode.length
                );
            }
            return Ok(INVALID);
        }
        let mut blob = vec![0u8; bytecode.length as usize];
        m.read_bytes(bytecode.pointer, &mut blob)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push((expected, blob));
    }

    let mut console = Vec::new();
    let mut rejected = false;
    let mut numeric = Vec::new();
    for (expected, blob) in &shaders {
        match crate::cci::ConsoleShader::parse(blob, *expected) {
            Ok(parsed) => {
                if trace {
                    eprintln!(
                        "[SLOT86] ingested {} container model={}.{} tags={:?} native={}",
                        expected.name(),
                        parsed.shader_model_major(),
                        parsed.shader_model_minor(),
                        parsed.entry_tags,
                        parsed.native.len()
                    );
                }
                console.push(parsed);
            }
            Err(error) => {
                // PHOENIX_V42_SLOT86_RESOURCE: failure of the authored parser
                // is not a container rejection if numeric ingestion succeeds.
                match crate::cci::phoenix_v3_extract_numeric_programs(blob, *expected) {
                    Ok(mut programs) if programs.len() == 1 => {
                        let mut program = programs.pop().unwrap();
                        // PHOENIX_V70_SLOT86_CAPTURE: record the numeric program
                        // exactly as the compiler will see it (pre-relocation,
                        // pre-fetch-link), deduplicated by content hash.
                        crate::cci::phoenix_v70_capture_slot86(
                            &program.code,
                            program.record.slot,
                            &program.record,
                        );
                        // Admit the numeric container for pair-wise V36 validation only.
                        // A handle is not allocated until actual native PSO preparation succeeds.
                        if !program.record.wave32
                            && std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS")
                                .is_some_and(|v| v == "1")
                            && matches!(program.record.slot, "VS" | "PS")
                        {
                            if trace {
                                eprintln!(
                                    "[PHOENIX-V42-NUMERIC] stage={} wave32={} code_bytes={} roots={} used={} candidate=V36; PSO not yet compiled",
                                    expected.name(),
                                    program.record.wave32,
                                    program.code.len(),
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                            numeric.push(program);
                            continue;
                        }
                        if program.record.roots.iter().all(|r| r.kind == 1)
                            && program.record.used.iter().all(|u| u.root_kind == 1)
                        {
                            match xenora_shader::phoenix_v33b_graphics_code(
                                &program.code,
                                program.record.wave32,
                            ) {
                                Ok(code) => {
                                    let len = code.len();
                                    program.code.truncate(len);
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO] stage={} wave32={} admitted bounded graphics code bytes={len}; pipeline not yet compiled",
                                            expected.name(),
                                            program.record.wave32
                                        );
                                    }
                                    numeric.push(program);
                                    continue;
                                }
                                Err(reason) => {
                                    if trace {
                                        eprintln!(
                                            "[PHOENIX-V33B-PSO-REJECT] stage={} {reason}",
                                            expected.name()
                                        );
                                    }
                                }
                            }
                        }
                        if trace {
                            eprintln!(
                                "[PHOENIX-V18-PSO] stage={} decoded but native root/Wave64 ABI not yet executable",
                                expected.name()
                            );
                        }
                    }
                    _ => {}
                }
                rejected = true;
                if trace {
                    eprintln!(
                        "[SLOT86] {} container not admitted ({} bytes); authored parser: {error}",
                        expected.name(),
                        blob.len()
                    );
                    for line in crate::cci::structure_lines(blob) {
                        eprintln!("[SLOT86]   {} container structure: {line}", expected.name());
                    }
                    crate::cci::phoenix_v8_probe_native(blob, *expected, false);
                    match crate::cci::phoenix_v3_extract_numeric_programs(blob, *expected) {
                        Ok(programs) => {
                            for program in programs {
                                eprintln!(
                                    "[PHOENIX-V3-NATIVE] stage={} slot={} code_bytes={} wave32={} roots={} resources={} execution=unsupported",
                                    expected.name(),
                                    program.record.slot,
                                    program.code.len(),
                                    program.record.wave32,
                                    program.record.root_count,
                                    program.record.resource_count
                                );
                            }
                        }
                        Err(reason) => eprintln!(
                            "[PHOENIX-V3-NATIVE] stage={} rejected: {reason}",
                            expected.name()
                        ),
                    }
                }
            }
        }
    }
    if rejected {
        return Ok(UNSUPPORTED);
    }
    // Authored and numeric inputs must not silently mix different ABIs.
    let (vertex_code, pixel_code) = if numeric.len() == 2 && console.is_empty() {
        (numeric[0].code.as_slice(), numeric[1].code.as_slice())
    } else if console.len() == 2 && numeric.is_empty() {
        let (Some(v), Some(p)) = (
            console[0].code(crate::cci::ShaderStage::Vertex),
            console[1].code(crate::cci::ShaderStage::Pixel),
        ) else {
            return Ok(UNSUPPORTED);
        };
        (v, p)
    } else {
        return Ok(UNSUPPORTED);
    };

    let mut elements = Vec::new();
    match parsed.input_layout() {
        Ok(layout) => {
            if layout.count > 0 {
                let mut bytes = vec![0u8; layout.count as usize * 32];
                m.read_bytes(layout.pointer, &mut bytes)
                    .map_err(ExitReason::MemoryFault)?;
                for element in bytes.chunks_exact(32) {
                    let array: [u8; 32] = element.try_into().map_err(|_| FAULT)?;
                    match crate::graphics_pipeline::InputElement::parse(&array) {
                        Ok(element) => elements.push(element),
                        Err(error) => {
                            if trace {
                                eprintln!("[SLOT86] input element rejected: {error}");
                            }
                            return Ok(INVALID);
                        }
                    }
                }
            }
        }
        Err(error) => {
            if trace {
                eprintln!("[SLOT86] input layout rejected: {error}");
            }
            return Ok(INVALID);
        }
    }
    let mut user_sgprs = None;
    for shader in &console {
        if let Some(metadata) = shader.metadata {
            if metadata.architecture != 0x0000_1030 {
                if trace {
                    eprintln!(
                        "[SLOT86] native program names architecture {:#x}, not gfx1030",
                        metadata.architecture
                    );
                }
                return Ok(UNSUPPORTED);
            }
            if user_sgprs.is_some_and(|count| count != metadata.user_sgpr_count) {
                if trace {
                    eprintln!("[SLOT86] stages disagree on the user SGPR count");
                }
                return Ok(INVALID);
            }
            user_sgprs = Some(metadata.user_sgpr_count);
        }
    }
    let mut root_has_srv_sampler = false;
    let mut v36_root_signature = None;
    match parsed.root_signature() {
        None | Some(0) => {}
        Some(pointer) => {
            let root_handle = objects
                .lock()
                .map_err(|_| FAULT)?
                .0
                .get(&pointer)
                .filter(|object| {
                    matches!(object.kind, Kind::RootSignature | Kind::EmptyRoot)
                        && object.parent == Some(a.rcx)
                })
                .map(|object| object.handle);
            let Some(root_handle) = root_handle else {
                if trace {
                    eprintln!(
                        "[SLOT86] root signature {pointer:#x} is not a live object of this device"
                    );
                }
                return Ok(INVALID);
            };
            v36_root_signature = Some(root_handle);
            root_has_srv_sampler = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .root_signature_has_srv_and_sampler(root_handle);
        }
    }
    let v36_pair = numeric.len() == 2 && numeric.iter().all(|p| !p.record.wave32);
    let texture_bindings = if !v36_pair && root_has_srv_sampler && user_sgprs.unwrap_or(0) == 0 {
        vec![xenora_shader::TextureBinding {
            resource: 0,
            sampler: 8,
            texture: 0,
            sampler_index: 0,
        }]
    } else {
        Vec::new()
    };
    let mut spec = match crate::graphics_pipeline::PipelineSpec::derive_with_textures_v366(
        &parsed,
        crate::cci::ShaderStage::Vertex,
        user_sgprs.unwrap_or(0),
        &elements,
        texture_bindings,
        v36_pair && std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1"),
    ) {
        Ok(spec) => spec,
        Err(error) => {
            if trace || std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1") {
                eprintln!("[PHOENIX-V36.7-PSO-ROUTE] v36_pair={v36_pair}");
                eprintln!(
                    "[PHOENIX-V36.6-PSO-CENSUS] rt={:?} depth={:?} samples={:?} blend={:?} rasterizer={:?}",
                    parsed.render_target_formats(),
                    parsed.depth_stencil_format(),
                    parsed.sample_desc(),
                    parsed.blend(),
                    parsed.rasterizer()
                );
                for kind in [
                    crate::pipeline_stream::SubobjectKind::DepthStencil,
                    crate::pipeline_stream::SubobjectKind::DepthStencil1,
                ] {
                    if let Some(raw) = parsed.get(kind) {
                        eprintln!("[PHOENIX-V36.6-DEPTH-STATE] {kind:?} bytes={raw:02x?}");
                    }
                }
                eprintln!("[SLOT86] pipeline state rejected: {error}");
            }
            return Ok(UNSUPPORTED);
        }
    };

    // PHOENIX_V48_VERTEX_FETCH: change only the exact numeric vertex program
    // with a fully checked, explicit fetch contract. Ordinary numeric and
    // authored shaders continue to use their existing paths.
    let mut linked_vertex = None;
    if v36_pair && std::env::var_os("XENORA_PHOENIX_V48_FETCH").is_some_and(|v| v == "1") {
        let result = (|| -> Result<Option<(Vec<u8>, xenora_shader::GraphicsAbi)>, &'static str> {
            let Some(at) = xenora_shader::phoenix_v48_fetch_call(vertex_code)? else {
                return Ok(None);
            };
            let record = &numeric[0].record;
            if record.slot != "VS" || record.wave32 {
                return Err("V48 vertex stage identity");
            }
            // The link pair is clobbered by SWAPPC; no root or descriptor
            // may supply it as a data source in the ordinary graphics ABI.
            let overlaps = |base: u8, words: u32| {
                u32::from(base) < 6 && u32::from(base).saturating_add(words) > 4
            };
            if record.roots.iter().any(|r| overlaps(r.user_data, r.words))
                || record
                    .used
                    .iter()
                    .any(|u| overlaps(u.user_data, u32::from(u.descriptor_words)))
            {
                return Err("V48 fetch link pair overlaps resource metadata");
            }
            let (_, blob) = shaders
                .iter()
                .find(|(stage, _)| *stage == crate::cci::ShaderStage::Vertex)
                .ok_or("V48 vertex container absent")?;
            let fetched = crate::cci::phoenix_v48_fetch_inputs(blob, vertex_code)?;
            let layout = parsed.input_layout().map_err(|_| "V48 input layout")?;
            if layout.count as usize != elements.len() {
                return Err("V48 input layout count");
            }
            let mut names = Vec::new();
            for i in 0..elements.len() {
                let address = layout
                    .pointer
                    .checked_add((i * 32) as u64)
                    .ok_or("V48 input element address")?;
                let name = m
                    .read_u64(address)
                    .map_err(|_| "V48 input semantic pointer")?;
                names.push(phoenix_v48_semantic(m, name)?);
            }
            let abi = phoenix_v48_remap_fetch(&spec.abi, &elements, &names, &fetched)?;
            let code = xenora_shader::phoenix_v48_link_fetch(vertex_code, at, &abi)?;
            if trace {
                eprintln!(
                    "[PHOENIX-V48-FETCH-ABI] call_offset={at:#x} inputs={} attributes={:?} executable_bytes={}",
                    fetched.len(),
                    abi.vertex_attributes,
                    code.len()
                );
            }
            Ok(Some((code, abi)))
        })();
        match result {
            Ok(Some((code, abi))) => {
                spec.abi = abi;
                linked_vertex = Some(code);
            }
            Ok(None) => {}
            Err(reason) => {
                if trace {
                    eprintln!("[PHOENIX-V48-FETCH-REJECT] {reason}");
                    xenora_shader::phoenix_v52_census_report("VS", vertex_code);
                    xenora_shader::phoenix_v52_census_report("PS", pixel_code);
                }
                return Ok(UNSUPPORTED);
            }
        }
    }
    let vertex_code = linked_vertex.as_deref().unwrap_or(vertex_code);

    let mut o = objects.lock().map_err(|_| FAULT)?;
    let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
        if trace {
            eprintln!("[SLOT86] device validation rejected: invalid device object");
        }
        return Ok(INVALID);
    };
    if d.references == u32::MAX {
        if trace {
            eprintln!("[SLOT86] pipeline ownership rejected: device reference count exhausted");
        }
        return Ok(OUT_OF_MEMORY);
    }
    let dev_handle = d.handle;
    let pipeline_handle = {
        let mut g = state.graphics.lock().map_err(|_| FAULT)?;
        let native_result = if numeric.len() == 2 && numeric.iter().any(|p| !p.record.wave32) {
            if !std::env::var_os("XENORA_PHOENIX_V36_GRAPHICS").is_some_and(|v| v == "1")
                || numeric.iter().any(|p| p.record.wave32)
            {
                Err(GraphicsError::Unsupported(
                    "V36 Wave64 graphics not enabled or mixed stage widths",
                ))
            } else if let Some(root) = v36_root_signature {
                match (
                    crate::graphics_pipeline::phoenix_v368_depth_state(&parsed),
                    crate::graphics_pipeline::phoenix_v371_stencil_state(&parsed),
                ) {
                    (Some(depth), Some(stencil)) => g.phoenix_v36_create_graphics_pipeline(
                        dev_handle,
                        vertex_code,
                        pixel_code,
                        &numeric[0].record,
                        &numeric[1].record,
                        root,
                        &spec,
                        depth,
                        stencil,
                    ),
                    _ => Err(GraphicsError::Unsupported(
                        "V46 invalid depth/stencil state",
                    )),
                }
            } else {
                Err(GraphicsError::Unsupported(
                    "V36 direct root signature missing",
                ))
            }
        } else if numeric.len() == 2 && numeric.iter().any(|p| !p.record.roots.is_empty()) {
            g.phoenix_v27_create_direct_pipeline(
                dev_handle,
                vertex_code,
                pixel_code,
                &numeric[0].record,
                &numeric[1].record,
                &spec.abi,
            )
        } else {
            g.create_rdna2_pipeline_from_native(dev_handle, vertex_code, pixel_code, &spec.abi)
        };
        match native_result {
            Ok(handle) => handle,
            Err(error) => {
                if trace {
                    let phase = match &error {
                        GraphicsError::BackendError(message)
                            if message.starts_with("graphics ABI:") =>
                        {
                            "unsupported ABI"
                        }
                        GraphicsError::BackendError(message)
                            if message.starts_with("RDNA2 ABI compile:") =>
                        {
                            "shader compilation"
                        }
                        GraphicsError::BackendError(_) => "native pipeline preparation or backend",
                        GraphicsError::Unsupported(_) => "unsupported pipeline backend",
                        _ => "pipeline creation",
                    };
                    eprintln!("[SLOT86] {phase} rejected: {error}");
                    eprintln!(
                        "[PHOENIX-V37.1-PSO-REJECT] native={error:?} vs_bytes={} ps_bytes={}",
                        vertex_code.len(),
                        pixel_code.len()
                    );
                }
                return Ok(UNSUPPORTED);
            }
        }
    };
    if trace {
        eprintln!(
            "[SLOT86] created pipeline handle={} vs={} ps={} rt={} abi_vb={}",
            pipeline_handle.to_u64(),
            vertex_code.len(),
            pixel_code.len(),
            spec.render_targets.count,
            spec.abi.vertex_buffers.len()
        );
    }
    match allocate(
        m,
        &mut o,
        Kind::Rdna2Pipeline,
        pipeline_handle,
        Some(a.rcx),
        vt,
    ) {
        Ok(Some(pointer)) => {
            m.write_u64(a.r9, pointer)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            if trace {
                eprintln!("[SLOT86] pipeline object allocation rejected: {result:?}");
            }
            let _ = state
                .graphics
                .lock()
                .map_err(|_| FAULT)?
                .destroy_rdna2_pipeline(pipeline_handle);
            match result {
                Err(error) => Err(error),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

fn register_dxil_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "ListDxilPipeline",
        "ListDxilRoot",
        "ListDxilTopology",
        "ListDxilTarget",
        "ListDxilDraw",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            dxil_method(name, &st, &o, a, m)
        });
    }
    for name in [
        "ListCopyTextureRegion",
        "ListCopyResource",
        "ListSetDescriptorHeaps",
        "ListSetRootTable",
        "ListSetRootConstant",
        "ListSetRootConstants",
        "ListSetRootCbv",
        "ListSetRootSrv",
        "ListSetIndexBuffer",
        "ListDrawIndexed",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            list_batch3_method(name, &st, &o, a, m)
        });
    }
    let mut root = vec![unsupported; 8];
    root[..3].copy_from_slice(base);
    root[6] = set_name;
    root[7] = get_device;
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateEmptyRootSignature",
        ServiceStatus::Partial,
        move |a, _, m| new_empty_root(&st, &o, &root, a, m),
    );
    let mut pipeline = vec![unsupported; 9];
    pipeline[..3].copy_from_slice(base);
    pipeline[6] = set_name;
    pipeline[7] = get_device;
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateDxilGraphicsPipeline",
        ServiceStatus::Partial,
        move |a, _, m| new_dxil_pipeline(&st, &o, &pipeline, a, m),
    );
}

fn register_rtv_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "RtvIncrement",
        "HeapGetDesc",
        "RtvCpuStart",
        "HeapGpuStart",
        "HeapCpuStartAbi",
        "HeapGpuStartAbi",
        "CreateCbv",
        "CreateSrv",
        "CreateUav",
        "CreateRtv",
        "CreateDsv",
        "CreateSampler",
        "CopyDescriptors",
        "CopyDescriptorsSimple",
        "ListClearRtv",
        "ListClearDsv",
        "ResourceGpuVa",
        "ListVertexBuffers",
        "ListViewport",
        "ListScissor",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            rtv_method(name, &st, &o, a, m)
        });
    }
    let tr = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let mut vt = vec![unsupported; 11];
    vt[..3].copy_from_slice(base);
    vt[6] = set_name;
    vt[7] = get_device;
    vt[8] = tr(registry, "HeapGetDesc");
    // One handle-return ABI serves every heap of the session. It is chosen on
    // its own and does not follow the input layout of any caller.
    match session_heap_handle_abi() {
        HeapHandleAbi::Register => {
            vt[9] = tr(registry, "HeapCpuStartAbi");
            vt[10] = tr(registry, "HeapGpuStartAbi");
        }
        HeapHandleAbi::OutputPointer => {
            vt[9] = tr(registry, "RtvCpuStart");
            vt[10] = tr(registry, "HeapGpuStart");
        }
    }
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateRtvHeap",
        ServiceStatus::Partial,
        move |a, _, m| new_rtv_heap(&st, &o, &vt, a, m),
    );
}

fn register_resource_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    set_name: u64,
    get_device: u64,
    unsupported: u64,
) {
    for name in [
        "ResourceMap",
        "ResourceUnmap",
        "ResourceGetDesc",
        "ListCopyBuffer",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            match name {
                "ResourceMap" => resource_map(&o, a, m),
                "ResourceUnmap" => resource_unmap(&o, a, m),
                "ResourceGetDesc" => resource_get_desc(&o, a, m),
                _ => list_copy_buffer(&st, &o, a, m),
            }
        });
    }
    let tr = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let mut vt = vec![unsupported; 15];
    vt[..3].copy_from_slice(base);
    vt[6] = set_name;
    vt[7] = get_device;
    vt[8] = tr(registry, "ResourceMap");
    vt[9] = tr(registry, "ResourceUnmap");
    vt[10] = tr(registry, "ResourceGetDesc");
    vt[11] = tr(registry, "ResourceGpuVa");
    objects.lock().unwrap().2 = vt.clone();
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource",
        ServiceStatus::Partial,
        move |a, _, m| new_resource(&st, &o, &vt, a, m),
    );
}

// CLXVI: use the existing guest callback dispatcher for display resources.
// The attribute is an experimental allocation class, not a general Xbox ABI.
const CLXVI_ATTR: u64 = 0x00808000;
const CLXVI_GRAN: u64 = 65536;
fn clxvi_aligned(bytes: usize) -> Option<u64> {
    u64::try_from(bytes)
        .ok()?
        .checked_add(CLXVI_GRAN - 1)
        .map(|n| n & !(CLXVI_GRAN - 1))
        .filter(|n| *n != 0)
}

pub(super) fn clxvi_register_arena(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
) {
    use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
    if std::env::var_os("XENORA_CLXVI_RESOURCE_ARENA").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    assert_eq!(
        std::env::var_os("XENORA_CLXIV_XMEM_HOOKS").as_deref(),
        Some(std::ffi::OsStr::new("1"))
    );
    for name in ["CreateCommittedResource3X", "Release"] {
        assert!(registry.can_attach_phoenix_callback(PRIVATE, name));
    }
    let tramp = registry.dynamic_trampolines();
    let alloc = tramp.expose(
        registry
            .service_index("xmem.dll", "XMemAlloc")
            .expect("XMemAlloc"),
    );
    let free = tramp.expose(
        registry
            .service_index("xmem.dll", "XMemFree")
            .expect("XMemFree"),
    );

    struct Create {
        state: Arc<ServicesState>,
        objects: Arc<Mutex<Objects>>,
        object: u64,
        out: u64,
        bytes: u64,
        free: u64,
        rollback: bool,
    }
    impl CallbackTask for Create {
        fn resume(
            &mut self,
            value: u64,
            _: u64,
            m: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            if self.rollback {
                return Ok(CallbackStep::Return(OUT_OF_MEMORY));
            }
            // Never publish a resource whose allocator returned null, a bad span,
            // an overlapping span, or a non-aligned address.
            let valid = value != 0
                && value % CLXVI_GRAN == 0
                && usize::try_from(self.bytes)
                    .ok()
                    .is_some_and(|n| m.validate_access(value, n, "write").is_ok())
                && value.checked_add(self.bytes).is_some()
                && m.check_write(self.out, 8).is_ok();
            let accepted = if valid {
                let mut o = self.objects.lock().map_err(|_| FAULT)?;
                let end = value + self.bytes;
                let overlaps = (self.out < end && value < self.out.saturating_add(8))
                    || o.0.iter().any(|(&p, x)| {
                        m.heap_allocation_size(PROCESS_HEAP, p)
                            .is_none_or(|n| p < end && value < p.saturating_add(n as u64))
                            || x.clxvi_backing
                                .is_some_and(|(p, n)| p < end && value < p.saturating_add(n))
                    });
                if overlaps {
                    false
                } else if let Some(obj) = o.0.get_mut(&self.object) {
                    let mut g = self.state.graphics.lock().map_err(|_| FAULT)?;
                    if g.clxvi_bind_guest_backing(obj.handle, value).is_ok() {
                        obj.clxvi_backing = Some((value, self.bytes));
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if accepted {
                m.write_u64(self.out, self.object)
                    .map_err(ExitReason::MemoryFault)?;
                eprintln!(
                    "[CLXVI] display resource={:#x} guest_backing={value:#x} bytes={:#x} attr={CLXVI_ATTR:#x}",
                    self.object, self.bytes
                );
                return Ok(CallbackStep::Return(0));
            }
            eprintln!(
                "[CLXVI] allocator returned unusable backing={value:#x} size={:#x}",
                self.bytes
            );
            release(&self.objects, &self.state, m, self.object)?;
            if value == 0 {
                return Ok(CallbackStep::Return(OUT_OF_MEMORY));
            }
            self.rollback = true;
            Ok(CallbackStep::Call {
                entry: self.free,
                args: [value, CLXVI_ATTR, 0, 0],
            })
        }
    }

    struct Free;
    impl CallbackTask for Free {
        fn resume(
            &mut self,
            _: u64,
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            Ok(CallbackStep::Return(0))
        }
    }

    let st = state.clone();
    let objs = objects.clone();
    registry.attach_phoenix_callback(PRIVATE, "CreateCommittedResource3X", move |a, _, m, _| {
        if super::phoenix_clxiv_xmem::hooks(m)?.is_none() {
            eprintln!("[CLXVI] no mapped title allocator hook");
            return Ok(CallbackStart::Return(UNSUPPORTED));
        }
        // Reuse all CXLIX validation and host shadow allocation. The resource
        // remains unpublished during the callback; no graphics lock spans it.
        let out = a.get(10, m).map_err(ExitReason::MemoryFault)?;
        let hr = cxlix_create_committed_resource3_x(&st, &objs, a, m,
            std::env::var_os("XENORA_CXLIX_DISPLAY_RESOURCE").is_some_and(|v| v == "1"))?;
        if hr != 0 { return Ok(CallbackStart::Return(hr)); }
        let object = m.read_u64(out).map_err(ExitReason::MemoryFault)?;
        let bytes = {
            let o = objs.lock().map_err(|_| FAULT)?;
            let info = o.0.get(&object).and_then(|x| x.resource.as_ref()).ok_or(FAULT)?;
            clxvi_aligned(info.bytes).filter(|n| *n <= 64 * 1024 * 1024).ok_or(FAULT)?
        };
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
        eprintln!("[CLXVI] request guest backing resource={object:#x} size={bytes:#x} attr={CLXVI_ATTR:#x}");
        Ok(CallbackStart::Call { entry: alloc, args: [bytes, CLXVI_ATTR, 0, 0],
            task: Box::new(Create { state: st.clone(), objects: objs.clone(), object, out, bytes, free, rollback: false }) })
    });

    let st = state.clone();
    let objs = objects.clone();
    registry.attach_phoenix_callback(PRIVATE, "Release", move |a, _, m, _| {
        let backing = {
            let mut o = objs.lock().map_err(|_| FAULT)?;
            match o.0.get_mut(&a.rcx) {
                Some(obj) if obj.references == 1 => obj.clxvi_backing.take(),
                _ => None,
            }
        };
        let Some((ptr, bytes)) = backing else {
            return release(&objs, &st, m, a.rcx).map(CallbackStart::Return);
        };
        match release(&objs, &st, m, a.rcx) {
            Ok(0) => {
                eprintln!("[CLXVI] release guest backing={ptr:#x} bytes={bytes:#x}");
                Ok(CallbackStart::Call {
                    entry: free,
                    args: [ptr, CLXVI_ATTR, 0, 0],
                    task: Box::new(Free),
                })
            }
            result => {
                if let Some(obj) = objs.lock().map_err(|_| FAULT)?.0.get_mut(&a.rcx) {
                    obj.clxvi_backing = Some((ptr, bytes));
                }
                result.and_then(|_| Err(FAULT))
            }
        }
    });
    eprintln!("[CLXVI] installed committed-resource allocator callbacks");
}

#[cfg(test)]
#[test]
fn phoenix_clxvi_allocation_rounding() {
    assert_eq!(clxvi_aligned(3840 * 2160 * 4), Some(33_226_752));
    assert_eq!(clxvi_aligned(0), None);
    assert_eq!(clxvi_aligned(1), Some(65536));
    assert_eq!(clxvi_aligned(65536), Some(65536));
    assert_eq!(clxvi_aligned(usize::MAX), None);
    assert_eq!(CLXVI_ATTR & 0xc000, 0x8000);
}

#[cfg(test)]
#[test]
fn phoenix_clxvi_backing_binding() {
    let mut g = crate::graphics::GraphicsContext::new();
    let device = g.create_device().unwrap();
    let res = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: 32,
                height: 32,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            ResourceStates::COMMON,
            None,
        )
        .unwrap();
    assert!(g.clxvi_bind_guest_backing(res, 0x1234).is_err());
    g.clxvi_bind_guest_backing(res, 0x10000).unwrap();
    assert!(g.clxvi_bind_guest_backing(res, 0x20000).is_err());
    g.destroy_resource(res).unwrap();
}

#[cfg(test)]
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = register_objects(registry, state);
}

pub(super) fn register_objects(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Arc<Mutex<Objects>> {
    let objects = Arc::new(Mutex::new(Objects::default()));
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "ObjectSetName",
        "ChildGetDevice",
        "GetNodeCount",
        "GetAdapterLuid",
        "DeviceCheckFeatureSupport",
        "DeviceGetResourceAllocationInfo",
        "DeviceGetCustomHeapProperties",
        "DeviceGetDeviceRemovedReason",
        "DeviceGetCopyableFootprints",
        "QueueGetDesc",
        "QueueGetTimestampFrequency",
        "QueueGetClockCalibration",
        "SetFrameIntervalX",
        "ScheduleFrameEventX",
        "WaitFrameEventX",
        "Unsupported",
        "AllocatorReset",
        "AllocatorRegisterCallbackX",
        "ListClose",
        "ListReset",
        "ListResetX",
        "QueueExecute",
        "QueueExecuteX",
        "QueueSignal",
        "QueueWait",
        "FenceCompleted",
        "FenceSetEvent",
        "FenceSignal",
        "FenceCompletedCell",
        "ListResourceBarrier",
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| match name {
                "QueryInterface" => query(&objects, args, memory),
                "AddRef" => Ok(add_ref(&objects, args.rcx)),
                "Release" => release(&objects, &state, memory, args.rcx),
                "ObjectSetName" => object_set_name(&objects, args, memory),
                "ChildGetDevice" => child_get_device(&objects, args, memory),
                "GetNodeCount" => {
                    let o = objects.lock().unwrap();
                    if o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        Ok(1)
                    } else {
                        Err(FAULT)
                    }
                }
                "GetAdapterLuid" => {
                    let o = objects.lock().unwrap();
                    if !o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        return Err(FAULT);
                    }
                    drop(o);
                    if args.rdx == 0 {
                        return Err(FAULT);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, super::dxgi::ADAPTER_LUID)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(args.rdx)
                }
                "DeviceCheckFeatureSupport" => device_check_feature_support(&objects, args, memory),
                "DeviceGetResourceAllocationInfo" => {
                    device_get_resource_allocation_info(&objects, args, memory)
                }
                "DeviceGetCustomHeapProperties" => {
                    device_get_custom_heap_properties(&objects, args, memory)
                }
                "DeviceGetDeviceRemovedReason" => {
                    if objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        Ok(0)
                    } else {
                        Err(FAULT)
                    }
                }
                "DeviceGetCopyableFootprints" => {
                    device_get_copyable_footprints(&objects, args, memory)
                }
                // V28: console allocator extension, slot 9. Record the
                // registration, not a guessed invocation ABI. Our recorded
                // command model does not allocate console command pages.
                "AllocatorRegisterCallbackX" => {
                    let mut o=objects.lock().map_err(|_|FAULT)?;
                    let Some(obj)=o.0.get_mut(&args.rcx).filter(|o|o.kind==Kind::Allocator) else{return Ok(INVALID);};
                    if args.rdx!=0 && memory.fetch_instruction_byte(args.rdx).is_err(){return Ok(INVALID);}
                    obj.phoenix_v28_callback=if args.rdx==0{None}else{Some((args.rdx,args.r8))};
                    if std::env::var_os("XENORA_PHOENIX_V27_OBJECTS").is_some(){
                        eprintln!("[PHOENIX-V28-ALLOCATOR] object={:#x} registration={:x?} invocation=unsupported",args.rcx,obj.phoenix_v28_callback);
                    }
                    Ok(0)
                }
                "ListResetX" => phoenix_v29_reset_x(&state,&objects,args,memory),
                "QueueGetDesc" => queue_get_desc(&state, &objects, args, memory),
                "QueueGetTimestampFrequency" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 {
                        return Ok(INVALID);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, 100_000_000)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "QueueGetClockCalibration" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 || args.r8 == 0 {
                        return Ok(INVALID);
                    }
                    let ticks = crate::graphics::monotonic_nanos() / 10;
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .check_write(args.r8, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.r8, ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "SetFrameIntervalX" | "ScheduleFrameEventX" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    Ok(0)
                }
                "WaitFrameEventX" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    let token_out = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
                    if token_out != 0 {
                        static FRAME_TOKEN: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(1);
                        let token = FRAME_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        memory
                            .write_u64(token_out, token)
                            .map_err(ExitReason::MemoryFault)?;
                    }
                    Ok(0)
                }
                "Unsupported" => {
                    if std::env::var_os("XENORA_CLXXVIII_TRACE")
                        .is_some_and(|v| v == "1")
                    {
                        let caller = memory.read_u64(args.rsp).ok();

                        let words = |base: u64, count: usize| {
                            (0..count)
                                .map(|i| {
                                    base.checked_add((i * 4) as u64)
                                        .and_then(|p| memory.read_u32(p).ok())
                                })
                                .collect::<Vec<_>>()
                        };

                        let iid = read_iid(memory, args.r9).ok();

                        if std::env::var_os("XENORA_CXCVI_PIPELINE_TRACE")
                            .is_some()
                        {
                            let size = memory.read_u64(args.rdx).ok();
                            let stream = args.rdx.checked_add(8)
                                .and_then(|p| memory.read_u64(p).ok());

                            eprintln!(
                                "[CXCVI] candidate size={size:#x?} stream={stream:#x?} iid={:02x?} out={:#x} writable={}",
                                read_iid(memory, args.r8).ok(),
                                args.r9,
                                memory.check_write(args.r9, 8).is_ok(),
                            );

                            if let (Some(n), Some(ptr)) = (size, stream) {
                                if n > 0 && n <= 4096 && ptr != 0 {
                                    eprintln!(
                                        "[CXCVI] stream readable={}",
                                        memory.can_read(ptr, n as usize),
                                    );


                                    // CXCVII: inspect bounded shader headers.
                                    if n == 688
                                        && memory.read_u32(ptr).ok() == Some(0)
                                        && memory.read_u32(ptr + 16).ok() == Some(1)
                                        && memory.read_u32(ptr + 40).ok() == Some(2)
                                    {
                                        for (stage, po, so) in [
                                            ("VS", 0x18u64, 0x20u64),
                                            ("PS", 0x30u64, 0x38u64),
                                        ] {
                                            let address = memory.read_u64(ptr + po).ok();
                                            let length = memory.read_u64(ptr + so).ok();

                                            if let (Some(address), Some(length)) =
                                                (address, length)
                                            {
                                                if (16..=1048576).contains(&length)
                                                    && memory.can_read(address, length as usize)
                                                {

                                                    let mut blob =
                                                        vec![0u8; length as usize];

                                                    if memory.read_bytes(address, &mut blob).is_ok() {
                                                        match cxcviii_dxcontainer_parts(&blob) {
                                                            Some(parts) => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=true parts={}",
                                                                    parts.len(),
                                                                );

                                                                for (tag, offset, size) in parts {

    if tag == *b"DXIL" {

    let payload = &blob[offset..offset + size];

    let words: Vec<u32> = payload
        .chunks_exact(4)
        .take(8)
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect();

    eprintln!(
        "[CC-header] stage={stage} size={size} words={words:08x?}"
    );

    for (name, magic) in [
        ("LLVM-bitcode", b"BC\xc0\xde"),
        ("DXIL", b"DXIL"),
        ("DXBC", b"DXBC"),
    ] {
        let offsets: Vec<usize> = payload
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == magic).then_some(i))
            .collect();

        eprintln!(
            "[CC-magic] stage={stage} type={name} offsets={offsets:x?}"
        );
    }

    if words.len() >= 6 {
        eprintln!(
            "[CC-validation] stage={stage} program_version={:#x} declared_bytes={} magic={:#x} dxil_version={:#x} relative_offset={} bitcode_size={}",
            words[0],
            u64::from(words[1]) * 4,
            words[2],
            words[3],
            words[4],
            words[5],
        );
    }

        let program =
            cxcix_parse_dxil_program(
                &blob[offset..offset + size]
            );

        match program {
            Some(program) => {
                let expected_kind = if stage == "VS" { 1 } else { 0 };

                eprintln!(
                    "[CXCIX-DXIL] stage={stage} model={}.{} kind={} version={:#x} bitcode_bytes={} stage_match={}",
                    program.shader_model >> 4,
                    program.shader_model & 15,
                    program.shader_kind,
                    program.dxil_version,
                    program.bitcode_size,
                    program.shader_kind == expected_kind,
                );
            }
            None => {
                eprintln!(
                    "[CXCIX-DXIL] stage={stage} standard_program=false size={size}"
                );
            }
        }
    }

                                                                    eprintln!(
                                                                        "[CXCVIII-part] stage={stage} tag={} offset={offset:#x} size={size}",
                                                                        String::from_utf8_lossy(&tag),
                                                                    );
                                                                }
                                                            }
                                                            None => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=false"
                                                                );
                                                            }
                                                        }
                                                    }

                                                    let mut header = [0u8; 16];

                                                    if memory.read_bytes(address, &mut header).is_ok() {
                                                        eprintln!(
                                                            "[CXCVII-shader] stage={stage} address={address:#x} bytes={length} format={} header={header:02x?}",
                                                            shader_container_kind(&header),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    for offset in (0..n).step_by(8) {
                                        if offset + 8 <= n {
                                            let word = ptr.checked_add(offset)
                                                .and_then(|p| memory.read_u64(p).ok());

                                            eprintln!(
                                                "[CXCVI-stream] offset={offset:#06x} word={word:#018x?}"
                                            );
                                        }
                                    }
                                }
                            }
                        }



                        eprintln!(
                            "[CLXXVIII] Unsupported this={:#x} caller={caller:#x?} rdx={:#x} r8={:#x} r9={:#x} iid={iid:02x?} arg5={:#x?}",
                            args.rcx,
                            args.rdx,
                            args.r8,
                            args.r9,
                            args.get(4, memory).ok(),
                        );

                        eprintln!(
                            "[CLXXVIII] desc_words={:08x?}",
                            words(args.rdx, 6),
                        );

                        if let Some(ret) = caller {
                            if let Some(start) = ret.checked_sub(12) {
                                let mut raw = [0u8; 12];

                                if memory.read_bytes(start, &mut raw).is_ok() {
                                    eprintln!(
                                        "[CLXXVIII] call_bytes address={start:#x} bytes={raw:02x?}"
                                    );
                                }
                            }
                        }
                    }

                    Err(FAULT)
                },
                "QueueExecuteX" => {
                    let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
                    eprintln!("[PHOENIX-V36.1-EXECUTEX] queue={:#x} count={} lists={:#x} token={:#x} flags={:#x}",
                        args.rcx, args.rdx as u32, args.r8, args.r9, flags);
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_3_EXECUTE_FLAGS").is_some_and(|v|v=="1");
                    let result = phoenix_v36_3_execute_x(&state, &objects, args, memory, flags, enabled);
                    eprintln!("[PHOENIX-V36.1-EXECUTEX] result={result:?}");
                    result
                }
                _ => command_method(name, &state, &objects, args, memory),
            },
        );
    }
    let trampoline = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let base = [
        trampoline(registry, "QueryInterface"),
        trampoline(registry, "AddRef"),
        trampoline(registry, "Release"),
    ];
    let set_name = trampoline(registry, "ObjectSetName");
    let get_device = trampoline(registry, "ChildGetDevice");
    let unsupported = trampoline(registry, "Unsupported");
    register_rtv_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_dxil_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_resource_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    // CLXXI: ID3D12QueryHeap derives from ID3D12Pageable (8 base slots).
    let mut clxxi_vt = vec![unsupported; 8];
    clxxi_vt[..3].copy_from_slice(&base);
    clxxi_vt[6] = set_name;
    clxxi_vt[7] = get_device;
    let clxxi_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateQueryHeap",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXI_QUERY_HEAP").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }
            clxxi_create_query_heap(&clxxi_objects, &clxxi_vt, a, m)
        },
    );

    // CLXXIX: ID3D12CommandSignature derives from Pageable.
    let mut clxxix_vt = vec![unsupported; 8];

    clxxix_vt[..3].copy_from_slice(&base);
    clxxix_vt[6] = set_name;
    clxxix_vt[7] = get_device;

    let clxxix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommandSignature",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXIX_COMMAND_SIGNATURE").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            clxxix_create_command_signature(&clxxix_objects, &clxxix_vt, a, m)
        },
    );

    let mut device = vec![unsupported; 82];
    device[..3].copy_from_slice(&base);
    device[6] = set_name;
    device[7] = trampoline(registry, "GetNodeCount");
    device[13] = trampoline(registry, "DeviceCheckFeatureSupport");
    device[25] = trampoline(registry, "DeviceGetResourceAllocationInfo");
    device[26] = trampoline(registry, "DeviceGetCustomHeapProperties");
    device[37] = trampoline(registry, "DeviceGetDeviceRemovedReason");
    device[38] = trampoline(registry, "DeviceGetCopyableFootprints");
    device[43] = trampoline(registry, "GetAdapterLuid");
    device[78] = trampoline(registry, "SetFrameIntervalX");
    device[79] = trampoline(registry, "ScheduleFrameEventX");
    device[80] = trampoline(registry, "WaitFrameEventX");
    let mut queue = vec![unsupported; 20];
    queue[..3].copy_from_slice(&base);
    queue[6] = set_name;
    queue[7] = get_device;
    queue[8] = trampoline(registry, "QueueGetDesc");
    queue[10] = trampoline(registry, "QueueExecute");
    queue[14] = trampoline(registry, "QueueSignal");
    queue[15] = trampoline(registry, "QueueWait");
    queue[18] = trampoline(registry, "QueueGetTimestampFrequency");
    queue[19] = trampoline(registry, "QueueGetClockCalibration");
    // Newer console layout: Signal/Wait also at 16/17; desktop 14/15 kept.
    phoenix_queue_dual_layout_slots(&mut queue);
    if std::env::var_os("XENORA_PHOENIX_V36_1_QUEUE_X").is_some_and(|v| v == "1") {
        phoenix_v36_1_queue_table(
            &mut queue,
            unsupported,
            trampoline(registry, "QueueExecuteX"),
        );
        eprintln!("[PHOENIX-V36.1-LAYOUT] extended queue slots=44 execute_x=35");
        if std::env::var_os("XENORA_PHOENIX_V36_4_QUEUE_SYNC").is_some_and(|v| v == "1") {
            phoenix_v36_4_queue_sync(&mut queue, unsupported);
            eprintln!("[PHOENIX-V36.4-LAYOUT] newer queue signal=16 wait=17; timestamp=18/19");
        }
    }
    if queue.len() == 44
        && std::env::var_os("XENORA_PHOENIX_V36_4_PRESENT_X").is_some_and(|v| v == "1")
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE,"PhoenixV364PresentX",ServiceStatus::Partial,move |a,_,m|{
            eprintln!("[PHOENIX-V36.4-PRESENT-X] queue={:#x} planes={} desc={:#x} options={:#x}",a.rcx,a.rdx as u32,a.r8,a.r9);
            phoenix_v36_9_log_planes(m,a.rdx,a.r8);
            let enabled=std::env::var_os("XENORA_PHOENIX_V36_5_PRESENT_OPTIONS").is_some_and(|v|v=="1");
            let (token,ptr)=phoenix_v36_5_present_prefix(m,a.rdx,a.r8,a.r9,enabled)?;
            let (qh,rh)={
                let o=obs.lock().map_err(|_|FAULT)?;
                let queue=o.0.get(&a.rcx).filter(|v|v.kind==Kind::Queue).ok_or_else(||{
                    eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] invalid queue {:#x}",a.rcx);FAULT})?;
                let candidate=o.0.get(&ptr);
                if let Some(v)=candidate {
                    eprintln!("[PHOENIX-V36.5-PRESENT-RESOURCE] object={ptr:#x} handle={:?} parent={:?} backing={:?} info={:?}",v.handle,v.parent,v.clxvi_backing,v.resource.as_ref().map(|i|(i.width,i.height,i.format,i.flags,i.initial_state)));
                }
                let res=candidate.filter(|v|v.kind==Kind::Resource && v.clxvi_backing.is_some()
                    && v.parent==queue.parent && v.resource.as_ref().is_some_and(|i|i.flags==0x00300005 && i.format==28)).ok_or_else(||{
                        eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] unsupported or unknown display object {ptr:#x}");FAULT})?;
                (queue.handle,res.handle)
            };
            let mut g=st.graphics.lock().map_err(|_|FAULT)?;
            // Poll only executable work. A blocked wait is still blocked;
            // the existing present gate rejects in-flight ownership.
            g.phoenix_v36_pump(m).map_err(|e|{eprintln!("[PHOENIX-V36.5-PRESENT-PUMP-REJECT] {e:?}");FAULT})?;
            g.phoenix_v36_4_present_display(qh,rh)
                .map_err(|e|{eprintln!("[PHOENIX-V36.4-PRESENT-REJECT] token={token:#x} {e:?}");FAULT})?;
            Ok(0)
        });
        queue[32] = trampoline(registry, "PhoenixV364PresentX");
    }
    if queue.len() == 44
        && std::env::var_os("XENORA_PHOENIX_V36_5_QUEUE_METADATA").is_some_and(|v| v == "1")
    {
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV365QueueMarker",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::Queue) {
                    return Err(FAULT);
                }
                // Profiling metadata only. Never complete or submit work here.
                Ok(0)
            },
        );
        let marker = trampoline(registry, "PhoenixV365QueueMarker");
        for slot in [11usize, 12, 13] {
            if queue[slot] == unsupported {
                queue[slot] = marker;
            }
        }
        if queue[28] == unsupported {
            queue[28] = trampoline(registry, "QueueGetDesc");
        }
        eprintln!("[PHOENIX-V36.5-QUEUE-METADATA] profiling slots=11/12/13 newer GetDesc=28");
    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1")
        && queue.len() == 44
    {
        for (slot, entry) in queue.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364QueueSlot{slot}");
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=Queue slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                Err(FAULT)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let mut allocator = vec![unsupported; 10];
    allocator[..3].copy_from_slice(&base);
    allocator[6] = set_name;
    allocator[7] = get_device;
    allocator[8] = trampoline(registry, "AllocatorReset");
    allocator[9] = trampoline(registry, "AllocatorRegisterCallbackX");
    let mut list = vec![unsupported; 60];
    list[..3].copy_from_slice(&base);
    list[6] = set_name;
    list[7] = get_device;
    list[9] = trampoline(registry, "ListClose");
    list[10] = trampoline(registry, "ListReset");
    list[15] = trampoline(registry, "ListCopyBuffer");
    list[21] = trampoline(registry, "ListViewport");
    list[22] = trampoline(registry, "ListScissor");
    list[26] = trampoline(registry, "ListResourceBarrier");
    list[44] = trampoline(registry, "ListVertexBuffers");
    list[48] = trampoline(registry, "ListClearRtv");
    list[12] = trampoline(registry, "ListDxilDraw");
    list[13] = trampoline(registry, "ListDrawIndexed");
    list[16] = trampoline(registry, "ListCopyTextureRegion");
    list[17] = trampoline(registry, "ListCopyResource");
    list[20] = trampoline(registry, "ListDxilTopology");
    list[25] = trampoline(registry, "ListDxilPipeline");
    list[28] = trampoline(registry, "ListSetDescriptorHeaps");
    list[30] = trampoline(registry, "ListDxilRoot");
    list[32] = trampoline(registry, "ListSetRootTable");
    list[34] = trampoline(registry, "ListSetRootConstant");
    list[36] = trampoline(registry, "ListSetRootConstants");
    list[38] = trampoline(registry, "ListSetRootCbv");
    list[40] = trampoline(registry, "ListSetRootSrv");
    list[43] = trampoline(registry, "ListSetIndexBuffer");
    list[46] = trampoline(registry, "ListDxilTarget");
    list[47] = trampoline(registry, "ListClearDsv");

    if std::env::var_os("XENORA_PHOENIX_V36_8_RESOLVE").is_some_and(|v| v == "1") {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV368ResolveSubresource",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.r8 != 0
                    || a.get(4, m).map_err(ExitReason::MemoryFault)? != 0
                    || a.get(5, m).map_err(ExitReason::MemoryFault)? as u32 != 28
                {
                    return Err(FAULT);
                }
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let dev = list_device(&o, a.rcx).ok_or(FAULT)?;
                let d =
                    o.0.get(&a.rdx)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                let s =
                    o.0.get(&a.r9)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_record_resolve(l.handle, d.handle, s.handle)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.8-RESOLVE-REJECT] {e:?}");
                        FAULT
                    })?;
                Ok(0)
            },
        );
        list[19] = trampoline(registry, "PhoenixV368ResolveSubresource");
    }

    // Console and desktop slot 24: OMSetStencilRef(uint32).
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1") {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV371StencilRef",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v371_record_stencil_ref(l.handle, a.rdx as u32)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        list[24] = trampoline(registry, "PhoenixV371StencilRef");
    }

    // Console fence slot 12 returns the address of the per-fence cell
    // holding the completed value; slot 11 stays unsupported.
    let mut fence = vec![unsupported; 13];
    fence[..3].copy_from_slice(&base);
    fence[6] = set_name;
    fence[7] = get_device;
    fence[8] = trampoline(registry, "FenceCompleted");
    fence[9] = trampoline(registry, "FenceSetEvent");
    fence[10] = trampoline(registry, "FenceSignal");
    fence[12] = trampoline(registry, "FenceCompletedCell");
    for (name, kind, methods) in [
        ("CreateCommandQueue", Kind::Queue, queue.clone()),
        ("CreateCommandAllocator", Kind::Allocator, allocator),
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let result = create_child(&state, &objects, &methods, kind, args, memory);
                if std::env::var_os("XENORA_CXVIII_QUEUE_TRACE").is_some() {
                    eprintln!("[phoenix-cxviii] {name} this={:#x} arg2={:#x} iid={:#x} out={:#x} result={result:?}", args.rcx, args.rdx, args.r8, args.r9);
                }
                result
            },
        );
    }
    let st_qx = Arc::clone(state);
    let o_qx = Arc::clone(&objects);
    let q_vt_x = queue;
    registry.register_with_status(
        PRIVATE,
        "CreateCommandQueueX",
        ServiceStatus::Partial,
        move |args, _, memory| create_queue_x(&st_qx, &o_qx, &q_vt_x, args, memory),
    );
    // Keep desktop slot 12 unchanged. Extend only the Xbox list vtable to
    // cover observed extension slots, with explicit traps for unknown methods.
    let mut cxx_vt = list.clone();
    cxx_vt.resize(160, unsupported);
    cxx_vt[139] = trampoline(registry, "ListResetX");
    for (slot, name) in [
        (69usize, "ListWrite32BottomX"),
        (70, "ListWrite64BottomX"),
        (71, "ListWait32BitValueX"),
        (72, "ListWait64BitValueX"),
        (88, "ListWrite32TopX"),
        (89, "ListWrite64TopX"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v30_memory_method(name, &st, &obs, a, m)
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    for (slot, name) in [
        (131usize, "ListXFlushGpuCacheRange"),
        (132usize, "ListXFlushShaderCacheRange"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            cxxi_cache_order(
                &st,
                &obs,
                slot,
                a,
                m,
                std::env::var_os("XENORA_CXXI_CACHE_ORDER").is_some_and(|v| v == "1"),
            )
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    if std::env::var_os("XENORA_PHOENIX_V33B_NEW_LIST").is_some_and(|v| v == "1") {
        phoenix_v33b_console_base(&list, &mut cxx_vt, unsupported);
        for slot in [69usize, 70, 71, 72, 73, 74, 88, 89, 90, 91] {
            cxx_vt[slot] = unsupported;
        }
        for (slot, name) in [
            (71usize, "ListWrite32BottomX"),
            (72, "ListWrite64BottomX"),
            (73, "ListWait32BitValueX"),
            (74, "ListWait64BitValueX"),
            (90, "ListWrite32TopX"),
            (91, "ListWrite64TopX"),
        ] {
            cxx_vt[slot] = trampoline(registry, name);
        }
        if std::env::var_os("XENORA_PHOENIX_V36_1_QUEUE_X").is_some_and(|v| v == "1") {
            let st = Arc::clone(state);
            let obs = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListBarrier146X",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_2_BARRIER146")
                        .is_some_and(|v| v == "1");
                    phoenix_v36_2_barrier146(&st, &obs, a, m, enabled)
                },
            );
            cxx_vt[146] = trampoline(registry, "ListBarrier146X");
            // Console list slot 126: recorder fallback for the packed
            // state word + 16-byte block (measured shape: packed dword
            // in rdx, block pointer in r8). The recorder's inline packet
            // path already recorded the underlying state; answer void.
            let obs126 = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListSlot126State",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let _ = m;
                    let o = obs126.lock().map_err(|_| FAULT)?;
                    if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                        return Err(FAULT);
                    }
                    eprintln!(
                        "[PHOENIX-V36.9-SLOT126] list={:#x} packed={:#x} block={:#x}",
                        a.rcx, a.rdx, a.r8
                    );
                    Ok(0)
                },
            );
            cxx_vt[126] = trampoline(registry, "ListSlot126State");
            // Console list slot 142: measured recorder fallback (palmetto
            // console_slots.md: 142 = state value word from console body
            // +0x12360), answered 0 and not forwarded on console. Slots
            // 131/132 are NOT shadowed here: they already carry the
            // flush-cache-range handlers above, which record into the
            // list; a no-op shadow once left submitted lists empty.
            for (slot, name, tag) in [(142usize, "ListSlot142State", "SLOT142")] {
                let obs_s = Arc::clone(&objects);
                let tag_s = tag.to_string();
                registry.register_with_status(
                    PRIVATE,
                    name,
                    ServiceStatus::Partial,
                    move |a, _, m| {
                        let _ = m;
                        let o = obs_s.lock().map_err(|_| FAULT)?;
                        if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                            return Err(FAULT);
                        }
                        eprintln!(
                            "[PHOENIX-V36.9-{tag_s}] list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                            a.rcx, a.rdx, a.r8, a.r9
                        );
                        Ok(0)
                    },
                );
                cxx_vt[slot] = trampoline(registry, name);
            }
        }
        eprintln!(
            "[PHOENIX-V33B-LAYOUT] newer console list: heaps=32 writes=71/72 waits=73/74 reset=139"
        );
    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1") {
        for (slot, entry) in cxx_vt.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364ListSlot{slot}");
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=List slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                Err(FAULT)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let cxx_state = Arc::clone(state);
    let cxx_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandListX",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXX_LIST_X").is_some_and(|v| v == "1");
            let result = cxx_new_command_list_x(&cxx_state, &cxx_objects, &cxx_vt, a, m, enabled);
            if std::env::var_os("XENORA_CXX_LIST_TRACE").is_some() {
                eprintln!("[phoenix-cxx] CreateCommandListX result={result:?}");
            }
            result
        },
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandList",
        ServiceStatus::Partial,
        move |args, _, memory| new_command_list(&st, &o, &list, args, memory),
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateFence",
        ServiceStatus::Partial,
        move |args, _, memory| new_fence(&st, &o, &fence, args, memory),
    );
    for (slot, name) in [
        (8, "CreateCommandQueue"),
        (9, "CreateCommandAllocator"),
        (12, "CreateCommandList"),
        (36, "CreateFence"),
        (48, "CreateCommandQueueX"),
    ] {
        device[slot] = trampoline(registry, name);
    }
    let state = Arc::clone(state);
    let result = Arc::clone(&objects);
    device[27] = trampoline(registry, "CreateCommittedResource");
    device[14] = trampoline(registry, "CreateRtvHeap");
    device[15] = trampoline(registry, "RtvIncrement");
    device[17] = trampoline(registry, "CreateCbv");
    device[18] = trampoline(registry, "CreateSrv");
    device[19] = trampoline(registry, "CreateUav");
    device[20] = trampoline(registry, "CreateRtv");
    device[21] = trampoline(registry, "CreateDsv");
    device[22] = trampoline(registry, "CreateSampler");
    device[23] = trampoline(registry, "CopyDescriptors");
    device[24] = trampoline(registry, "CopyDescriptorsSimple");
    device[10] = trampoline(registry, "CreateDxilGraphicsPipeline");
    device[16] = trampoline(registry, "CreateEmptyRootSignature");
    for (extended, name) in [
        (false, "CreateComputePipelineState"),
        (true, "CreateComputePipelineStateX"),
    ] {
        let compute_objects = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v8_compute_pso(&compute_objects, a, m, extended)
        });
    }
    device[11] = trampoline(registry, "CreateComputePipelineState");

    let cxliii_st = Arc::clone(&state);
    let cxliii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateRawSrvX",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXLIII_RAW_SRV").is_some_and(|v| v == "1");

            cxliii_create_raw_srv_x(&cxliii_st, &cxliii_objects, a, m, enabled)
        },
    );

    device[73] = trampoline(registry, "CreateCommandListX");
    device[76] = device[27];
    // Keep the public desktop vtable unchanged. Every unimplemented Xbox
    // extension in this expanded table has an explicit unsupported thunk.
    let cxxviii_st = Arc::clone(&state);
    let cxxviii_o = Arc::clone(&objects);
    registry.register_with_status(PRIVATE, "CreatePlacedResourceX", ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXXVIII_PLACED_BUFFER").is_some_and(|v| v == "1");
            let result = cxxviii_create_placed_resource_x(&cxxviii_st, &cxxviii_o, a, m, enabled);
            if enabled {
                eprintln!("[phoenix-cxxviii] CreatePlacedResourceX this={:#x} va={:#x} desc={:#x} layout={:#x} result={result:?}", a.rcx, a.rdx, a.r8, a.r9);
            }
            result
        });
    let mut xbox_device = device.clone();
    xbox_device[39] = trampoline(registry, "CreateQueryHeap");
    xbox_device[41] = trampoline(registry, "CreateCommandSignature");

    xbox_device.resize(134, unsupported);
    let v11_alloc_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "GetResourceAllocationInfo2X",
        ServiceStatus::Partial,
        move |a, _, m| phoenix_v11_allocation_info2(&v11_alloc_objects, a, m),
    );
    xbox_device[108] = trampoline(registry, "GetResourceAllocationInfo2X");
    xbox_device[70] = trampoline(registry, "CreateRawSrvX");
    xbox_device[62] = trampoline(registry, "CreateComputePipelineStateX");

    // PHOENIX_GRAPHICS_BATCH_V5: the cache-specific PSO methods are not
    // ordinary pipeline descriptors. Reject the cache path without trapping,
    // creating a dummy object, or interpreting opaque serialized GPU data.
    for (slot, name) in [
        (57usize, "CreatePrecompiledGraphicsPipelineX"),
        (67usize, "CreatePrecompiledComputePipelineX"),
    ] {
        let cache_objects = Arc::clone(&objects);
        let calls = std::sync::atomic::AtomicU64::new(0);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial,
            move |a, _, m| {
                if !cache_objects.lock().map_err(|_| FAULT)?.0.get(&a.rcx)
                    .is_some_and(|o| o.kind == Kind::Device) {
                    return Ok(INVALID);
                }
                if a.r9 == 0 { return Ok(0x8000_4003); }
                if m.check_write(a.r9, 8).is_err() { return Ok(0x8000_4003); }
                m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
                if a.rdx == 0 { return Ok(INVALID); }
                if !matches!(read_iid(m, a.r8), Ok(Some(iid)) if iid == DXIL_PIPELINE) {
                    return Ok(NO_INTERFACE);
                }
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                    && (n <= 8 || n.is_power_of_two()) {
                    eprintln!("[PHOENIX-V5-PSO-CACHE] slot={slot} calls={n} hr=0x80004001 out=null");
                }
                if std::env::var_os("XENORA_PHOENIX_V36_8_CACHE_TRACE").is_some_and(|v|v=="1") && (n<=16||n.is_power_of_two()) {
                    let mut head=[0u8;64];if m.read_bytes(a.rdx,&mut head).is_ok(){
                        eprintln!("[PHOENIX-V36.8-CACHE] slot={slot} bytes={head:02x?}; opaque cache not executed");
                    }
                }
                // E_NOTIMPL: the guest may choose its normal creation path.
                Ok(0x8000_4001)
            });
        xbox_device[slot] = trampoline(registry, name);
    }

    // Slot 86: console CreatePipelineState over a pipeline-stream descriptor.
    let mut slot86_pipeline_vt = vec![unsupported; 9];
    slot86_pipeline_vt[..3].copy_from_slice(&base);
    slot86_pipeline_vt[6] = set_name;
    slot86_pipeline_vt[7] = get_device;
    let slot86_state = Arc::clone(&state);
    let slot86_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreatePipelineStateX",
        ServiceStatus::Partial,
        move |a, _, m| {
            slot86_create_pipeline_state(&slot86_state, &slot86_objects, &slot86_pipeline_vt, a, m)
        },
    );
    xbox_device[86] = trampoline(registry, "CreatePipelineStateX");

    // CLXXXVI: console RegisterPagePool.
    let clxxxvi_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "RegisterPagePool",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os(
                "XENORA_CLXXXVI_PAGE_POOL"
            ).is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            let mut o = clxxxvi_objects
                .lock()
                .map_err(|_| FAULT)?;

            let Some(device) = o.0.get(&a.rcx) else {
                return Ok(INVALID);
            };

            if device.kind != Kind::Device {
                return Ok(INVALID);
            }

            let out_end = match a.r9.checked_add(8) {
                Some(end) => end,
                None => return Ok(INVALID),
            };

            // Protect all live COM object storage.
            for &ptr in o.0.keys() {
                let size = m.heap_allocation_size(
                    PROCESS_HEAP,
                    ptr,
                ).ok_or(FAULT)?;

                let end = ptr.checked_add(
                    size as u64
                ).ok_or(FAULT)?;

                if a.r9 < end && ptr < out_end {
                    return Ok(INVALID);
                }
            }

            let dev = o.0.get_mut(&a.rcx)
                .ok_or(FAULT)?;

            match dev.clxxxvi_page_pools
                .clxxxvi_register_page_pool(
                    m,
                    a.rdx,
                    a.r8 as u32,
                    a.r9,
                )
            {
                Ok(handle) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool device={:#x} base={:#x} pages={} bytes={} handle={handle:#x} out={:#x} execution=unsupported",
                        a.rcx,
                        a.rdx,
                        a.r8 as u32,
                        u64::from(a.r8 as u32) * 65536,
                        a.r9,
                    );

                    Ok(0)
                }

                Err(hr) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool rejected base={:#x} pages={} out={:#x} hr={hr:#x}",
                        a.rdx,
                        a.r8 as u32,
                        a.r9,
                    );

                    Ok(hr)
                }
            }
        },
    );

    xbox_device[74] = trampoline(registry, "RegisterPagePool");

    // CLXXXII: console sampler ABI diagnostics.
    let clxxxii_state = Arc::clone(&state);
    let clxxxii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateSamplerX",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXXII_SAMPLER_TRACE")
                .is_some_and(|v| v == "1")
            {
                return Err(FAULT);
            }

            let o = clxxxii_objects.lock().unwrap();

            if !o.0.get(&a.rcx)
                .is_some_and(|x| x.kind == Kind::Device)
            {
                return Err(FAULT);
            }

            let caller = m.read_u64(a.rsp).ok();

            let words = |base: u64, count: usize| {
                (0..count)
                    .map(|i| {
                        base.checked_add((i * 4) as u64)
                            .and_then(|p| m.read_u32(p).ok())
                    })
                    .collect::<Vec<_>>()
            };

            let slot = decode_view_heap_slot(
                &o,
                &clxxxii_state,
                a.rcx,
                a.r8,
            );

            let dest_readable = m.can_read(a.r8, 16);
            let dest_writable = m.check_write(a.r8, 16).is_ok();

            eprintln!(
                "[CLXXXII] sampler caller={caller:#x?} device={:#x} desc={:#x} dest={:#x} arg4={:#x} arg5={:#x?} arg6={:#x?}",
                a.rcx,
                a.rdx,
                a.r8,
                a.r9,
                a.get(4, m).ok(),
                a.get(5, m).ok(),
            );

            eprintln!(
                "[CLXXXII] sampler desc_words={:08x?}",
                words(a.rdx, 27),
            );

            eprintln!(
                "[CLXXXII] sampler destination slot={slot:?} readable={dest_readable} writable={dest_writable} words={:08x?}",
                words(a.r8, 4),
            );

            // Distinguish a descriptor destination from a COM object.
            if let Some(obj) = o.0.get(&a.r8) {
                eprintln!(
                    "[CLXXXII] sampler destination_is_com_object handle={:?} parent={:#x?}",
                    obj.handle,
                    obj.parent,
                );
            }


            // CLXXXIII: bounded, opt-in metadata admission.
            if std::env::var_os(
                "XENORA_CLXXXIII_CONSOLE_SAMPLER"
            ).is_some_and(|v| v == "1") {
                let Some((heap, index)) = slot else {
                    eprintln!(
                        "[CLXXXIII] rejected: no live destination heap"
                    );

                    return Err(FAULT);
                };

                if !dest_readable || !dest_writable {
                    eprintln!(
                        "[CLXXXIII] rejected: inaccessible destination"
                    );

                    return Err(FAULT);
                }

                let arg5 = a.get(4, m)
                    .map_err(ExitReason::MemoryFault)?;

                // Read only the observed 84-byte prefix.
                // Do not assume trailing captured words belong
                // to the same descriptor.
                let mut raw = [0u8; 84];

                m.read_bytes(a.rdx, &mut raw)
                    .map_err(ExitReason::MemoryFault)?;

                let mut descriptor = [0u32; 21];

                for (i, value) in
                    descriptor.iter_mut().enumerate()
                {
                    *value = read32(&raw, i * 4);
                }

                let device = o.0.get(&a.rcx)
                    .filter(|obj| obj.kind == Kind::Device)
                    .ok_or(FAULT)?
                    .handle;

                let result = clxxxii_state
                    .graphics
                    .lock()
                    .unwrap()
                    .clxxxiii_create_console_sampler(
                        device,
                        descriptor,
                        a.r9,
                        arg5,
                        CpuDescriptorHandle(a.r8),
                    );

                match result {
                    Ok(()) => {
                        eprintln!(
                            "[CLXXXIII] ConsoleSampler installed heap={heap:?} slot={index} dest={:#x} arg4={:#x} arg5={arg5:#x} execution=unsupported",
                            a.r8,
                            a.r9,
                        );

                        return Ok(0);
                    }

                    Err(error) => {
                        let reason = clxxxii_state
                            .graphics
                            .lock()
                            .unwrap()
                            .clxxxiii_console_sampler_rejection(
                                &descriptor,
                                a.r9,
                                arg5,
                                CpuDescriptorHandle(a.r8),
                            );

                        eprintln!(
                            "[CLXXXIII] sampler rejected error={error:?} reason={reason:?} words={descriptor:08x?}"
                        );

                        return Err(FAULT);
                    }
                }
            }

            // Preserve the diagnostic-only path when disabled.
            Err(FAULT)
        },
    );

    xbox_device[61] = trampoline(registry, "CreateSamplerX");

    // Phoenix CXLIX: slot 127 resource creation.
    let cxlix_st = Arc::clone(&state);
    let cxlix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource3X",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled =
                std::env::var_os("XENORA_CXLIX_DISPLAY_RESOURCE").is_some_and(|v| v == "1");

            let result =
                cxlix_create_committed_resource3_x(&cxlix_st, &cxlix_objects, a, m, enabled);

            eprintln!("[CXLIX] CreateCommittedResource3X result={result:?}");

            result
        },
    );

    xbox_device[127] = trampoline(registry, "CreateCommittedResource3X");

    xbox_device[133] = trampoline(registry, "CreatePlacedResourceX");
    objects.lock().unwrap().3 = xbox_device;
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        move |args, _, memory| create_device(&state, &objects, &device, args, memory),
    );
    registry.register_with_status(
        DLL,
        "D3D12GetDebugInterface",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if args.rdx != 0 {
                memory
                    .check_write(args.rdx, 8)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(args.rdx, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if read_iid(memory, args.rcx)?.is_none() {
                return Ok(INVALID);
            }
            Ok(NO_INTERFACE)
        },
    );
    result
}

#[cfg(test)]
mod phoenix_iv_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_cxxxi_five_observed_heap_descriptors() {
        // Literal trace vectors, authored independently of the descriptor parser.
        const EXPLICIT: u64 = 125_032_267_776;
        const LARGE_SPAN: u64 = 39_845_888;
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(EXPLICIT, LARGE_SPAN as usize, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        for (ty, count, flags, requested, span) in [
            (0u32, 1_245_184u32, 1u32, EXPLICIT, LARGE_SPAN),
            (1, 128, 1, 0, 4096),
            (1, 128, 0, 0, 4096),
            (2, 4096, 0, 0, 131_072),
            (3, 2048, 0, 0, 65_536),
        ] {
            let mut raw = [0u8; 32];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&count.to_le_bytes());
            raw[8..12].copy_from_slice(&flags.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            raw[16..24].copy_from_slice(&requested.to_le_bytes());
            raw[24..32].copy_from_slice(&span.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0,
                "type {ty}"
            );
            let object = memory.read_u64(args.r9).unwrap();
            assert_ne!(object, 0);
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvCpuStart",
                    &mut memory,
                    [object, 0x10110, 0, 0]
                ),
                0x10110
            );
            let base = memory.read_u64(0x10110).unwrap();
            if requested != 0 {
                assert_eq!(base, requested);
            } else {
                assert_ne!(base, 0);
            }
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvIncrement",
                    &mut memory,
                    [device, ty as u64, 0, 0]
                ),
                32
            );
            let last = base + (count as u64 - 1) * 32;
            memory.write_u32(base, 0x1122_3344).unwrap();
            memory.write_u32(last, 0xaabb_ccdd).unwrap();
            assert_eq!(memory.read_u32(base).unwrap(), 0x1122_3344);
            assert_eq!(memory.read_u32(last).unwrap(), 0xaabb_ccdd);
            if ty <= 1 && flags == 1 {
                assert_eq!(
                    call(
                        &registry,
                        PRIVATE,
                        "HeapGpuStart",
                        &mut memory,
                        [object, 0x10118, 0, 0]
                    ),
                    0x10118
                );
                assert_ne!(memory.read_u64(0x10118).unwrap() & (1 << 63), 0);
            }
            let mut overlap = raw;
            overlap[16..24].copy_from_slice(&base.to_le_bytes());
            memory.write_bytes(args.rdx, &overlap).unwrap();
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32,
                    &mut reason
                )
                .unwrap(),
                INVALID
            );
            assert!(reason.contains("overlaps"), "{reason}");
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "Release",
                    &mut memory,
                    [object, 0, 0, 0]
                ),
                0
            );
            if requested == 0 {
                assert!(memory.check_write(base, span as usize).is_err());
            } else {
                assert!(memory.check_write(base, span as usize).is_ok());
            }
        }
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxx_extended_descriptor_layout() {
        let mut raw = [0u8; 32];
        for (offset, word) in [(0, 3u32), (4, 128), (8, 0), (12, 1)] {
            raw[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        raw[16..24].copy_from_slice(&0x20_000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(
            parse_heap_descriptor(&raw, HeapLayout::Extended32),
            Some(HeapDescriptor {
                heap_type: 3,
                count: 128,
                flags: 0,
                node_mask: 1,
                requested_address: 0x20_000,
                byte_span: 4096,
            })
        );
        assert_eq!(
            parse_heap_descriptor(&raw[..16], HeapLayout::Standard16)
                .unwrap()
                .requested_address,
            0
        );
        assert_eq!(
            parse_heap_descriptor(&raw[..16], HeapLayout::Extended32),
            None
        );
    }

    /// Phoenix CLXXII: a caller that declares the standard 16-byte layout owns
    /// only those bytes. Unrelated nonzero memory after the descriptor must
    /// never widen validation, and the same bytes must still be rejected when
    /// a caller explicitly declares the extended layout.
    #[test]
    fn phoenix_clxxii_standard_layout_ignores_adjacent_words() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        // Standard words for a CBV/SRV/UAV heap of 64, followed by unrelated
        // nonzero words shaped like the sixth observed call's tail.
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&11u64.to_le_bytes());
        raw[24..32].copy_from_slice(&1_444_807_681u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_ne!(heap, 0);
        {
            let o = objects.lock().unwrap();
            let object = o.0.get(&heap).unwrap();
            assert_eq!(object.kind, Kind::ViewHeap);
            assert_eq!(object.descriptor_backing, None);
            let base = state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(object.handle)
                .unwrap()
                .0;
            assert_ne!(base, 0);
        }
        // Lifetime: release drops the object.
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert!(!objects.lock().unwrap().0.contains_key(&heap));

        // The identical bytes are invalid when the caller declares the
        // extended layout: the adjacent words are a malformed span.
        let mut reason = "none";
        assert_eq!(
            new_rtv_heap_core(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32,
                &mut reason
            )
            .unwrap(),
            INVALID
        );
        assert_eq!(
            reason,
            "byte span differs from descriptor count times increment"
        );
        assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
    }

    /// Phoenix CLXXII: the sixth locally observed descriptor is exactly the
    /// failure vector that started this work. Standard selection must accept
    /// it through its first 16 bytes; extended selection must reject it with
    /// the span reason and never fall back on its own.
    #[test]
    fn phoenix_clxxii_sixth_call_vector_per_layout() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        raw[4..8].copy_from_slice(&3128u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&11u64.to_le_bytes());
        raw[24..32].copy_from_slice(&1_444_807_681u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        // Standard selection accepts the first 16 bytes.
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        // Extended selection rejects it, twice in a row, without ever
        // degrading to the standard reading.
        for _ in 0..2 {
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32,
                    &mut reason
                )
                .unwrap(),
                INVALID
            );
            assert_eq!(
                reason,
                "byte span differs from descriptor count times increment"
            );
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
    }

    /// Phoenix CLXXII: layout and handle-return ABI are independent. A heap
    /// created from an extended descriptor is readable through the output-
    /// pointer ABI and a heap created from a standard descriptor through the
    /// register ABI; each heap holds exactly one handle form.
    #[test]
    fn phoenix_clxxii_layout_and_handle_abi_are_independent() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        // Extended, explicit address: 64 descriptors at 0x20000.
        let mut raw = [0u8; 32];
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        raw[16..24].copy_from_slice(&0x20000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            0
        );
        let extended_heap = memory.read_u64(args.r9).unwrap();
        // Output-pointer ABI still returns its handle.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "RtvCpuStart",
                &mut memory,
                [extended_heap, 0x10110, 0, 0]
            ),
            0x10110
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), 0x20000);
        // Register ABI returns the same handle in RAX.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapCpuStartAbi",
                &mut memory,
                [extended_heap, 0, 0, 0]
            ),
            0x20000
        );
        // Standard: no backing, synthetic handle.
        let mut std_raw = [0u8; 16];
        std_raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        std_raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(args.rdx, &std_raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let standard_heap = memory.read_u64(args.r9).unwrap();
        let standard_base = {
            let o = objects.lock().unwrap();
            let object = o.0.get(&standard_heap).unwrap();
            assert_eq!(object.kind, Kind::ViewHeap);
            state
                .graphics
                .lock()
                .unwrap()
                .cpu_descriptor_handle_for_heap_start(object.handle)
                .unwrap()
                .0
        };
        assert_ne!(standard_base, 0);
        assert_ne!(standard_base, 0x20000);
        // Register ABI reads the standard heap too.
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapCpuStartAbi",
                &mut memory,
                [standard_heap, 0, 0, 0]
            ),
            standard_base
        );
        for heap in [extended_heap, standard_heap] {
            assert_eq!(
                call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
                0
            );
        }
        // The explicit extended range is writable again after release.
        assert!(memory.check_write(0x20000, 2048).is_ok());
    }

    /// Phoenix CLXXII: per-call-site layout selection is explicit, and a
    /// return address outside every list falls back to the configured
    /// default. The descriptor bytes never choose the layout.
    #[test]
    fn phoenix_clxxii_caller_policy_selection() {
        let standard_at = 0x1555_e8c0_0u64;
        let extended_at = 0x1519_f4f5_4u64;
        let standard_only = HeapLayoutPolicy {
            default: HeapLayout::Standard16,
            standard_callers: vec![standard_at],
            extended_callers: Vec::new(),
        };
        assert_eq!(
            standard_only.select(Some(standard_at)),
            HeapLayout::Standard16
        );
        assert_eq!(
            standard_only.select(Some(extended_at)),
            HeapLayout::Standard16,
            "unlisted return address uses the default, not byte inspection"
        );
        assert_eq!(standard_only.select(None), HeapLayout::Standard16);
        let mut extended_only = HeapLayoutPolicy {
            default: HeapLayout::Extended32,
            standard_callers: Vec::new(),
            extended_callers: vec![extended_at],
        };
        assert_eq!(
            extended_only.select(Some(extended_at)),
            HeapLayout::Extended32
        );
        assert_eq!(extended_only.select(None), HeapLayout::Extended32);
        // A listed standard caller overrides an extended session default.
        extended_only.standard_callers.push(standard_at);
        assert_eq!(
            extended_only.select(Some(standard_at)),
            HeapLayout::Standard16
        );
        // Address lists accept hexadecimal with the 0x prefix and decimal,
        // and reject anything else without partial results.
        assert_eq!(
            parse_caller_list("0x1555e8c00, 2684364801 ,2684364800").unwrap(),
            vec![0x1555_e8c0_0, 2_684_364_801, 2_684_364_800]
        );
        assert!(parse_caller_list("").unwrap().is_empty());
        assert!(parse_caller_list("   ").unwrap().is_empty());
        assert_eq!(
            parse_caller_list("nope")
                .unwrap_err()
                .contains("unrecognized guest address"),
            true
        );
        assert_eq!(
            parse_caller_list("0x1555e8c00,bogus")
                .unwrap_err()
                .contains("unrecognized guest address"),
            true
        );
    }

    /// Phoenix CLXXII: invalid standard descriptors fail exactly like invalid
    /// extended ones, and the trace identity helper prints the requested IID
    /// in GUID text order.
    #[test]
    fn phoenix_clxxii_standard_validation_and_trace_identity() {
        assert_eq!(guid_text(&RTV_HEAP), "8efb471d-616c-4f49-90f7-127bb763fa51");
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let base_words = [0u32, 64, 0, 1];
        for (words, expected, why) in [
            ([9, 64, 0, 1], UNSUPPORTED, "unsupported heap type"),
            (
                [0, 0, 0, 1],
                UNSUPPORTED,
                "descriptor count outside experimental capacity",
            ),
            (
                [0, MAX_COM_HEAP_DESCRIPTORS + 1, 0, 1],
                UNSUPPORTED,
                "descriptor count outside experimental capacity",
            ),
            ([0, 64, 0, 7], UNSUPPORTED, "unsupported node mask"),
            (
                [2, 64, 1, 1],
                UNSUPPORTED,
                "RTV or DSV heap cannot be shader visible",
            ),
            ([0, 64, 5, 1], UNSUPPORTED, "unsupported shader heap flags"),
        ] {
            let mut raw = [0u8; 16];
            for (index, word) in words.iter().enumerate() {
                raw[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            memory.write_bytes(args.rdx, &raw).unwrap();
            let mut reason = "none";
            assert_eq!(
                new_rtv_heap_core(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Standard16,
                    &mut reason
                )
                .unwrap(),
                expected,
                "{words:?}"
            );
            assert_eq!(reason, why, "{words:?}");
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
        // The valid standard descriptor from the same slot still succeeds.
        let mut raw = [0u8; 16];
        for (index, word) in base_words.iter().enumerate() {
            raw[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxxii_null_srv_description_and_guest_heap_slot() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        let mut heap = [0u8; 32];
        heap[4..8].copy_from_slice(&64u32.to_le_bytes());
        heap[8..12].copy_from_slice(&1u32.to_le_bytes());
        heap[16..24].copy_from_slice(&0x20000u64.to_le_bytes());
        heap[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(0x10200, &heap).unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        new_rtv_heap_inner(
            &state,
            &objects,
            &[0; 11],
            &args,
            &mut memory,
            HeapLayout::Extended32,
        )
        .unwrap();
        let mut desc = [0u8; 32];
        desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        desc[8..12].copy_from_slice(&5768u32.to_le_bytes());
        desc[20..24].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10300, &desc).unwrap();
        let srv = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0x10300,
            r9: 0x20000 + 63 * 32,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CreateSrv", &state, &objects, &srv, &mut memory).unwrap(),
            0
        );
        let (handle, index) =
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, srv.r9).unwrap();
        assert_eq!(index, 63);
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .descriptor_heap_revision(handle)
                .unwrap(),
            1
        );
        // Phoenix CXXXIV: standard Win64 null Texture1D R32_UINT.
        let mut desc1d = [0u8; 40];
        desc1d[0..4].copy_from_slice(&42u32.to_le_bytes());
        desc1d[4..8].copy_from_slice(&2u32.to_le_bytes());
        desc1d[8..12].copy_from_slice(&5768u32.to_le_bytes());
        desc1d[20..24].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(0x10380, &desc1d).unwrap();

        let srv1d = Win64Args {
            r8: 0x10380,
            r9: 0x20000 + 60 * 32,
            ..srv
        };

        assert_eq!(
            rtv_method("CreateSrv", &state, &objects, &srv1d, &mut memory).unwrap(),
            0
        );

        memory.write_u32(0x10380 + 20, 0).unwrap();
        assert!(rtv_method("CreateSrv", &state, &objects, &srv1d, &mut memory).is_err());

        let mut uav_desc = [0u8; 40];
        uav_desc[4..8].copy_from_slice(&1u32.to_le_bytes()); // BUFFER
        uav_desc[16..20].copy_from_slice(&4u32.to_le_bytes()); // NumElements at +16
        uav_desc[20..24].copy_from_slice(&16u32.to_le_bytes()); // Stride at +20
        memory.write_bytes(0x10340, &uav_desc).unwrap();
        memory.write_u64(0x8000 + 40, 0x20000 + 62 * 32).unwrap();
        let uav = Win64Args {
            r8: 0,
            r9: 0x10340,
            ..srv
        };
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );
        memory.write_u32(0x10340 + 28, 1).unwrap(); // upper half of CounterOffset
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());
        let cbv = Win64Args {
            rdx: 0,
            r8: 0x20000 + 61 * 32,
            r9: 0,
            ..srv
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &cbv, &mut memory).unwrap(),
            0
        );
        let invalid = Win64Args {
            r9: 0x20000 + 64 * 32,
            ..srv
        };
        assert!(rtv_method("CreateSrv", &state, &objects, &invalid, &mut memory).is_err());
        memory.write_u32(0x10300 + 20, 0).unwrap();
        assert!(rtv_method("CreateSrv", &state, &objects, &srv, &mut memory).is_err());
    }

    #[test]
    fn phoenix_cxxxvi_zero_mip_null_policy() {
        let zero = [0u32; 5];

        // Every texture/buffer SRV family is admitted only as a null view with
        // the observed R32_UINT format and the default component mapping.
        // Raytracing acceleration structures share the enum range but are not
        // a zero-filled texture union, so dimension 11 is never admitted here.
        for dimension in 1..=10 {
            assert!(
                experimental_zero_mip_null_srv(true, 42, dimension, 5768, &zero),
                "dimension {dimension}"
            );
        }
        assert!(experimental_zero_mip_null_srv(true, 42, 2, 5768, &zero));
        assert!(experimental_zero_mip_null_srv(true, 42, 4, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(false, 42, 2, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 28, 2, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 0, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 11, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 12, 5768, &zero));
        assert!(!experimental_zero_mip_null_srv(true, 42, 2, 0, &zero));
        // Every word the dimension defines must be zero, including the fifth
        // word (buffer flags, Texture2DArray plane slice, cube-array counts).
        assert!(!experimental_zero_mip_null_srv(
            true,
            42,
            2,
            5768,
            &[1, 0, 0, 0, 0]
        ));
        assert!(!experimental_zero_mip_null_srv(
            true,
            42,
            2,
            5768,
            &[0, 0, 0, 0, 1]
        ));
    }

    #[test]
    fn phoenix_cxliii_raw_srv_parser() {
        let mut raw = [0u8; 48];

        raw[0..4].copy_from_slice(&39u32.to_le_bytes());
        raw[4..8].copy_from_slice(&1u32.to_le_bytes());
        raw[8..12].copy_from_slice(&5768u32.to_le_bytes());
        raw[24..28].copy_from_slice(&256u32.to_le_bytes());
        raw[32..36].copy_from_slice(&1u32.to_le_bytes());
        raw[36..40].copy_from_slice(&0xffffu32.to_le_bytes());
        raw[40..48].copy_from_slice(&0x100000u64.to_le_bytes());

        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x100000, 0, 256)));
        raw[36..40].copy_from_slice(&0u32.to_le_bytes());
        raw[24..28].copy_from_slice(&38u32.to_le_bytes());
        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x100000, 0, 38)));
        raw[36..40].copy_from_slice(&7u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());
        raw[36..40].copy_from_slice(&0xffffu32.to_le_bytes());

        raw[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());

        raw[32..36].copy_from_slice(&1u32.to_le_bytes());
        raw[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert!(cxliii_parse_raw_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_cxl_uav_union_words_are_dimension_specific() {
        // Documented D3D12_*_UAV member sizes in 32-bit words. A Buffer is the
        // widest member; the array and 3D members differ from the SRV table.
        let cases = [
            (1, 7),
            (2, 1),
            (3, 3),
            (4, 2),
            (5, 4),
            (6, 1),
            (7, 2),
            (8, 3),
        ];
        for (dimension, words) in cases {
            assert_eq!(
                uav_union_words(dimension),
                Some(words),
                "dimension {dimension}"
            );
        }
        for dimension in [0, 9, 11, 12] {
            assert_eq!(uav_union_words(dimension), None, "dimension {dimension}");
        }

        // A Texture2D description at the very end of a mapped page has room for
        // the header and its two union words but not for the wider Buffer
        // member. The bounded reader must succeed for Texture2D and fault for
        // Buffer, proving the union size follows the active dimension.
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x21000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let tail = 0x21000 + 4096 - 16;
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&42u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        memory.write_bytes(tail, &desc).unwrap();
        let fields = read_uav_fields(&memory, tail, 4).unwrap();
        assert_eq!(fields[..4], [42, 4, 0, 0]);
        assert!(fields[4..].iter().all(|&word| word == 0));
        assert!(read_uav_fields(&memory, tail, 1).is_err());
    }

    #[test]
    fn phoenix_cxl_zero_filled_null_uav_policy() {
        let zero = [0u32; 9];
        // Every documented UAV dimension is admitted, including BUFFER (1).
        for dimension in 1..=8 {
            assert!(
                experimental_zero_filled_null_uav(true, 42, dimension, &zero),
                "dimension {dimension}"
            );
        }
        assert!(!experimental_zero_filled_null_uav(false, 42, 4, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 28, 4, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 0, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 9, &zero));
        assert!(!experimental_zero_filled_null_uav(true, 42, 11, &zero));

        // A nonzero word the active member defines rejects the admission.
        let mut texture = [0u32; 9];
        texture[2] = 1; // MipSlice
        assert!(!experimental_zero_filled_null_uav(true, 42, 4, &texture));
        let mut buffer = [0u32; 9];
        buffer[8] = 1; // Flags, the seventh union word
        assert!(!experimental_zero_filled_null_uav(true, 42, 1, &buffer));

        // Words beyond the active member are undefined and ignored, so a
        // reused description buffer cannot reject a valid Texture2D null view.
        let mut stale = [0u32; 9];
        stale[4] = 0xdead_beef;
        assert!(experimental_zero_filled_null_uav(true, 42, 4, &stale));
    }

    #[test]
    fn phoenix_cxl_create_uav_null_descriptions_and_destination_checks() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000, 0x22000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap();
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();

        // One CBV/SRV/UAV heap and one sampler heap, both owned by the device.
        for (desc, ty, base) in [(0x10200u64, 0u32, 0x20000u64), (0x10240, 1, 0x22000)] {
            let mut heap = [0u8; 32];
            heap[0..4].copy_from_slice(&ty.to_le_bytes());
            heap[4..8].copy_from_slice(&64u32.to_le_bytes());
            heap[8..12].copy_from_slice(&1u32.to_le_bytes());
            heap[16..24].copy_from_slice(&base.to_le_bytes());
            heap[24..32].copy_from_slice(&2048u64.to_le_bytes());
            memory.write_bytes(desc, &heap).unwrap();
            let args = Win64Args {
                rcx: device,
                rdx: desc,
                r8: 0x10040,
                r9: 0x10108,
                rsp: 0x8000,
            };
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0
            );
        }

        let uav = Win64Args {
            rcx: device,
            rdx: 0,
            r8: 0,
            r9: 0x10400,
            rsp: 0x8000,
        };
        // Null Texture2D: R8G8B8A8_UNORM, mip 0, plane 0.
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        memory.write_bytes(uav.r9, &desc).unwrap();
        memory.write_u64(0x8000 + 40, 0x20000 + 5 * 32).unwrap();
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );

        // A nonzero mip on the null Texture2D description is rejected.
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        memory.write_bytes(uav.r9, &desc).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());

        // A null structured Buffer is accepted, but a counter offset without a
        // counter resource is rejected.
        let mut buffer = [0u8; 36];
        buffer[4..8].copy_from_slice(&1u32.to_le_bytes());
        buffer[16..20].copy_from_slice(&4u32.to_le_bytes());
        buffer[20..24].copy_from_slice(&16u32.to_le_bytes());
        memory.write_bytes(uav.r9, &buffer).unwrap();
        assert_eq!(
            rtv_method("CreateUav", &state, &objects, &uav, &mut memory).unwrap(),
            0
        );
        buffer[28..32].copy_from_slice(&4096u32.to_le_bytes());
        memory.write_bytes(uav.r9, &buffer).unwrap();
        assert!(rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err());

        // Destination must be an increment-aligned slot of a CBV/SRV/UAV heap
        // owned by this device.
        let mut valid_desc = desc;
        valid_desc[8..12].copy_from_slice(&0u32.to_le_bytes());
        memory.write_bytes(uav.r9, &valid_desc).unwrap();
        for dest in [
            0x20000 + 6 * 32 + 1, // misaligned
            0x20000 + 64 * 32,    // outside the heap
            0x22000,              // sampler heap
            0x21000,              // unmapped
        ] {
            memory.write_u64(0x8000 + 40, dest).unwrap();
            assert!(
                rtv_method("CreateUav", &state, &objects, &uav, &mut memory).is_err(),
                "destination {dest:#x}"
            );
        }
    }

    #[test]
    fn stencil_srv_accepts_only_single_sample_typeless_2d_resource() {
        assert!(stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            20,
            ResourceDimension::Texture2D,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Buffer,
            Some(1)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            Some(4)
        ));
        assert!(!stencil_srv_resource_compatible(
            19,
            ResourceDimension::Texture2D,
            None
        ));
    }

    #[test]
    fn v368_typeless_dsv_view_admits_documented_texture2d_variations() {
        // Combined depth/stencil view (DXGI 20), plain and read-only.
        assert!(v368_typeless_dsv_view_accepted(20, 3, 0, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 1, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 2, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(20, 3, 3, 0, 4));
        // Depth-only typed view (DXGI 40 D32_FLOAT), read-only depth,
        // mip slice 2 of 4.
        assert!(v368_typeless_dsv_view_accepted(40, 3, 0, 0, 1));
        assert!(v368_typeless_dsv_view_accepted(40, 3, 1, 2, 4));
        // A DSV cannot use a typeless format (Microsoft Learn,
        // D3D12_DEPTH_STENCIL_VIEW_DESC remarks): 19 (resource typeless),
        // 21 and 22 (SRV-only typeless planes) all reject.
        assert!(!v368_typeless_dsv_view_accepted(19, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(21, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(22, 3, 0, 0, 1));
        // READ_ONLY_STENCIL on the stencil-less depth-only format rejects.
        assert!(!v368_typeless_dsv_view_accepted(40, 3, 2, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(40, 3, 3, 0, 1));
        // Outside the bounded case: other formats, dimensions, flag bits,
        // and mip slices at or past the resource's mip count.
        assert!(!v368_typeless_dsv_view_accepted(28, 3, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 4, 0, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 4, 0, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 0, 1, 1));
        assert!(!v368_typeless_dsv_view_accepted(20, 3, 0, 4, 4));
    }

    #[test]
    fn phoenix_cxxxix_srv_dimension_table_covers_the_documented_values() {
        let cases = [
            (1, SrvDimension::Buffer),
            (2, SrvDimension::Texture1D),
            (3, SrvDimension::Texture1DArray),
            (4, SrvDimension::Texture2D),
            (5, SrvDimension::Texture2DArray),
            (6, SrvDimension::Texture2DMs),
            (7, SrvDimension::Texture2DMsArray),
            (8, SrvDimension::Texture3D),
            (9, SrvDimension::TextureCube),
            (10, SrvDimension::TextureCubeArray),
            (11, SrvDimension::RaytracingAccelerationStructure),
        ];
        for (raw, expected) in cases {
            assert_eq!(srv_dimension_from_d3d12(raw), Some(expected));
        }
        assert_eq!(srv_dimension_from_d3d12(0), None);
        assert_eq!(srv_dimension_from_d3d12(12), None);
        // Only a 2D texture satisfies the executing 2D sample contract.
        assert!(SrvDimension::Texture2D.supports_texture2d_sample());
        for dimension in [
            SrvDimension::Buffer,
            SrvDimension::Texture1D,
            SrvDimension::Texture1DArray,
            SrvDimension::Texture2DArray,
            SrvDimension::Texture2DMs,
            SrvDimension::Texture2DMsArray,
            SrvDimension::Texture3D,
            SrvDimension::TextureCube,
            SrvDimension::TextureCubeArray,
            SrvDimension::RaytracingAccelerationStructure,
        ] {
            assert!(!dimension.supports_texture2d_sample(), "{dimension:?}");
        }
    }

    #[test]
    fn phoenix_cxxxix_srv_union_sizes_verify_every_defined_word() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Texture2DArray defines five words; a nonzero plane slice must remain
        // visible to the zero-filled null check instead of being truncated.
        let mut plane = [0u8; 40];
        plane[16..20].copy_from_slice(&7u32.to_le_bytes());
        plane[20..24].copy_from_slice(&1u32.to_le_bytes());
        plane[32..36].copy_from_slice(&9u32.to_le_bytes());
        memory.write_bytes(0x10000, &plane).unwrap();
        let words = read_srv_fields(&memory, 0x10000, 5, false).unwrap();
        assert_eq!(words, [7, 1, 0, 0, 9]);
        // Texture3D defines two words; the trailing words stay zero.
        let mut cube = [0u8; 32];
        cube[16..20].copy_from_slice(&9u32.to_le_bytes());
        cube[20..24].copy_from_slice(&2u32.to_le_bytes());
        cube[24..28].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        memory.write_bytes(0x10100, &cube).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 8, false).unwrap(),
            [9, 2, 0, 0, 0]
        );
        // Raytracing acceleration structures carry an eight-byte GPU address.
        let mut accel = [0u8; 32];
        accel[16..24].copy_from_slice(&0x1234u64.to_le_bytes());
        memory.write_bytes(0x10200, &accel).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10200, 11, false).unwrap()[..2],
            [0x1234, 0]
        );
    }

    #[test]
    fn phoenix_cxxxix_shader_container_and_fingerprint_diagnostics() {
        assert_eq!(shader_container_kind(b"XR2S-payload"), "XR2S");
        assert_eq!(shader_container_kind(b"DXBC-payload"), "DXBC");
        assert_eq!(shader_container_kind(b"DXIL-payload"), "DXIL");
        assert_eq!(shader_container_kind(b"abcd-payload"), "unknown");
        assert_eq!(shader_fingerprint(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(shader_fingerprint(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(
            shader_fingerprint(b"x9-varying-vs"),
            shader_fingerprint(b"x9-varying-vs\0")
        );
    }

    #[test]
    fn phoenix_cxxxii_desktop_and_opt_in_packed_srv_offsets() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut desktop = [0u8; 40];
        desktop[12..16].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        desktop[16..20].copy_from_slice(&2u32.to_le_bytes());
        desktop[20..24].copy_from_slice(&3u32.to_le_bytes());
        memory.write_bytes(0x10000, &desktop).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10000, 4, false).unwrap()[..2],
            [2, 3]
        );
        assert!(read_srv_fields(&memory, 0x10000, 4, true).is_err());
        let mut packed = [0u8; 32];
        packed[12..16].copy_from_slice(&4u32.to_le_bytes());
        packed[16..20].copy_from_slice(&5u32.to_le_bytes());
        memory.write_bytes(0x10100, &packed).unwrap();
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 3, true).unwrap()[..2],
            [4, 5]
        );
        // The expanded desktop table reads Texture1DArray at byte 16 as well;
        // dimension 3 remains the packed-layout Texture2D spelling.
        assert_eq!(
            read_srv_fields(&memory, 0x10100, 3, false).unwrap()[..2],
            [5, 0]
        );
        assert!(read_srv_fields(&memory, 0x10100, 12, false).is_err());
    }

    #[test]
    fn phoenix_cxxx_guest_rtv_dsv_ranges_and_desktop_heap() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000, 0x20000, 0x21000, 0x22000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let vt = [0u64; 11];
        for (ty, base) in [(2u32, 0x20000u64), (3, 0x21000)] {
            let mut raw = [0u8; 32];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&64u32.to_le_bytes());
            raw[16..24].copy_from_slice(&base.to_le_bytes());
            raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &vt,
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                0
            );
            let heap = memory.read_u64(args.r9).unwrap();
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvCpuStart",
                    &mut memory,
                    [heap, 0x10110, 0, 0]
                ),
                0x10110
            );
            assert_eq!(memory.read_u64(0x10110).unwrap(), base);
            assert_eq!(
                rtv_slot(&objects.lock().unwrap(), base + 63 * RTV_INCREMENT),
                Some((heap, 63))
            );
            assert_eq!(
                rtv_slot(&objects.lock().unwrap(), base + 64 * RTV_INCREMENT),
                None
            );
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    "RtvIncrement",
                    &mut memory,
                    [device, ty as u64, 0, 0]
                ),
                32
            );
            assert_eq!(
                call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
                0
            );
        }
        let mut shader_desc = [0u8; 32];
        shader_desc[4..8].copy_from_slice(&64u32.to_le_bytes());
        shader_desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        shader_desc[16..24].copy_from_slice(&0x22000u64.to_le_bytes());
        shader_desc[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(args.rdx, &shader_desc).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            0
        );
        let shader_heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "RtvCpuStart",
                &mut memory,
                [shader_heap, 0x10110, 0, 0]
            ),
            0x10110
        );
        assert_eq!(memory.read_u64(0x10110).unwrap(), 0x22000);
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "HeapGpuStart",
                &mut memory,
                [shader_heap, 0x10118, 0, 0]
            ),
            0x10118
        );
        assert_ne!(memory.read_u64(0x10118).unwrap() & (1 << 63), 0);
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, 0x22000 + 63 * 32)
                .unwrap()
                .1,
            63
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [shader_heap, 0, 0, 0]
            ),
            0
        );
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&100_000u32.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(args.r9).unwrap();
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&heap)
                .unwrap()
                .rtv
                .as_ref()
                .unwrap()
                .slots
                .len(),
            100_000
        );
        let first_base = objects
            .lock()
            .unwrap()
            .0
            .get(&heap)
            .unwrap()
            .rtv
            .as_ref()
            .unwrap()
            .base;
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &vt,
                &args,
                &mut memory,
                HeapLayout::Standard16
            )
            .unwrap(),
            0
        );
        let second = memory.read_u64(args.r9).unwrap();
        let second_base = objects
            .lock()
            .unwrap()
            .0
            .get(&second)
            .unwrap()
            .rtv
            .as_ref()
            .unwrap()
            .base;
        assert!(second_base >= first_base + 100_000 * RTV_INCREMENT);
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [second, 0, 0, 0]
            ),
            0
        );
        assert_eq!(
            call(&registry, PRIVATE, "Release", &mut memory, [heap, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "Release",
                &mut memory,
                [device, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn phoenix_cxxx_invalid_ranges_and_overflow() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for base in [0x8000, 0x10000] {
            memory
                .map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let args = Win64Args {
            rcx: memory.read_u64(0x10100).unwrap(),
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let mut raw = [0u8; 32];
        raw[0..4].copy_from_slice(&2u32.to_le_bytes());
        raw[4..8].copy_from_slice(&64u32.to_le_bytes());
        raw[24..32].copy_from_slice(&2048u64.to_le_bytes());
        for base in [0x20000u64, u64::MAX - 31, 0x10001] {
            raw[16..24].copy_from_slice(&base.to_le_bytes());
            memory.write_bytes(args.rdx, &raw).unwrap();
            assert_eq!(
                new_rtv_heap_inner(
                    &state,
                    &objects,
                    &[0; 11],
                    &args,
                    &mut memory,
                    HeapLayout::Extended32
                )
                .unwrap(),
                INVALID
            );
            assert_eq!(memory.read_u64(args.r9).unwrap(), 0);
        }
        raw[16..24].copy_from_slice(&0x10000u64.to_le_bytes());
        raw[24..32].copy_from_slice(&32u64.to_le_bytes());
        memory.write_bytes(args.rdx, &raw).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            INVALID
        );
    }

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);

        (binding.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn setup() -> (ImportRegistry, GuestMemory) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));

        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);

        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();

        memory.write_bytes(0x10000, &DEVICE).unwrap();
        memory.write_bytes(0x10020, &QUEUE).unwrap();
        memory.write_bytes(0x10040, &ALLOCATOR).unwrap();
        memory.write_bytes(0x10060, &UNKNOWN).unwrap();

        (registry, memory)
    }

    #[test]
    fn phoenix_cxvii_custom_heap_properties() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let out = 0x10200;
        for (kind, cpu_page) in [(1u64, 1u32), (2, 3), (3, 3)] {
            for args in [[d, out, 1, kind], [out, d, 1, kind]] {
                m.write_bytes(out, &[0xa5; 24]).unwrap();
                assert_eq!(
                    call(&r, PRIVATE, "DeviceGetCustomHeapProperties", &mut m, args),
                    out
                );
                for (i, expected) in [4u32, cpu_page, 1, 1, 1].iter().enumerate() {
                    assert_eq!(m.read_u32(out + i as u64 * 4).unwrap(), *expected);
                }
                assert_eq!(m.read_u32(out + 20).unwrap(), 0xa5a5a5a5);
            }
        }
        let b = r.binding(PRIVATE, "DeviceGetCustomHeapProperties").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        for args in [
            [out, 0x123, 1, 1],
            [d, d, 1, 1],
            [out, d, 2, 1],
            [out, d, 1, 4],
            [d + 8, d, 1, 1],
        ] {
            m.write_bytes(out, &[0x5a; 24]).unwrap();
            assert!(
                (b.handler)(
                    &Win64Args {
                        rcx: args[0],
                        rdx: args[1],
                        r8: args[2],
                        r9: args[3],
                        rsp: 0x8000,
                    },
                    &mut cpu,
                    &mut m
                )
                .is_err()
            );
            assert_eq!(m.read_u32(out).unwrap(), 0x5a5a5a5a);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_device_com_lifetime() {
        let (r, mut m) = setup();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();
        assert_ne!(device, 0);

        let vtable = m.read_u64(device).unwrap();
        assert_ne!(vtable, 0);

        for i in [0u64, 1, 2, 7, 8, 9] {
            assert_ne!(m.read_u64(vtable + i * 8).unwrap(), 0);
        }

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "QueryInterface",
                &mut m,
                [device, 0x10060, 0x10108, 0]
            ),
            0
        );

        assert_eq!(m.read_u64(0x10108).unwrap(), device);

        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [device, 0, 0, 0]), 3);

        for expected in [2, 1, 0] {
            assert_eq!(
                call(&r, PRIVATE, "Release", &mut m, [device, 0, 0, 0]),
                expected
            );
        }
    }

    #[test]
    fn phoenix_cxviii_single_node_queue() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        for ty in [0u32, 2, 3] {
            let desc = 0x10200;
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(desc, &raw).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandQueue",
                    &mut m,
                    [d, desc, 0x10020, 0x10108]
                ),
                0
            );
            let q = m.read_u64(0x10108).unwrap();
            assert_ne!(q, 0);
            for args in [[q, 0x10300, 0, 0], [0x10300, q, 0, 0]] {
                m.write_bytes(0x10300, &[0xa5; 20]).unwrap();
                assert_eq!(call(&r, PRIVATE, "QueueGetDesc", &mut m, args), 0x10300);
                let mut observed = [0u8; 16];
                m.read_bytes(0x10300, &mut observed).unwrap();
                assert_eq!(observed, raw);
                assert_eq!(m.read_u32(0x10310).unwrap(), 0xa5a5a5a5);
            }
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [q, 0, 0, 0]), 0);
            for offset in [4u64, 8, 12] {
                m.write_bytes(desc, &raw).unwrap();
                m.write_u32(desc + offset, 2).unwrap();
                m.write_u64(0x10108, u64::MAX).unwrap();
                assert_eq!(
                    call(
                        &r,
                        PRIVATE,
                        "CreateCommandQueue",
                        &mut m,
                        [d, desc, 0x10020, 0x10108]
                    ),
                    UNSUPPORTED
                );
                assert_eq!(m.read_u64(0x10108).unwrap(), 0);
            }
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_queue_allocator_ownership() {
        let (r, mut m) = setup();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        m.write_bytes(0x10200, &[0; 16]).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [device, 0x10200, 0x10020, 0x10108]
            ),
            0
        );

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [device, 0, 0x10040, 0x10110]
            ),
            0
        );

        let queue = m.read_u64(0x10108).unwrap();
        let allocator = m.read_u64(0x10110).unwrap();

        assert_ne!(queue, 0);
        assert_ne!(allocator, 0);
        assert_ne!(queue, allocator);

        // Children retain the parent device.
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [device, 0, 0, 0]), 2);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [queue, 0, 0, 0]), 0);

        assert_eq!(
            call(&r, PRIVATE, "Release", &mut m, [allocator, 0, 0, 0]),
            0
        );

        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [device, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_device_rejects_unknown_interface() {
        let (r, mut m) = setup();

        m.write_bytes(0x10080, &[0xff; 16]).unwrap();
        m.write_u64(0x10100, u64::MAX).unwrap();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10080, 0x10100]
            ),
            NO_INTERFACE
        );

        assert_eq!(m.read_u64(0x10100).unwrap(), 0);
    }

    #[test]
    fn phoenix_cxix_local_shared_fence() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10020, &QUEUE).unwrap();
        m.write_bytes(0x100c0, &FENCE).unwrap();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            11
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (6, "ObjectSetName"),
            (7, "ChildGetDevice"),
            (8, "FenceCompleted"),
            (9, "FenceSetEvent"),
            (10, "FenceSignal"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        m.write_u64(0x8028, 0x10120).unwrap();
        let mut a = Win64Args {
            rcx: d,
            rdx: 0,
            r8: 1,
            r9: 0x100c0,
            rsp: 0x8000,
        };
        m.write_u64(0x10120, u64::MAX).unwrap();
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        for flags in [2, 3, 4, 8] {
            a.r8 = flags;
            m.write_u64(0x10120, u64::MAX).unwrap();
            assert_eq!(
                cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        }
        a.r8 = 1;
        a.r9 = 0x10020;
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            NO_INTERFACE
        );
        assert_eq!(m.read_u64(0x10120).unwrap(), 0);
        a.r9 = 0x100c0;
        assert_eq!(
            cxix_new_fence_local(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let f = m.read_u64(0x10120).unwrap();
        assert_ne!(f, 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 7, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 7);
        // Slot 12: stable per-fence cell address holding the completed value.
        let cell = call(&r, PRIVATE, "FenceCompletedCell", &mut m, [f, 0, 0, 0]);
        assert_ne!(cell, 0);
        assert_eq!(m.read_u64(cell).unwrap(), 7);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompletedCell", &mut m, [f, 0, 0, 0]),
            cell
        );
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 9, 0]), 0);
        assert_eq!(m.read_u64(cell).unwrap(), 9);
        assert_eq!(call(&r, PRIVATE, "FenceSignal", &mut m, [f, 11, 0, 0]), 0);
        assert_eq!(m.read_u64(cell).unwrap(), 11);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]),
            11
        );
        assert_eq!(m.read_u64(cell).unwrap(), 11);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [f, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [q, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxi_cache_order() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for ty in [0u32, 2] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut desc = [0u8; 16];
            for (i, w) in [ty, 2, 1, 0].iter().enumerate() {
                desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(0x10200, &desc).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            let args = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &args, &mut m, true).unwrap(),
                0
            );
            let list = m.read_u64(0x10110).unwrap();
            m.write_u64(0x8028, 0xffffffffff00).unwrap();
            let (shader, gpu, ctrl) = if ty == 0 {
                (0x700000, 0xc3c0, 0x80020000)
            } else {
                (0x100000, 0xc380, 0x20000)
            };
            let a = Win64Args {
                rcx: list,
                rdx: shader,
                r8: 0,
                r9: 0,
                rsp: 0x8000,
            };
            assert!(cxxi_cache_order(&state, &objects, 132, &a, &m, false).is_err());
            assert!(cxxi_cache_order(&state, &objects, 131, &a, &m, true).is_err());
            assert_eq!(
                cxxi_cache_order(&state, &objects, 132, &a, &m, true).unwrap(),
                0
            );
            let b = Win64Args {
                rcx: list,
                rdx: gpu,
                r8: ctrl,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxxi_cache_order(&state, &objects, 131, &b, &m, true).unwrap(),
                0
            );
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            assert!(cxxi_cache_order(&state, &objects, 132, &a, &m, true).is_err());
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxiii_large_list_pool() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &LIST).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        // Two independently owned pools, using the six-argument Xbox ABI.
        // Close each list before recording another with the same allocator.
        let mut pools: Vec<(u64, Vec<u64>)> = Vec::new();
        for (kind, count) in [(0u32, 512usize), (2u32, 64usize)] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, kind as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut desc = [0u8; 16];
            for (i, w) in [kind, 6, 1, 0].iter().enumerate() {
                desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(0x10200, &desc).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            let a = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            if kind == 2 {
                let wrong = Win64Args {
                    rcx: d,
                    rdx: 0x10200,
                    r8: pools[0].0,
                    r9: 0,
                    rsp: 0x8000,
                };
                assert_eq!(
                    cxx_new_command_list_x(&state, &objects, &vt, &wrong, &mut m, true).unwrap(),
                    INVALID
                );
                assert_eq!(m.read_u64(0x10110).unwrap(), 0);
            }
            let mut lists = Vec::with_capacity(count);
            for i in 0..count {
                assert_eq!(
                    cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                    0,
                    "pool allocation {i}"
                );
                let list = m.read_u64(0x10110).unwrap();
                assert_ne!(list, 0);
                assert_eq!(
                    objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
                    Some(desc)
                );
                assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
                lists.push(list);
            }
            pools.push((alloc, lists));
        }
        assert_eq!(objects.lock().unwrap().0.len(), 579);
        // Verify that all objects remain distinct and can be released normally.
        let unique: std::collections::BTreeSet<_> = pools
            .iter()
            .flat_map(|(_, lists)| lists.iter().copied())
            .collect();
        assert_eq!(unique.len(), 576);
        for (alloc, lists) in pools {
            for list in lists {
                assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            }
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_cxxii_base_list_descriptor() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &LIST).unwrap();
        m.write_bytes(0x100a0, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10108]
            ),
            0
        );
        let alloc = m.read_u64(0x10108).unwrap();
        let mut desc = [0u8; 16];
        for (i, w) in [0u32, 6, 1, 0].iter().enumerate() {
            desc[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        m.write_bytes(0x10200, &desc).unwrap();
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u64(0x8030, 0x10110).unwrap();
        m.write_u64(0x8038, 0xf00).unwrap();
        let a = Win64Args {
            rcx: d,
            rdx: 0x10200,
            r8: alloc,
            r9: 0,
            rsp: 0x8000,
        };
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
            (131, "ListXFlushGpuCacheRange"),
            (132, "ListXFlushShaderCacheRange"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10110).unwrap(), 0);
        m.write_u64(0x8028, 0x100a0).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            UNSUPPORTED
        );
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u32(0x10204, 2).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            NO_INTERFACE
        );
        m.write_bytes(0x10200, &desc).unwrap();
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let list = m.read_u64(0x10110).unwrap();
        assert_ne!(list, 0);
        assert_eq!(
            objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
            Some(desc)
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "QueryInterface",
                &mut m,
                [list, 0x10080, 0x10118, 0]
            ),
            0
        );
        assert_eq!(m.read_u64(0x10118).unwrap(), list);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 1);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v29_reset_x_reparent() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        for (ty, out) in [(0, 0x10108), (0, 0x10110), (2, 0x10118)] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty, 0x10040, out]
                ),
                0
            );
        }
        let old = m.read_u64(0x10108).unwrap();
        let next = m.read_u64(0x10110).unwrap();
        let wrong = m.read_u64(0x10118).unwrap();
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            160
        ];
        for (slot, name) in [(9, "ListClose"), (139, "ListResetX")] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        m.write_bytes(0x10200, &[0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        m.write_u64(0x8028, 0x10080).unwrap();
        m.write_u64(0x8030, 0x10120).unwrap();
        let a = Win64Args {
            rcx: d,
            rdx: 0x10200,
            r8: old,
            r9: 0,
            rsp: 0x8000,
        };
        assert_eq!(
            cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
            0
        );
        let l = m.read_u64(0x10120).unwrap();
        let lv = m.read_u64(l).unwrap();
        assert_eq!(m.read_u64(lv + 139 * 8).unwrap(), vt[139]);
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 0]),
            INVALID
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l, 0, 0, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, wrong, 0, 0]),
            INVALID
        );
        assert_eq!(
            call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 1]),
            UNSUPPORTED
        );
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [old, 0, 0, 0]), 1);
        assert_eq!(call(&r, PRIVATE, "ListResetX", &mut m, [l, next, 0, 0]), 0);
        {
            let o = objects.lock().unwrap();
            assert!(!o.0.contains_key(&old));
            assert_eq!(o.0[&l].parent, Some(next));
            assert_eq!(o.0[&next].references, 2);
        }
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l, 0, 0, 0]), 0);
        for p in [l, next, wrong, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [p, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_cxx_xbox_list_descriptor() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10040, &ALLOCATOR).unwrap();
        m.write_bytes(0x10080, &CXX_LIST_X).unwrap();
        m.write_bytes(0x100a0, &LIST).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let dvt = m.read_u64(d).unwrap();
        assert_ne!(
            m.read_u64(dvt + 12 * 8).unwrap(),
            m.read_u64(dvt + 73 * 8).unwrap()
        );
        assert_eq!(
            m.read_u64(dvt + 73 * 8).unwrap(),
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "CreateCommandListX").unwrap())
        );
        let mut vt = vec![
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, "Unsupported").unwrap());
            133
        ];
        for (slot, name) in [
            (0, "QueryInterface"),
            (1, "AddRef"),
            (2, "Release"),
            (9, "ListClose"),
            (10, "ListReset"),
            (131, "ListXFlushGpuCacheRange"),
            (132, "ListXFlushShaderCacheRange"),
        ] {
            vt[slot] = r
                .dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap());
        }
        for ty in [0u32, 2] {
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommandAllocator",
                    &mut m,
                    [d, ty as u64, 0x10040, 0x10108]
                ),
                0
            );
            let alloc = m.read_u64(0x10108).unwrap();
            let mut raw = [0u8; 16];
            for (i, word) in [ty, 2, 1, 0].iter().enumerate() {
                raw[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            m.write_bytes(0x10200, &raw).unwrap();
            m.write_u64(0x8028, 0x10080).unwrap();
            m.write_u64(0x8030, 0x10110).unwrap();
            // The seventh argument is deliberately unmapped and must not be read.
            m.write_u64(0x8038, 0xf00).unwrap();
            let a = Win64Args {
                rcx: d,
                rdx: 0x10200,
                r8: alloc,
                r9: 0,
                rsp: 0x8000,
            };
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, false).unwrap(),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10110).unwrap(), 0);
            m.write_u32(0x10204, 99).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                UNSUPPORTED
            );
            m.write_bytes(0x10200, &raw).unwrap();
            m.write_u64(0x8028, 0x100a0).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                NO_INTERFACE
            );
            m.write_u64(0x8028, 0x10080).unwrap();
            assert_eq!(
                cxx_new_command_list_x(&state, &objects, &vt, &a, &mut m, true).unwrap(),
                0
            );
            let list = m.read_u64(0x10110).unwrap();
            assert_ne!(list, 0);
            assert_eq!(
                objects.lock().unwrap().0.get(&list).unwrap().cxx_list_desc,
                Some(raw)
            );
            let lv = m.read_u64(list).unwrap();
            assert_eq!(m.read_u64(lv + 132 * 8).unwrap(), vt[132]);
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "QueryInterface",
                    &mut m,
                    [list, 0x10080, 0x10118, 0]
                ),
                0
            );
            assert_eq!(m.read_u64(0x10118).unwrap(), list);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 1);
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [list, 0, 0, 0]), 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_cxxviii_placed_buffer_lifecycle() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for p in [0x8000, 0x10000] {
            m.map_region(p, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.wave48_configure_gpu_va(4).unwrap();
        m.write_u64(0x10000, 3).unwrap();
        assert_eq!(m.cxiv_allocate_pages(0x280, 0x10000, 0x10020), Ok(3));
        let base = m.cxxvi_reserve_placeholder(3 * 65536).unwrap();
        m.cxxvi_split_placeholder(base, 65536).unwrap();
        m.cxxvi_replace_placeholder(base, 65536, 0x8404).unwrap();
        m.cxxvi_replace_placeholder(base + 65536, 2 * 65536, 0x2404)
            .unwrap();
        assert_eq!(m.cxxvii_map_physical_pages(base, 1, 0x10020), Ok(base));
        assert!(!m.cxxviii_is_physical_span(base, 3 * 65536));
        assert_eq!(
            m.cxxvii_map_physical_pages(base + 65536, 2, 0x10028),
            Ok(base + 65536)
        );
        assert!(m.cxxviii_is_physical_span(base, 3 * 65536));
        assert!(!m.cxxviii_is_physical_span(base, 4 * 65536));
        assert!(!m.cxxviii_is_physical_span(0x10000, 16));
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100).unwrap(),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        let dvt = m.read_u64(d).unwrap();
        let tr = |name| {
            r.dynamic_trampolines()
                .expose(r.service_index(PRIVATE, name).unwrap())
        };
        assert_eq!(
            m.read_u64(dvt + 133 * 8).unwrap(),
            tr("CreatePlacedResourceX")
        );
        assert_eq!(m.read_u64(dvt + 132 * 8).unwrap(), tr("Unsupported"));
        let mut raw = [0u8; 64];
        for (i, word) in [
            1u32,
            0,
            0,
            0,
            3 * 65536,
            0,
            1,
            0x10001,
            0,
            1,
            0,
            1,
            0x20004,
            0,
            0,
            0,
        ]
        .iter()
        .enumerate()
        {
            raw[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        m.write_bytes(0x10200, &raw).unwrap();
        m.write_bytes(0x10080, &RESOURCE).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x10080).unwrap();
        m.write_u64(0x8038, 0x10108).unwrap();
        let mut a = Win64Args {
            rcx: d,
            rdx: base,
            r8: 0x10200,
            r9: u32::MAX as u64,
            rsp: 0x8000,
        };
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, false).unwrap(),
            UNSUPPORTED
        );
        a.rdx = base + 65536;
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            INVALID
        );
        a.rdx = base;
        // CXXIX: verify a nonzero substantive field still rejects before
        // resource creation, then admit unspecified ABI padding.
        m.write_u32(0x10200 + 48, 0x20008).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
        m.write_u32(0x10200 + 48, 0x20004).unwrap();
        m.write_u32(0x10200 + 4, 0xa5a5a5a5).unwrap();
        m.write_u32(0x10200 + 52, 0x5a5a5a5a).unwrap();
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            0
        );
        let res = m.read_u64(0x10108).unwrap();
        assert_ne!(res, 0);
        assert_eq!(
            objects
                .lock()
                .unwrap()
                .0
                .get(&res)
                .unwrap()
                .cxxviii_placed_desc,
            Some(raw)
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceGpuVa", &mut m, [res, 0, 0, 0]),
            base
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [res, 0, 0, 0x10110]),
            0
        );
        assert_eq!(m.read_u64(0x10110).unwrap(), base);
        m.write_u64(base + 65536 - 4, 0x123456789abcdef0).unwrap();
        assert_eq!(m.read_u64(base + 65536 - 4).unwrap(), 0x123456789abcdef0);
        assert_eq!(
            call(&r, PRIVATE, "ResourceUnmap", &mut m, [res, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "ResourceGetDesc", &mut m, [res, 0x10300, 0, 0]),
            0x10300
        );
        let mut got = [0u8; 56];
        m.read_bytes(0x10300, &mut got).unwrap();
        assert_eq!(&got[..], &raw[..56]);
        assert_eq!(
            cxxviii_create_placed_resource_x(&state, &objects, &a, &mut m, true).unwrap(),
            INVALID
        );
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [res, 0, 0, 0]), 0);
        assert_eq!(m.read_u64(base + 65536 - 4).unwrap(), 0x123456789abcdef0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v28_allocator_callback_slot() {
        let (r, mut m) = setup();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let a = m.read_u64(0x10110).unwrap();
        let vt = m.read_u64(a).unwrap();
        assert_ne!(m.read_u64(vt + 8 * 8).unwrap(), 0);
        assert_ne!(m.read_u64(vt + 9 * 8).unwrap(), 0);
        assert_ne!(
            m.read_u64(vt + 8 * 8).unwrap(),
            m.read_u64(vt + 9 * 8).unwrap()
        );
        m.map_region(0x20000, 4096, MemoryPermissions::READ_EXECUTE)
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x20000, 0x10080, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x10000, 0, 0]
            ),
            INVALID
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [d, 0x20000, 0, 0]
            ),
            INVALID
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0, 0, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "AllocatorReset", &mut m, [a, 0, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [a, 0, 0, 0]), 0);
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "AllocatorRegisterCallbackX",
                &mut m,
                [a, 0x20000, 0, 0]
            ),
            INVALID
        );
    }

    #[test]
    fn phoenix_command_list_fence_lifecycle() {
        let (r, mut m) = setup();
        m.map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x100a0, &LIST).unwrap();
        m.write_bytes(0x100c0, &FENCE).unwrap();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        // Additional Win64 arguments follow return address and 32-byte shadow space.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        assert_ne!(list, 0);
        assert_ne!(
            call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "ListReset", &mut m, [list, alloc, 0, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x8028, 0x10120).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 3, 0, 0x100c0]),
            0
        );
        let f = m.read_u64(0x10120).unwrap();
        assert_ne!(f, 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 3);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q, f, 7, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "FenceCompleted", &mut m, [f, 0, 0, 0]), 7);
        // Releasing parent and allocator first must not invalidate the list.
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [d, 0, 0, 0]), 3);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [alloc, 0, 0, 0]), 1);
        for ptr in [list, f, q] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert_eq!(call(&r, PRIVATE, "AddRef", &mut m, [d, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_resource_copy_bytes() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        // Both resources are 16-byte buffers, with no special flags.
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&16u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        for (heap, init, out) in [(2, GENERIC_READ, 0x10120), (1, 0x400, 0x10128)] {
            m.write_bytes(0x10400, &[0; 20]).unwrap();
            m.write_u32(0x10400, heap).unwrap();
            m.write_u32(0x1040c, 1).unwrap();
            m.write_u32(0x10410, 1).unwrap();
            m.write_u64(0x8028, u64::from(init)).unwrap();
            m.write_u64(0x8030, 0).unwrap();
            m.write_u64(0x8038, 0x100e0).unwrap();
            m.write_u64(0x8040, out).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateCommittedResource",
                    &mut m,
                    [d, 0x10400, 0, 0x10300]
                ),
                0
            );
        }
        let src = m.read_u64(0x10120).unwrap();
        let dst = m.read_u64(0x10128).unwrap();
        assert_ne!(src, dst);
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [dst, 0, 0, 0x10130]),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10130).unwrap(), 0);
        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [src, 0, 0, 0x10130]),
            0
        );
        let backing = m.read_u64(0x10130).unwrap();
        let payload = *b"Phoenix-copy-123";
        m.write_bytes(backing, &payload).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ResourceUnmap", &mut m, [src, 0, 0, 0]),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 16).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListCopyBuffer", &mut m, [list, dst, 0, src]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x10500, list).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10500, 0]),
            0
        );
        let h = objects.lock().unwrap().0.get(&dst).unwrap().handle;
        assert_eq!(
            state.graphics.lock().unwrap().resource_bytes(h).unwrap(),
            &payload
        );
        for ptr in [list, src, dst, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert_eq!(m.heap_allocation_size(PROCESS_HEAP, backing), None);
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_rtv_clear_pixels() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for at in [0x8000, 0x10000] {
            m.map_region(at, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
            (0x100f0, RTV_HEAP),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&3u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 4).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let target = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let base = m.read_u64(0x10130).unwrap();
        let inc = call(&r, PRIVATE, "RtvIncrement", &mut m, [d, 2, 0, 0]);
        assert_eq!(inc, 32);
        assert_eq!(
            call(&r, PRIVATE, "CreateRtv", &mut m, [d, target, 0, base + inc]),
            0
        );
        for (i, f) in [1.0f32, 0.0, 0.5, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListClearRtv",
                &mut m,
                [list, base + inc, 0x10600, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
        m.write_u64(0x10580, list).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10580, 0]),
            0
        );
        let h = objects.lock().unwrap().0.get(&target).unwrap().handle;
        assert_eq!(
            state.graphics.lock().unwrap().resource_bytes(h).unwrap(),
            [255u8, 0, 128, 255].repeat(12).as_slice()
        );
        for ptr in [list, heap, target, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    // The provider invokes real native Metal work, and no earlier probe image
    // is used as the render output. The probe images are comparison data only.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires explicitly provisioned authored DXIL and native Metal helper"]
    fn phoenix_provisioned_dxil_pixels() {
        use crate::graphics::{GraphicsBackendId, GraphicsError};
        let dir = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_DIR").expect("shader artifact directory"),
        );
        let helper = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_HELPER").expect("native test helper"),
        );
        let io = std::path::PathBuf::from(
            std::env::var_os("XENORA_PHOENIX_DXIL_IO").expect("native test IO directory"),
        );
        let vs = std::fs::read(dir.join("vertex.dxil")).unwrap();
        let red = std::fs::read(dir.join("red.dxil")).unwrap();
        let green = std::fs::read(dir.join("green.dxil")).unwrap();
        let render_dir = dir.clone();
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        state
            .graphics
            .lock()
            .unwrap()
            .set_provisioned_dxil_renderer(
                vec![(vs.clone(), red.clone()), (vs.clone(), green.clone())],
                move |id, (w, h), background| {
                    let err = |e: std::io::Error| GraphicsError::BackendError(e.to_string());
                    let input = io.join("input.rgba");
                    let output = io.join("output.rgba");
                    std::fs::write(&input, background).map_err(err)?;
                    if output.exists() {
                        std::fs::remove_file(&output).map_err(err)?;
                    }
                    let library = match id {
                        0 => "red.metallib",
                        1 => "green.metallib",
                        _ => return Err(GraphicsError::Unsupported("shader id")),
                    };
                    let result = std::process::Command::new(&helper)
                        .arg(render_dir.join("vertex.metallib"))
                        .arg(render_dir.join(library))
                        .arg(w.to_string())
                        .arg(h.to_string())
                        .arg(&input)
                        .arg(&output)
                        .output()
                        .map_err(err)?;
                    if !result.status.success() {
                        return Err(GraphicsError::BackendError(
                            String::from_utf8_lossy(&result.stderr).into_owned(),
                        ));
                    }
                    eprintln!("{}", String::from_utf8_lossy(&result.stdout));
                    std::fs::read(&output).map_err(err)
                },
            )
            .unwrap();
        let mut r = ImportRegistry::new();
        let objects = register_objects(&mut r, &state);
        let mut m = GuestMemory::new();
        for (at, len) in [
            (0x8000, 4096),
            (0x10000, 8192),
            (0x20000, 65536),
            (0x30000, 65536),
            (0x40000, 65536),
        ] {
            m.map_region(at, len, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        for (at, iid) in [
            (0x10000, DEVICE),
            (0x10020, QUEUE),
            (0x10040, ALLOCATOR),
            (0x100a0, LIST),
            (0x100e0, RESOURCE),
            (0x100f0, RTV_HEAP),
            (0x10180, EMPTY_ROOT),
            (0x10190, DXIL_PIPELINE),
        ] {
            m.write_bytes(at, &iid).unwrap();
        }
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10118).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let list = m.read_u64(0x10118).unwrap();
        let root =
            super::super::d3d_root_blob::container(&crate::root_signature_codec::RootSignature {
                static_samplers: vec![],
                version: 1,
                flags: 0,
                parameters: vec![],
            })
            .unwrap();
        m.write_bytes(0x10700, &root).unwrap();
        m.write_u64(0x8028, 0x10180).unwrap();
        m.write_u64(0x8030, 0x10138).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [d, 0, 0x10700, root.len() as u64]
            ),
            0
        );
        let rs = m.read_u64(0x10138).unwrap();
        m.write_bytes(0x20000, &vs).unwrap();
        m.write_bytes(0x30000, &red).unwrap();
        m.write_bytes(0x40000, &green).unwrap();
        let mut psos = Vec::new();
        for (shader, bytes) in [(0x30000, red.as_slice()), (0x40000, green.as_slice())] {
            let mut desc = [0u8; 656];
            for (off, val) in [
                (0, rs),
                (8, 0x20000),
                (16, vs.len() as u64),
                (24, shader),
                (32, bytes.len() as u64),
            ] {
                desc[off..off + 8].copy_from_slice(&val.to_le_bytes());
            }
            for (off, val) in [
                (136, 2u32),
                (140, 1),
                (144, 1),
                (148, 2),
                (152, 1),
                (156, 1),
                (160, 5),
                (448, u32::MAX),
                (452, 3),
                (456, 1),
                (476, 1),
                (500, 1),
                (504, 8),
                (572, 3),
                (576, 1),
                (580, 28),
                (616, 1),
            ] {
                desc[off..off + 4].copy_from_slice(&val.to_le_bytes());
            }
            desc[164] = 15;
            m.write_bytes(0x10800, &desc).unwrap();
            // A mutation in the DXIL cannot select the trusted provisioned shader.
            m.write_bytes(shader, &[0]).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateDxilGraphicsPipeline",
                    &mut m,
                    [d, 0x10800, 0x10190, 0x10140]
                ),
                UNSUPPORTED
            );
            assert_eq!(m.read_u64(0x10140).unwrap(), 0);
            m.write_bytes(shader, bytes).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateDxilGraphicsPipeline",
                    &mut m,
                    [d, 0x10800, 0x10190, 0x10140]
                ),
                0
            );
            psos.push(m.read_u64(0x10140).unwrap());
        }
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&64u64.to_le_bytes());
        desc[24..28].copy_from_slice(&64u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 4).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let target = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let base = m.read_u64(0x10130).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateRtv", &mut m, [d, target, 0, base]),
            0
        );
        for (i, f) in [0.0f32, 0.0, 1.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }
        for (i, f) in [0.0f32, 0.0, 64.0, 64.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10640 + i as u64 * 4, f.to_bits()).unwrap();
        }
        for (i, pso) in psos.iter().copied().enumerate() {
            if i > 0 {
                assert_eq!(
                    call(&r, PRIVATE, "AllocatorReset", &mut m, [alloc, 0, 0, 0]),
                    0
                );
                assert_eq!(
                    call(&r, PRIVATE, "ListReset", &mut m, [list, alloc, 0, 0]),
                    0
                );
            }
            assert_eq!(
                call(&r, PRIVATE, "ListDxilRoot", &mut m, [list, rs, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilPipeline", &mut m, [list, pso, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilTopology", &mut m, [list, 4, 0, 0]),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListViewport", &mut m, [list, 1, 0x10640, 0]),
                0
            );
            m.write_u64(0x8028, 0).unwrap();
            assert_eq!(
                call(&r, PRIVATE, "ListDxilTarget", &mut m, [list, 1, 0x10130, 0]),
                0
            );
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "ListClearRtv",
                    &mut m,
                    [list, base, 0x10600, 0]
                ),
                0
            );
            assert_eq!(
                call(&r, PRIVATE, "ListDxilDraw", &mut m, [list, 3, 1, 0]),
                0
            );
            assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [list, 0, 0, 0]), 0);
            m.write_u64(0x10580, list).unwrap();
            assert_eq!(
                call(&r, PRIVATE, "QueueExecute", &mut m, [q, 1, 0x10580, 0]),
                0
            );
            let h = objects.lock().unwrap().0.get(&target).unwrap().handle;
            let expected =
                std::fs::read(dir.join(if i == 0 { "red.rgba" } else { "green.rgba" })).unwrap();
            let g = state.graphics.lock().unwrap();
            assert_eq!(g.resource_bytes(h).unwrap(), expected.as_slice());
            assert_eq!(g.current_backend_id(), GraphicsBackendId::MetalNative);
            let frame = g.last_presentation.lock().unwrap();
            assert_eq!(frame.draw_count, 1);
            assert_eq!(frame.backend, Some(GraphicsBackendId::MetalNative));
            assert_eq!(frame.pixels, expected);
        }
        for ptr in [list, psos[0], psos[1], rs, heap, target, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    fn setup_with_state() -> (
        Arc<Mutex<Objects>>,
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &DEVICE).unwrap();
        memory.write_bytes(0x10020, &QUEUE).unwrap();
        memory.write_bytes(0x10040, &ALLOCATOR).unwrap();
        memory.write_bytes(0x100a0, &LIST).unwrap();
        memory.write_bytes(0x100c0, &FENCE).unwrap();
        memory.write_bytes(0x100e0, &RESOURCE).unwrap();
        memory.write_bytes(0x100f0, &RTV_HEAP).unwrap();
        (objects, state, registry, memory)
    }

    #[test]
    fn phoenix_v11_allocation2_desc1_stride_and_msaa() {
        let (_, _, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        let mut b = [0u8; 144];
        for (o, v) in [(0, 1u32), (16, 70000), (24, 1), (28, 0x10001), (36, 1)] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (o, v) in [
            (0, 3u32),
            (16, 1),
            (24, 1),
            (28, 0x10001),
            (32, 28),
            (36, 4),
            (48, 1),
        ] {
            b[72 + o..76 + o].copy_from_slice(&v.to_le_bytes());
        }
        m.write_bytes(0x10400, &b).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10500).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10500).unwrap(), 0);
        assert_eq!(m.read_u64(0x10508).unwrap(), 65536);
        assert_eq!(m.read_u64(0x10510).unwrap(), 131072);
        assert_eq!(m.read_u64(0x10518).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10520).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10528).unwrap(), 4194304);
        assert_eq!(m.read_u64(0x10600).unwrap(), 8388608);
        assert_eq!(m.read_u64(0x10608).unwrap(), 4194304);
        // Ordinary MSAA does not consume the opaque final extension word.
        m.write_bytes(0x10400 + 72 + 64, &0x13060770u32.to_le_bytes())
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 8388608);
        // Invalid descriptor is not admitted as a guessed allocation.
        m.write_bytes(0x10400 + 72 + 56, &1u32.to_le_bytes())
            .unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [dev, 0x10600, 1, 2]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), u64::MAX);
        // PHOENIX_V70_ALLOC2_EXT: an ordinary TEXTURE2D desc whose only
        // nonzero extension byte is at offset 63 (word 60) is sized by the
        // standard model instead of returning the failure sentinel the
        // guest asserts on.
        let mut e = [0u8; 72];
        for (o, v) in [
            (0, 3u32),
            (16, 256),
            (24, 256),
            (28, 0x10001),
            (32, 10),
            (36, 1),
        ] {
            e[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        e[63] = 1;
        m.write_bytes(0x10400, &e).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 1]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 524288);
        assert_eq!(m.read_u64(0x10608).unwrap(), 65536);
        // The observed guest desc: 2560x1440, fmt10, words 60/64 set.
        let mut g = e;
        g[16..20].copy_from_slice(&2560u32.to_le_bytes());
        g[24..28].copy_from_slice(&1440u32.to_le_bytes());
        g[64..68].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10400, &g).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "GetResourceAllocationInfo2X",
                &mut m,
                [0x10600, dev, 1, 1]
            ),
            0x10600
        );
        assert_eq!(m.read_u64(0x10600).unwrap(), 2560u64 * 1440 * 8);
        assert_eq!(m.read_u64(0x10608).unwrap(), 65536);
    }

    #[test]
    fn phoenix_cxcv_root_srv_creation() {
        use crate::root_signature_codec::{Binding, Parameter, RootSignature};

        let (_, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        let root = RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: 0,
            parameters: vec![Parameter {
                visibility: 0,
                binding: Binding::Descriptor {
                    kind: 3,
                    register: 0,
                    space: 3,
                    flags: 0,
                },
            }],
        };

        let blob = super::super::d3d_root_blob::container(&root).unwrap();

        m.write_bytes(0x10300, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            0
        );

        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);
    }

    #[test]
    fn phoenix_v10_large_serialized_root_creation() {
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let (_, _, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        m.map_region(0x40000, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let ranges = (0..261u32)
            .map(|i| Range {
                kind: 0,
                count: 1,
                register: i,
                space: 1,
                flags: 1,
                offset: i,
            })
            .collect();
        let root = RootSignature {
            version: 2,
            flags: 0x401,
            parameters: vec![Parameter {
                visibility: 0,
                binding: Binding::Table(ranges),
            }],
            static_samplers: vec![[0, 1, 1, 1, 0, 1, 1, 0, 0, 0x41400000, 0, 2, 0]],
        };
        let blob = super::super::d3d_root_blob::container(&root).unwrap();
        assert!(blob.len() > 4096);
        m.write_bytes(0x40000, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [dev, 1, 0x40000, blob.len() as u64]
            ),
            0
        );
        let handle = m.read_u64(0x10108).unwrap();
        assert_ne!(handle, 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [handle, 0, 0, 0]), 0);
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [dev, 1, 0x40000, 65581]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);
    }

    #[test]
    fn phoenix_cxcvii_mixed_root_signature_creation() {
        use crate::root_signature_codec::{Binding, Parameter, RootSignature};

        let (_, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();

        // The mixed signature the runtime observed: a root SRV descriptor
        // at t0 space 3, two root constants at b500 space 0, and both
        // documented SM 6.6 direct heap-indexing flags enabled.
        let root = RootSignature {
            static_samplers: vec![],
            version: 2,
            flags: crate::graphics::ADMITTED_ROOT_SIGNATURE_FLAGS,
            parameters: vec![
                Parameter {
                    visibility: 0,
                    binding: Binding::Descriptor {
                        kind: 3,
                        register: 0,
                        space: 3,
                        flags: 0,
                    },
                },
                Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 500,
                        space: 0,
                        count: 2,
                    },
                },
            ],
        };

        let blob = super::super::d3d_root_blob::container(&root).unwrap();
        m.write_bytes(0x10300, &blob).unwrap();
        m.write_bytes(0x10400, &EMPTY_ROOT).unwrap();
        m.write_u64(0x8028, 0x10400).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();

        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            0
        );
        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);
        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);

        // V4: the runtime now supplies both IA-only and IA+sampler flags.
        for flags in [0x1, 0x801] {
            let mut admitted = root.clone();
            admitted.flags = flags;
            let blob = super::super::d3d_root_blob::container(&admitted).unwrap();
            m.write_bytes(0x10300, &blob).unwrap();
            m.write_u64(0x8030, 0x10108).unwrap();
            assert_eq!(
                call(
                    &r,
                    PRIVATE,
                    "CreateEmptyRootSignature",
                    &mut m,
                    [device, 1, 0x10300, blob.len() as u64]
                ),
                0
            );
            let object = m.read_u64(0x10108).unwrap();
            assert_ne!(object, 0);
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);
        }

        // A documented flag bit without a runtime observation stays
        // rejected instead of being silently accepted.
        let mut denied = root;
        denied.flags = 0x2; // Unobserved DENY_VERTEX_SHADER_ROOT_ACCESS.
        let blob = super::super::d3d_root_blob::container(&denied).unwrap();
        m.write_bytes(0x10300, &blob).unwrap();
        m.write_u64(0x8030, 0x10108).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateEmptyRootSignature",
                &mut m,
                [device, 1, 0x10300, blob.len() as u64]
            ),
            UNSUPPORTED
        );
    }

    #[test]
    fn phoenix_cxcv_readback_creation_mapping_release() {
        let (objects, _, r, mut m) = setup_with_state();

        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );

        let device = m.read_u64(0x10100).unwrap();

        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 3).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();

        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&19680u64.to_le_bytes());
        desc[24..28].copy_from_slice(&1u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[44..48].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();

        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10108).unwrap();

        // READBACK in COMMON state must fail.
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), 0);

        // READBACK in COPY_DEST state must succeed.
        m.write_u64(0x8028, 0x400).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [device, 0x10400, 0, 0x10300]
            ),
            0
        );

        let object = m.read_u64(0x10108).unwrap();
        assert_ne!(object, 0);

        assert_eq!(
            call(&r, PRIVATE, "ResourceMap", &mut m, [object, 0, 0, 0x10110]),
            0
        );

        let backing = m.read_u64(0x10110).unwrap();
        assert_ne!(backing, 0);

        let mut bytes = vec![0xff; 19680];
        m.read_bytes(backing, &mut bytes).unwrap();
        assert!(bytes.iter().all(|b| *b == 0));

        call(&r, PRIVATE, "ResourceUnmap", &mut m, [object, 0, 0, 0]);

        assert_eq!(call(&r, PRIVATE, "Release", &mut m, [object, 0, 0, 0]), 0);

        assert!(!objects.lock().unwrap().0.contains_key(&object));
        assert!(m.read_u8(backing).is_err());
    }

    #[test]
    fn phoenix_batch1_queue_wait_signal_and_event_completion() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10110]
            ),
            0
        );
        let q1 = m.read_u64(0x10108).unwrap();
        let q2 = m.read_u64(0x10110).unwrap();
        m.write_u64(0x8028, 0x10120).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 1, 0, 0x100c0]),
            0
        );
        let f1 = m.read_u64(0x10120).unwrap();
        m.write_u64(0x8028, 0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateFence", &mut m, [d, 0, 0, 0x100c0]),
            0
        );
        let f2 = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f1, 0, 0, 0]),
            1
        );

        let ev_already = super::super::events::create_event_typed(&state, 0, 0, 1, 0, 0).unwrap();
        let ev_pending = super::super::events::create_event_typed(&state, 0, 0, 1, 0, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 1, ev_already, 0]),
            0
        );
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_already, 0, 0, false)
                .unwrap(),
            0
        );
        assert_eq!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, ev_pending, 0]),
            0
        );
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_pending, 0, 0, false)
                .unwrap(),
            258
        );
        // Invalid event handle and null output must fail cleanly.
        assert_ne!(
            call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, 0xdead, 0]),
            0
        );

        // Cross-queue wait on q2 for f1==2 before signaling q1 makes q2 signal fail;
        // once q1 signals 2, q2 consumes wait and signals f2==5; then f1==3 wakes ev_pending.
        assert_eq!(call(&r, PRIVATE, "QueueWait", &mut m, [q2, f1, 2, 0]), 0);
        assert_ne!(call(&r, PRIVATE, "QueueSignal", &mut m, [q2, f2, 5, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q1, f1, 2, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "QueueSignal", &mut m, [q2, f2, 5, 0]), 0);
        assert_eq!(
            call(&r, PRIVATE, "FenceCompleted", &mut m, [f2, 0, 0, 0]),
            5
        );
        assert_eq!(call(&r, PRIVATE, "FenceSignal", &mut m, [f1, 3, 0, 0]), 0);
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut m, 0, ev_pending, 0, 0, false)
                .unwrap(),
            0
        );
        assert_eq!(call(&r, PRIVATE, "FenceSetEvent", &mut m, [f1, 3, 0, 0]), 0);
        for ptr in [f2, f1, q2, q1, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_batch1_multi_list_execution_and_barriers() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut b2 = [0u8; 64];
        b2[0..4].copy_from_slice(&2u32.to_le_bytes()); // UAV barrier (null = global)
        b2[32..36].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b2[40..48].copy_from_slice(&tex.to_le_bytes());
        b2[52..56].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        b2[56..60].copy_from_slice(&0u32.to_le_bytes()); // PRESENT
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 2, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecute", &mut m, [q, 2, 0x10800, 0]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecute").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert!(err.is_err());
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_1_execute_x_multilist() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut b2 = [0u8; 64];
        b2[0..4].copy_from_slice(&2u32.to_le_bytes()); // UAV barrier (null = global)
        b2[32..36].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b2[40..48].copy_from_slice(&tex.to_le_bytes());
        b2[52..56].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        b2[56..60].copy_from_slice(&0u32.to_le_bytes()); // PRESENT
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 2, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecuteX", &mut m, [q, 2, 0x10800, 1]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert!(err.is_err());
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_2_barrier_multilist() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut observed = [0u8; 32];
        observed[0] = 1;
        observed[4] = 1;
        observed[8..16].copy_from_slice(&0x10600u64.to_le_bytes());
        m.write_bytes(0x10740, &observed).unwrap();
        let args = Win64Args {
            rcx: l2,
            rdx: 1,
            r8: 0x10740,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_2_barrier146(&state, &objects, &args, &m, false).is_err());
        assert_eq!(
            phoenix_v36_2_barrier146(&state, &objects, &args, &m, true).unwrap(),
            0
        );
        let mut b2 = [0u8; 32];
        b2[8..16].copy_from_slice(&tex.to_le_bytes());
        b2[20..24].copy_from_slice(&4u32.to_le_bytes());
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 1, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "QueueExecuteX", &mut m, [q, 2, 0x10800, 1]),
            0
        );
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert!(err.is_err());
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    #[test]
    fn phoenix_v36_3_execute_witness() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandQueue",
                &mut m,
                [d, 0x10200, 0x10020, 0x10108]
            ),
            0
        );
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommandAllocator",
                &mut m,
                [d, 0, 0x10040, 0x10110]
            ),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();

        // Texture2D starts in PRESENT/COMMON (0), not RENDER_TARGET (4).
        let mut desc = [0u8; 56];
        desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x10300, &desc).unwrap();
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 1).unwrap();
        m.write_u32(0x1040c, 1).unwrap();
        m.write_u32(0x10410, 1).unwrap();
        m.write_u64(0x8028, 0).unwrap(); // D3D12_RESOURCE_STATE_COMMON/PRESENT
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x100e0).unwrap();
        m.write_u64(0x8040, 0x10120).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateCommittedResource",
                &mut m,
                [d, 0x10400, 0, 0x10300]
            ),
            0
        );
        let tex = m.read_u64(0x10120).unwrap();
        m.write_bytes(0x10500, &[0; 16]).unwrap();
        m.write_u32(0x10500, 2).unwrap();
        m.write_u32(0x10504, 1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "CreateRtvHeap",
                &mut m,
                [d, 0x10500, 0x100f0, 0x10128]
            ),
            0
        );
        let heap = m.read_u64(0x10128).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "RtvCpuStart", &mut m, [heap, 0x10130, 0, 0]),
            0x10130
        );
        let rtv = m.read_u64(0x10130).unwrap();
        assert_eq!(call(&r, PRIVATE, "CreateRtv", &mut m, [d, tex, 0, rtv]), 0);
        for (i, f) in [0.25f32, 0.5, 0.75, 1.0].into_iter().enumerate() {
            m.write_u32(0x10600 + i as u64 * 4, f.to_bits()).unwrap();
        }

        // Create two command lists: list1 transitions COMMON -> RENDER_TARGET + clears;
        // list2 issues UAV barrier + transitions RENDER_TARGET -> PRESENT.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100a0).unwrap();
        m.write_u64(0x8038, 0x10140).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l1 = m.read_u64(0x10140).unwrap();
        m.write_u64(0x8038, 0x10148).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "CreateCommandList", &mut m, [d, 0, 0, alloc]),
            0
        );
        let l2 = m.read_u64(0x10148).unwrap();

        let mut b1 = [0u8; 32];
        b1[0..4].copy_from_slice(&0u32.to_le_bytes()); // TRANSITION
        b1[8..16].copy_from_slice(&tex.to_le_bytes());
        b1[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        b1[20..24].copy_from_slice(&0u32.to_le_bytes()); // COMMON
        b1[24..28].copy_from_slice(&4u32.to_le_bytes()); // RENDER_TARGET
        m.write_bytes(0x10700, &b1).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l1, 1, 0x10700, 0]
            ),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);

        let mut observed = [0u8; 32];
        observed[0] = 1;
        observed[4] = 1;
        observed[8..16].copy_from_slice(&0x10600u64.to_le_bytes());
        m.write_bytes(0x10740, &observed).unwrap();
        let args = Win64Args {
            rcx: l2,
            rdx: 1,
            r8: 0x10740,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_2_barrier146(&state, &objects, &args, &m, false).is_err());
        assert_eq!(
            phoenix_v36_2_barrier146(&state, &objects, &args, &m, true).unwrap(),
            0
        );
        let mut b2 = [0u8; 32];
        b2[8..16].copy_from_slice(&tex.to_le_bytes());
        b2[20..24].copy_from_slice(&4u32.to_le_bytes());
        m.write_bytes(0x10740, &b2).unwrap();
        assert_eq!(
            call(
                &r,
                PRIVATE,
                "ListResourceBarrier",
                &mut m,
                [l2, 1, 0x10740, 0]
            ),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l2, 0, 0, 0]), 0);

        m.write_u64(0x10800, l1).unwrap();
        m.write_u64(0x10808, l2).unwrap();
        let first = Win64Args {
            rcx: q,
            rdx: 1,
            r8: 0x10800,
            r9: 1,
            rsp: 0x8000,
        };
        let second = Win64Args {
            rcx: q,
            rdx: 1,
            r8: 0x10808,
            r9: 1,
            rsp: 0x8000,
        };
        assert!(phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 3, false).is_err());
        assert!(phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 7, true).is_err());
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            assert_eq!(
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .queue_completion_stats(qh)
                    .unwrap()
                    .submitted,
                0
            );
        }
        assert_eq!(
            phoenix_v36_3_execute_x(&state, &objects, &first, &mut m, 3, true).unwrap(),
            0
        );
        assert_eq!(
            phoenix_v36_3_execute_x(&state, &objects, &second, &mut m, 3, true).unwrap(),
            0
        );
        m.write_u64(0x8028, 0).unwrap();
        {
            let qh = objects.lock().unwrap().0.get(&q).unwrap().handle;
            let th = objects.lock().unwrap().0.get(&tex).unwrap().handle;
            let g = state.graphics.lock().unwrap();
            let stats = g.queue_completion_stats(qh).unwrap();
            assert_eq!(stats.submitted, 2);
            assert_eq!(stats.retired, 2);
            assert_eq!(stats.gpu_completed, 2);
            assert_eq!(g.resource_state(th).unwrap(), ResourceStates::PRESENT);
        }
        // Now verify QueueExecute fails when clearing tex while in PRESENT state.
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call(&r, PRIVATE, "ListClearRtv", &mut m, [l1, rtv, 0x10600, 0]),
            0
        );
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        m.write_u64(0x10800, l1).unwrap();
        let binding = r.binding(PRIVATE, "QueueExecuteX").unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        let err = (binding.handler)(
            &Win64Args {
                rcx: q,
                rdx: 1,
                r8: 0x10800,
                r9: 0,
                rsp: 0x8000,
            },
            &mut cpu,
            &mut m,
        );
        assert!(err.is_err());
        assert_eq!(call(&r, PRIVATE, "ListReset", &mut m, [l1, alloc, 0, 0]), 0);
        assert_eq!(call(&r, PRIVATE, "ListClose", &mut m, [l1, 0, 0, 0]), 0);
        for ptr in [l2, l1, heap, tex, alloc, q, d] {
            assert_eq!(call(&r, PRIVATE, "Release", &mut m, [ptr, 0, 0, 0]), 0);
        }
    }

    fn call_slot(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        obj_ptr: u64,
        slot: usize,
        args: &[u64],
    ) -> Result<u64, ExitReason> {
        let vt_ptr = memory.read_u64(obj_ptr).unwrap();
        let tr = memory.read_u64(vt_ptr + slot as u64 * 8).unwrap();
        let entry = registry.descriptor_at_trampoline(tr).unwrap();
        for (i, val) in args.iter().skip(3).enumerate() {
            memory.write_u64(0x8028 + i as u64 * 8, *val).unwrap();
        }
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (entry.handler)(
            &Win64Args {
                rcx: obj_ptr,
                rdx: args.first().copied().unwrap_or(0),
                r8: args.get(1).copied().unwrap_or(0),
                r9: args.get(2).copied().unwrap_or(0),
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
    }

    #[test]
    fn phoenix_cbv_registers_only_live_guest_backed_gpu_ranges() {
        let (objects, state, registry, mut memory) = setup_with_state();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut memory,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10300, 0).unwrap();
        memory.write_u32(0x10304, 2).unwrap();
        memory.write_u32(0x10308, 0).unwrap();
        memory.write_u32(0x1030c, 0).unwrap();
        assert_eq!(
            call_slot(
                &registry,
                &mut memory,
                device,
                14,
                &[0x10300, 0x100f0, 0x10120]
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(0x10120).unwrap();
        call_slot(&registry, &mut memory, heap, 9, &[0x10400]).unwrap();
        let destination = memory.read_u64(0x10400).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let allocation = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let va = allocation + 0x100;
        memory.write_u64(0x10420, va).unwrap();
        memory.write_u32(0x10428, 256).unwrap();
        memory.write_u32(0x1042c, 0).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10420,
            r8: destination,
            r9: 0,
            rsp: 0x8000,
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &args, &mut memory).unwrap(),
            0
        );
        let device_handle = objects.lock().unwrap().0[&device].handle;
        let (resource, offset) = state
            .graphics
            .lock()
            .unwrap()
            .translate_gpu_address(device_handle, va, 256)
            .unwrap();
        assert_eq!(offset, 0);
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_reference_count(resource)
                >= 1
        );
        let repeat = Win64Args {
            r8: destination + 32,
            ..args
        };
        assert_eq!(
            rtv_method("CreateCbv", &state, &objects, &repeat, &mut memory).unwrap(),
            0
        );
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .translate_gpu_address(device_handle, va, 256)
                .unwrap()
                .0,
            resource
        );
        memory.write_u64(0x10420, va + 128).unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        memory
            .write_u64(0x10420, allocation + 2 * 1024 * 1024)
            .unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        assert!(memory.wave49_release_gpu_va(allocation));
        memory.write_u64(0x10420, va).unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
    }

    #[test]
    fn phoenix_experimental_console_cbv_keeps_128_byte_range() {
        let (objects, state, registry, mut memory) = setup_with_state();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut memory,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10300, 0).unwrap();
        memory.write_u32(0x10304, 2).unwrap();
        memory.write_u32(0x10308, 0).unwrap();
        memory.write_u32(0x1030c, 0).unwrap();
        assert_eq!(
            call_slot(
                &registry,
                &mut memory,
                device,
                14,
                &[0x10300, 0x100f0, 0x10120]
            )
            .unwrap(),
            0
        );
        let heap = memory.read_u64(0x10120).unwrap();
        call_slot(&registry, &mut memory, heap, 9, &[0x10400]).unwrap();
        let destination = memory.read_u64(0x10400).unwrap();
        memory.wave48_configure_gpu_va(4).unwrap();
        let allocation = memory.wave49_commit_gpu_va(2 * 1024 * 1024).unwrap();
        let va = allocation + 0x100;
        memory.write_u64(0x10420, va).unwrap();
        memory.write_u32(0x10428, 128).unwrap();
        memory.write_u32(0x1042c, 0).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10420,
            r8: destination,
            r9: 0,
            rsp: 0x8000,
        };
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        unsafe {
            std::env::set_var("XENORA_EXPERIMENTAL_CONSOLE_CBV128", "1");
        }
        let result = rtv_method("CreateCbv", &state, &objects, &args, &mut memory);
        assert_eq!(result.unwrap(), 0);
        let device_handle = objects.lock().unwrap().0[&device].handle;
        let (resource, offset) = state
            .graphics
            .lock()
            .unwrap()
            .translate_gpu_address(device_handle, va, 128)
            .unwrap();
        assert_eq!(offset, 0);
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_reference_count(resource)
                >= 2
        );
        let other_device = state.graphics.lock().unwrap().create_device().unwrap();
        assert!(
            state
                .graphics
                .lock()
                .unwrap()
                .translate_gpu_address(other_device, va, 128)
                .is_err()
        );
        memory
            .write_u64(0x10420, allocation + 2 * 1024 * 1024)
            .unwrap();
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        memory.write_u64(0x10420, va).unwrap();
        assert!(memory.wave49_release_gpu_va(allocation));
        assert!(rtv_method("CreateCbv", &state, &objects, &args, &mut memory).is_err());
        unsafe {
            std::env::remove_var("XENORA_EXPERIMENTAL_CONSOLE_CBV128");
        }
    }

    #[test]
    fn phoenix_batch3_cbv_srv_uav_sampler_root_tables_and_constants() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 8, &[0x10200, 0x10020, 0x10108]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 9, &[0, 0x10040, 0x10110]).unwrap(),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 12, &[0, 0, alloc, 0, 0x100a0, 0x10118]).unwrap(),
            0
        );
        let list = m.read_u64(0x10118).unwrap();

        // Create staging CBV_SRV_UAV (cpu-only), shader-visible CBV_SRV_UAV, SAMPLER, RTV, DSV heaps.
        let write_heap_desc =
            |mem: &mut GuestMemory, addr: u64, ty: u32, count: u32, flags: u32| {
                mem.write_u32(addr, ty).unwrap();
                mem.write_u32(addr + 4, count).unwrap();
                mem.write_u32(addr + 8, flags).unwrap();
                mem.write_u32(addr + 12, 0).unwrap();
            };
        write_heap_desc(&mut m, 0x10300, 0, 4, 0); // staging CBV_SRV_UAV
        write_heap_desc(&mut m, 0x10320, 0, 4, 1); // shader-visible CBV_SRV_UAV
        write_heap_desc(&mut m, 0x10340, 1, 2, 1); // shader-visible SAMPLER
        write_heap_desc(&mut m, 0x10360, 2, 2, 0); // RTV
        write_heap_desc(&mut m, 0x10380, 3, 2, 0); // DSV
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10300, 0x100f0, 0x10120]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10320, 0x100f0, 0x10128]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10340, 0x100f0, 0x10130]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10360, 0x100f0, 0x10138]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 14, &[0x10380, 0x100f0, 0x10140]).unwrap(),
            0
        );
        let stage_heap = m.read_u64(0x10120).unwrap();
        let gpu_heap = m.read_u64(0x10128).unwrap();
        let samp_heap = m.read_u64(0x10130).unwrap();
        let rtv_heap = m.read_u64(0x10138).unwrap();
        let dsv_heap = m.read_u64(0x10140).unwrap();

        for ty in 0..=3 {
            assert_eq!(call_slot(&r, &mut m, d, 15, &[ty]).unwrap(), 32);
        }
        assert_eq!(
            call_slot(&r, &mut m, stage_heap, 8, &[0x103a0]).unwrap(),
            0x103a0
        );
        assert_eq!(m.read_u32(0x103a0).unwrap(), 0);
        assert_eq!(m.read_u32(0x103a8).unwrap(), 0); // Flags == 0 (CPU-only)
        assert!(call_slot(&r, &mut m, stage_heap, 10, &[0x103c0]).is_err());

        call_slot(&r, &mut m, stage_heap, 9, &[0x10400]).unwrap();
        call_slot(&r, &mut m, gpu_heap, 9, &[0x10408]).unwrap();
        call_slot(&r, &mut m, gpu_heap, 10, &[0x10410]).unwrap();
        call_slot(&r, &mut m, samp_heap, 9, &[0x10418]).unwrap();
        call_slot(&r, &mut m, rtv_heap, 9, &[0x10420]).unwrap();
        call_slot(&r, &mut m, dsv_heap, 9, &[0x10428]).unwrap();
        let stage_cpu = m.read_u64(0x10400).unwrap();
        let gpu_cpu = m.read_u64(0x10408).unwrap();
        let gpu_gpu = m.read_u64(0x10410).unwrap();
        let samp_cpu = m.read_u64(0x10418).unwrap();
        let rtv_cpu = m.read_u64(0x10420).unwrap();
        let dsv_cpu = m.read_u64(0x10428).unwrap();

        // Create Upload VB/CBV buffer, DEFAULT UAV buffer, RTV target, DSV texture.
        let write_upload_buf = |mem: &mut GuestMemory, hp_addr: u64, desc_addr: u64, size: u64| {
            mem.write_bytes(hp_addr, &[0; 20]).unwrap();
            mem.write_u32(hp_addr, 2).unwrap();
            mem.write_bytes(desc_addr, &[0; 56]).unwrap();
            mem.write_u32(desc_addr, 1).unwrap();
            mem.write_u64(desc_addr + 8, 65536).unwrap();
            mem.write_u64(desc_addr + 16, size).unwrap();
            mem.write_u32(desc_addr + 24, 1).unwrap();
            mem.write_u16(desc_addr + 28, 1).unwrap();
            mem.write_u16(desc_addr + 30, 1).unwrap();
            mem.write_u32(desc_addr + 36, 1).unwrap();
            mem.write_u32(desc_addr + 44, 1).unwrap();
        };
        write_upload_buf(&mut m, 0x10480, 0x104a0, 512);
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[
                    0x10480,
                    0,
                    0x104a0,
                    u64::from(GENERIC_READ),
                    0,
                    0x100e0,
                    0x10148
                ]
            )
            .unwrap(),
            0
        );
        let up_buf = m.read_u64(0x10148).unwrap();
        call_slot(&r, &mut m, up_buf, 8, &[0, 0, 0x10500]).unwrap();
        let up_va = m.read_u64(0x10500).unwrap();
        let verts: [[f32; 4]; 3] = [
            [-1.0, 1.0, 0.0, 1.0],
            [3.0, 1.0, 0.0, 1.0],
            [-1.0, -3.0, 0.0, 1.0],
        ];
        let vb_bytes: Vec<u8> = verts
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect();
        m.write_bytes(up_va, &vb_bytes).unwrap();
        call_slot(&r, &mut m, up_buf, 9, &[0, 0]).unwrap();
        let cbv_gpu = call_slot(&r, &mut m, up_buf, 11, &[]).unwrap();

        // Create CBV at staging slot 0, UAV at staging slot 1, then CopyDescriptorsSimple to gpu_heap!
        m.write_u64(0x10520, cbv_gpu + 256).unwrap();
        m.write_u32(0x10528, 256).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 17, &[0x10520, stage_cpu]).unwrap(),
            0
        );

        m.write_bytes(0x10480, &[0; 20]).unwrap();
        m.write_u32(0x10480, 1).unwrap(); // DEFAULT heap
        m.write_u32(0x104a0 + 48, 4).unwrap(); // ALLOW_UNORDERED_ACCESS
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104a0, 8, 0, 0x100e0, 0x10150]
            )
            .unwrap(),
            0
        );
        let uav_buf = m.read_u64(0x10150).unwrap();
        m.write_bytes(0x10540, &[0; 28]).unwrap();
        m.write_u32(0x10540 + 4, 1).unwrap(); // BUFFER
        m.write_u32(0x10540 + 16, 4).unwrap(); // NumElements = 4
        m.write_u32(0x10540 + 20, 16).unwrap(); // Stride = 16
        assert_eq!(
            call_slot(&r, &mut m, d, 19, &[uav_buf, 0, 0x10540, stage_cpu + 32]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 24, &[2, gpu_cpu, stage_cpu, 0]).unwrap(),
            0
        );

        // Create Sampler at samp_heap slot 0.
        m.write_bytes(0x10560, &[0; 52]).unwrap();
        m.write_u32(0x10560 + 4, 3).unwrap();
        m.write_u32(0x10560 + 8, 3).unwrap();
        m.write_u32(0x10560 + 12, 3).unwrap();
        m.write_u32(0x10560 + 48, 100.0f32.to_bits()).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 22, &[0x10560, samp_cpu]).unwrap(),
            0
        );

        // Create RTV (format 28, flags 1) + DSV (format 40, flags 2).
        let mut tdesc = [0u8; 56];
        tdesc[0..4].copy_from_slice(&3u32.to_le_bytes());
        tdesc[16..24].copy_from_slice(&4u64.to_le_bytes());
        tdesc[24..28].copy_from_slice(&4u32.to_le_bytes());
        tdesc[28..30].copy_from_slice(&1u16.to_le_bytes());
        tdesc[30..32].copy_from_slice(&1u16.to_le_bytes());
        tdesc[32..36].copy_from_slice(&28u32.to_le_bytes());
        tdesc[36..40].copy_from_slice(&1u32.to_le_bytes());
        tdesc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x105a0, &tdesc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x105a0, 4, 0, 0x100e0, 0x10158]
            )
            .unwrap(),
            0
        );
        let rtv_tex = m.read_u64(0x10158).unwrap();
        tdesc[32..36].copy_from_slice(&40u32.to_le_bytes()); // D32_FLOAT
        tdesc[48..52].copy_from_slice(&2u32.to_le_bytes()); // ALLOW_DEPTH_STENCIL
        m.write_bytes(0x105e0, &tdesc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x105e0, 0x10, 0, 0x100e0, 0x10160]
            )
            .unwrap(),
            0
        );
        let dsv_tex = m.read_u64(0x10160).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 20, &[rtv_tex, 0, rtv_cpu]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 21, &[dsv_tex, 0, dsv_cpu]).unwrap(),
            0
        );

        // Build root signature with CBV/UAV table (param 0) + 4x 32-bit root constants (param 1).
        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let rs_blob = super::super::d3d_root_blob::container(&RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 0,
                    binding: Binding::Table(vec![
                        Range {
                            kind: 2, // CBV
                            count: 1,
                            register: 0,
                            space: 0,
                            flags: 0,
                            offset: 0,
                        },
                        Range {
                            kind: 1, // UAV
                            count: 1,
                            register: 0,
                            space: 0,
                            flags: 0,
                            offset: 1,
                        },
                    ]),
                },
                Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 0,
                        space: 0,
                        count: 4,
                    },
                },
            ],
        })
        .unwrap();
        m.write_bytes(0x10700, &rs_blob).unwrap();
        m.write_bytes(0x100b0, &EMPTY_ROOT).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                16,
                &[0, 0x10700, rs_blob.len() as u64, 0x100b0, 0x10168]
            )
            .unwrap(),
            0
        );
        let rs = m.read_u64(0x10168).unwrap();

        // Record command list: heaps, root signature, table, root constants [0, 1, 0, 1] -> green!
        m.write_u64(0x10640, gpu_heap).unwrap();
        m.write_u64(0x10648, samp_heap).unwrap();
        call_slot(&r, &mut m, list, 28, &[2, 0x10640]).unwrap();
        call_slot(&r, &mut m, list, 30, &[rs]).unwrap();
        call_slot(&r, &mut m, list, 32, &[0, gpu_gpu]).unwrap();
        for (i, f) in [0.0f32, 1.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10660 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 36, &[1, 4, 0x10660, 0]).unwrap();
        for (i, f) in [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x10680 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 21, &[1, 0x10680]).unwrap();
        m.write_u64(0x106a0, rtv_cpu).unwrap();
        m.write_u64(0x106a8, dsv_cpu).unwrap();
        call_slot(&r, &mut m, list, 46, &[1, 0x106a0, 0, 0x106a8]).unwrap();
        call_slot(
            &r,
            &mut m,
            list,
            47,
            &[dsv_cpu, 1, u64::from(1.0f32.to_bits()), 0, 0],
        )
        .unwrap();
        m.write_u64(0x106b0, cbv_gpu).unwrap();
        m.write_u32(0x106b8, 512).unwrap();
        m.write_u32(0x106bc, 16).unwrap();
        call_slot(&r, &mut m, list, 44, &[0, 1, 0x106b0]).unwrap();
        call_slot(&r, &mut m, list, 12, &[3, 3, 0, 0]).unwrap(); // 3 instances!
        assert_eq!(call_slot(&r, &mut m, list, 9, &[]).unwrap(), 0);
        m.write_u64(0x106c0, list).unwrap();
        assert_eq!(call_slot(&r, &mut m, q, 10, &[1, 0x106c0]).unwrap(), 0);

        let target_h = objects.lock().unwrap().0.get(&rtv_tex).unwrap().handle;
        let uav_h = objects.lock().unwrap().0.get(&uav_buf).unwrap().handle;
        {
            let g = state.graphics.lock().unwrap();
            assert_eq!(
                g.resource_bytes(target_h).unwrap(),
                [0u8, 255, 0, 255].repeat(16).as_slice()
            );
            // Both staging and shader-visible heaps hold UAV refs blocking premature release!
            assert_eq!(g.resource_references(uav_h).descriptors, 2);
        }

        for ptr in [
            list, alloc, rs, samp_heap, gpu_heap, stage_heap, rtv_heap, dsv_heap, uav_buf, up_buf,
            rtv_tex, dsv_tex, q, d,
        ] {
            assert_eq!(call_slot(&r, &mut m, ptr, 2, &[]).unwrap(), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn phoenix_batch3_indexed_instanced_and_mipmaps() {
        let (objects, state, r, mut m) = setup_with_state();
        assert_eq!(
            call(
                &r,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let d = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 8, &[0x10200, 0x10020, 0x10108]).unwrap(),
            0
        );
        assert_eq!(
            call_slot(&r, &mut m, d, 9, &[0, 0x10040, 0x10110]).unwrap(),
            0
        );
        let q = m.read_u64(0x10108).unwrap();
        let alloc = m.read_u64(0x10110).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 12, &[0, 0, alloc, 0, 0x100a0, 0x10118]).unwrap(),
            0
        );
        let list = m.read_u64(0x10118).unwrap();

        // Create SRV + Sampler heaps + RTV heap + target 4x4 + 4x4 mipmapped texture (3 mips!).
        for (idx, (addr, ty, count, flags)) in [
            (0x10300, 0u32, 1u32, 1u32),
            (0x10320, 1, 1, 1),
            (0x10340, 2, 1, 0),
        ]
        .into_iter()
        .enumerate()
        {
            m.write_u32(addr, ty).unwrap();
            m.write_u32(addr + 4, count).unwrap();
            m.write_u32(addr + 8, flags).unwrap();
            m.write_u32(addr + 12, 0).unwrap();
            assert_eq!(
                call_slot(
                    &r,
                    &mut m,
                    d,
                    14,
                    &[addr, 0x100f0, 0x10120 + idx as u64 * 8]
                )
                .unwrap(),
                0
            );
        }
        let srv_heap = m.read_u64(0x10120).unwrap();
        let samp_heap = m.read_u64(0x10128).unwrap();
        let rtv_heap = m.read_u64(0x10130).unwrap();
        call_slot(&r, &mut m, srv_heap, 9, &[0x10380]).unwrap();
        call_slot(&r, &mut m, srv_heap, 10, &[0x10388]).unwrap();
        call_slot(&r, &mut m, samp_heap, 9, &[0x10390]).unwrap();
        call_slot(&r, &mut m, samp_heap, 10, &[0x10398]).unwrap();
        call_slot(&r, &mut m, rtv_heap, 9, &[0x103a0]).unwrap();
        let srv_cpu = m.read_u64(0x10380).unwrap();
        let srv_gpu = m.read_u64(0x10388).unwrap();
        let samp_cpu = m.read_u64(0x10390).unwrap();
        let samp_gpu = m.read_u64(0x10398).unwrap();
        let rtv_cpu = m.read_u64(0x103a0).unwrap();

        // Upload buffer for VB (4 textured verts * 32 = 128), IB (3 * u16 = 6, aligned 16 -> 128..144),
        // and mip1 2x2 green texture (with 256-byte RowPitch starting at offset 256, 512 bytes)!
        m.write_bytes(0x10400, &[0; 20]).unwrap();
        m.write_u32(0x10400, 2).unwrap(); // UPLOAD
        m.write_bytes(0x10420, &[0; 56]).unwrap();
        m.write_u32(0x10420, 1).unwrap(); // BUFFER
        m.write_u64(0x10420 + 8, 65536).unwrap();
        m.write_u64(0x10420 + 16, 1024).unwrap();
        m.write_u32(0x10420 + 24, 1).unwrap();
        m.write_u16(0x10420 + 28, 1).unwrap();
        m.write_u16(0x10420 + 30, 1).unwrap();
        m.write_u32(0x10420 + 36, 1).unwrap();
        m.write_u32(0x10420 + 44, 1).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[
                    0x10400,
                    0,
                    0x10420,
                    u64::from(GENERIC_READ),
                    0,
                    0x100e0,
                    0x10140
                ]
            )
            .unwrap(),
            0
        );
        let up = m.read_u64(0x10140).unwrap();
        call_slot(&r, &mut m, up, 8, &[0, 0, 0x10460]).unwrap();
        let up_cpu = m.read_u64(0x10460).unwrap();
        let verts: [[f32; 8]; 4] = [
            [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0], // skipped via BaseVertexLocation = 1!
            [-1.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
            [3.0, 1.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
            [-1.0, -3.0, 0.0, 1.0, 0.5, 0.5, 0.0, 0.0],
        ];
        m.write_bytes(
            up_cpu,
            &verts
                .into_iter()
                .flatten()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for (i, idx) in [0u16, 1, 2].into_iter().enumerate() {
            m.write_u16(up_cpu + 128 + i as u64 * 2, idx).unwrap();
        }
        // Write mip1 (2x2 green) at offset 256 with RowPitch 256!
        for row in 0..2u64 {
            for col in 0..2u64 {
                m.write_bytes(up_cpu + 256 + row * 256 + col * 4, &[0, 255, 128, 255])
                    .unwrap();
            }
        }
        call_slot(&r, &mut m, up, 9, &[0, 0]).unwrap();
        let up_gpu = call_slot(&r, &mut m, up, 11, &[]).unwrap();

        // Create 4x4 3-mip texture (COPY_DEST = 0x400, flags = 0) and 4x4 target (RENDER_TARGET = 4, flags = 1).
        m.write_bytes(0x10480, &[0; 20]).unwrap();
        m.write_u32(0x10480, 1).unwrap();
        let mut mip_desc = [0u8; 56];
        mip_desc[0..4].copy_from_slice(&3u32.to_le_bytes());
        mip_desc[16..24].copy_from_slice(&4u64.to_le_bytes());
        mip_desc[24..28].copy_from_slice(&4u32.to_le_bytes());
        mip_desc[28..30].copy_from_slice(&1u16.to_le_bytes());
        mip_desc[30..32].copy_from_slice(&3u16.to_le_bytes()); // 3 mips!
        mip_desc[32..36].copy_from_slice(&28u32.to_le_bytes());
        mip_desc[36..40].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x104a0, &mip_desc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104a0, 0x400, 0, 0x100e0, 0x10148]
            )
            .unwrap(),
            0
        );
        let mip_tex = m.read_u64(0x10148).unwrap();

        mip_desc[30..32].copy_from_slice(&1u16.to_le_bytes());
        mip_desc[48..52].copy_from_slice(&1u32.to_le_bytes());
        m.write_bytes(0x104e0, &mip_desc).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                27,
                &[0x10480, 0, 0x104e0, 4, 0, 0x100e0, 0x10150]
            )
            .unwrap(),
            0
        );
        let target = m.read_u64(0x10150).unwrap();
        call_slot(&r, &mut m, d, 20, &[target, 0, rtv_cpu]).unwrap();

        // SRV reading MostDetailedMip = 1, MipLevels = 2!
        let mut srv_desc = [0u8; 32];
        srv_desc[0..4].copy_from_slice(&28u32.to_le_bytes());
        srv_desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        srv_desc[16..20].copy_from_slice(&1u32.to_le_bytes());
        srv_desc[20..24].copy_from_slice(&2u32.to_le_bytes());
        m.write_bytes(0x10520, &srv_desc).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 18, &[mip_tex, 0x10520, srv_cpu]).unwrap(),
            0
        );
        m.write_bytes(0x10540, &[0; 52]).unwrap();
        m.write_u32(0x10540 + 4, 3).unwrap();
        m.write_u32(0x10540 + 8, 3).unwrap();
        m.write_u32(0x10540 + 12, 3).unwrap();
        m.write_u32(0x10540 + 48, 100.0f32.to_bits()).unwrap();
        assert_eq!(
            call_slot(&r, &mut m, d, 22, &[0x10540, samp_cpu]).unwrap(),
            0
        );

        use crate::root_signature_codec::{Binding, Parameter, Range, RootSignature};
        let rs_blob = super::super::d3d_root_blob::container(&RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Range {
                        kind: 0,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    }]),
                },
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Range {
                        kind: 3,
                        count: 1,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    }]),
                },
            ],
        })
        .unwrap();
        m.write_bytes(0x10600, &rs_blob).unwrap();
        m.write_bytes(0x100b0, &EMPTY_ROOT).unwrap();
        assert_eq!(
            call_slot(
                &r,
                &mut m,
                d,
                16,
                &[0, 0x10600, rs_blob.len() as u64, 0x100b0, 0x10158]
            )
            .unwrap(),
            0
        );
        let rs = m.read_u64(0x10158).unwrap();

        // CopyTextureRegion mip 1 from upload -> barrier COPY_DEST -> PIXEL_SHADER_RESOURCE -> indexed draw!
        let mut dst_loc = [0u8; 48];
        dst_loc[0..8].copy_from_slice(&mip_tex.to_le_bytes());
        dst_loc[16..20].copy_from_slice(&1u32.to_le_bytes()); // Mip 1
        let mut src_loc = [0u8; 48];
        src_loc[0..8].copy_from_slice(&up.to_le_bytes());
        src_loc[8..12].copy_from_slice(&1u32.to_le_bytes()); // PlacedFootprint
        src_loc[16..24].copy_from_slice(&256u64.to_le_bytes());
        src_loc[24..28].copy_from_slice(&28u32.to_le_bytes());
        src_loc[28..32].copy_from_slice(&2u32.to_le_bytes());
        src_loc[32..36].copy_from_slice(&2u32.to_le_bytes());
        src_loc[36..40].copy_from_slice(&1u32.to_le_bytes());
        src_loc[40..44].copy_from_slice(&256u32.to_le_bytes());
        m.write_bytes(0x10700, &dst_loc).unwrap();
        m.write_bytes(0x10730, &src_loc).unwrap();
        call_slot(&r, &mut m, list, 16, &[0x10700, 0, 0, 0, 0x10730, 0]).unwrap();

        let mut bar = [0u8; 32];
        bar[8..16].copy_from_slice(&mip_tex.to_le_bytes());
        bar[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        bar[20..24].copy_from_slice(&0x400u32.to_le_bytes());
        bar[24..28].copy_from_slice(&0x80u32.to_le_bytes());
        m.write_bytes(0x10760, &bar).unwrap();
        call_slot(&r, &mut m, list, 26, &[1, 0x10760]).unwrap();

        m.write_u64(0x10780, srv_heap).unwrap();
        m.write_u64(0x10788, samp_heap).unwrap();
        call_slot(&r, &mut m, list, 28, &[2, 0x10780]).unwrap();
        call_slot(&r, &mut m, list, 30, &[rs]).unwrap();
        call_slot(&r, &mut m, list, 32, &[0, srv_gpu]).unwrap();
        call_slot(&r, &mut m, list, 32, &[1, samp_gpu]).unwrap();
        for (i, f) in [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].into_iter().enumerate() {
            m.write_u32(0x107a0 + i as u64 * 4, f.to_bits()).unwrap();
        }
        call_slot(&r, &mut m, list, 21, &[1, 0x107a0]).unwrap();
        m.write_u64(0x107c0, rtv_cpu).unwrap();
        call_slot(&r, &mut m, list, 46, &[1, 0x107c0, 0, 0]).unwrap();
        m.write_u64(0x107d0, up_gpu).unwrap();
        m.write_u32(0x107d8, 128).unwrap();
        m.write_u32(0x107dc, 32).unwrap();
        call_slot(&r, &mut m, list, 44, &[0, 1, 0x107d0]).unwrap();
        m.write_u64(0x107e0, up_gpu + 128).unwrap();
        m.write_u32(0x107e8, 6).unwrap();
        m.write_u32(0x107ec, 57).unwrap(); // R16_UINT
        call_slot(&r, &mut m, list, 43, &[0x107e0]).unwrap();
        call_slot(&r, &mut m, list, 13, &[3, 1, 0, 1, 0]).unwrap(); // BaseVertexLocation = 1!
        assert_eq!(call_slot(&r, &mut m, list, 9, &[]).unwrap(), 0);
        m.write_u64(0x10800, list).unwrap();
        assert_eq!(call_slot(&r, &mut m, q, 10, &[1, 0x10800]).unwrap(), 0);

        let target_h = objects.lock().unwrap().0.get(&target).unwrap().handle;
        assert_eq!(
            state
                .graphics
                .lock()
                .unwrap()
                .resource_bytes(target_h)
                .unwrap(),
            [0u8, 255, 128, 255].repeat(16).as_slice()
        );

        for ptr in [
            list, alloc, rs, samp_heap, srv_heap, rtv_heap, mip_tex, target, up, q, d,
        ] {
            assert_eq!(call_slot(&r, &mut m, ptr, 2, &[]).unwrap(), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }
}

// CLXXI: public D3D12 query-heap creation. Query results are not fabricated;
// command-list query execution is outside this creation/lifetime contract.
const CLXXI_QUERY_HEAP_IID: [u8; 16] = [
    0xae, 0x58, 0x96, 0x0d, 0x45, 0xed, 0x9e, 0x46, 0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4,
];
const CLXXI_MAX_QUERIES: u32 = 65536;
const CLXXI_MAX_TOTAL_QUERIES: usize = 262144;

// Phoenix CLXXIX: public ID3D12CommandSignature ABI.
// Supports validated single-command signatures.
// ExecuteIndirect remains unsupported.

const CLXXIX_SIGNATURE_IID: [u8; 16] = [
    0x7c, 0x79, 0x6a, 0xc3, 0x80, 0xec, 0x0a, 0x4f, 0x89, 0x85, 0xa7, 0xb2, 0x47, 0x50, 0x82, 0xd1,
];

// CLXXX: observed console dispatch-related signature.
// Preserve its original type; execution semantics are not verified.
const CLXXX_CONSOLE_DISPATCH: u32 = 105;

// CLXXXI: public D3D12 mesh dispatch argument.
const CLXXXI_DISPATCH_MESH: u32 = 10;

fn clxxix_command_bytes(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(16), // DRAW
        1 => Some(20), // DRAW_INDEXED
        2 => Some(12), // DISPATCH
        CLXXX_CONSOLE_DISPATCH => Some(12),
        CLXXXI_DISPATCH_MESH => Some(12),
        _ => None,
    }
}

fn clxxix_validate_signature(stride: u32, count: u32, node: u32, kind: u32) -> Result<(), u64> {
    if count == 0 || !matches!(node, 0 | 1) {
        return Err(INVALID);
    }

    // Multi-argument signatures require additional root-binding
    // validation and execution support.
    if count != 1 {
        return Err(UNSUPPORTED);
    }

    if kind == CLXXX_CONSOLE_DISPATCH {
        if stride != 12 || node != 0 {
            return Err(UNSUPPORTED);
        }

        return Ok(());
    }

    let minimum = clxxix_command_bytes(kind).ok_or(UNSUPPORTED)?;

    if stride < minimum || stride % 4 != 0 {
        return Err(INVALID);
    }

    Ok(())
}

fn clxxix_create_command_signature(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let out = a.get(4, m).map_err(ExitReason::MemoryFault)?;

    if a.rdx == 0 || a.r9 == 0 || out == 0 {
        return Ok(INVALID);
    }

    let mut o = objects.lock().map_err(|_| FAULT)?;

    let Some(dev) = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device) else {
        return Ok(INVALID);
    };

    let refs = dev.references;

    let mut raw = [0u8; 24];

    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;

    let stride = read32(&raw, 0);
    let count = read32(&raw, 4);
    let arguments = read64(&raw, 8);
    let node = read32(&raw, 16);

    let out_end = out.checked_add(8).ok_or(FAULT)?;

    let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|end| out < end && p < out_end);

    if overlaps(a.rdx, 24) || overlaps(a.r9, 16) {
        return Ok(INVALID);
    }

    if arguments != 0 {
        let argument_bytes = u64::from(count) * 16;

        if overlaps(arguments, argument_bytes) {
            return Ok(INVALID);
        }
    }

    // Never overwrite another live COM object's storage.
    for &ptr in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, ptr).ok_or(FAULT)?;

        if overlaps(ptr, size as u64) {
            return Ok(INVALID);
        }
    }

    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;

    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;

    let iid = read_iid(m, a.r9)?;

    if iid != Some(CLXXIX_SIGNATURE_IID) && iid != Some(UNKNOWN) {
        return Ok(NO_INTERFACE);
    }

    if arguments == 0 || count == 0 {
        return Ok(INVALID);
    }

    // Only single-command signatures with no root signature
    // dependency are currently admitted.
    if count != 1 || a.r8 != 0 {
        eprintln!(
            "[CLXXIX] unsupported signature count={count} root={:#x}",
            a.r8
        );

        return Ok(UNSUPPORTED);
    }

    // Read the active Type field only.
    // The inactive union and ABI padding need not be initialized.
    let kind = m.read_u32(arguments).map_err(ExitReason::MemoryFault)?;

    eprintln!(
        "[CLXXIX] CreateCommandSignature device={:#x} stride={stride} count={count} type={kind} node={node} arguments={arguments:#x} out={out:#x}",
        a.rcx
    );

    if let Err(hr) = clxxix_validate_signature(stride, count, node, kind) {
        eprintln!("[CLXXIX] signature rejected type={kind} stride={stride} hr={hr:#x}");

        return Ok(hr);
    }

    if kind == CLXXXI_DISPATCH_MESH {
        eprintln!(
            "[CLXXXI] admitted DispatchMesh signature stride={stride} count={count} node={node} execution=unsupported"
        );
    }

    if kind == CLXXX_CONSOLE_DISPATCH {
        eprintln!(
            "[CLXXX] admitted console signature type={kind} stride={stride} node={node} execution=unsupported"
        );
    }

    if refs == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }

    let Some(ptr) = allocate(
        m,
        &mut o,
        Kind::CommandSignature,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };

    o.0.get_mut(&ptr)
        .expect("new command signature")
        .clxxix_signature = Some([stride, kind, node]);

    // Roll back object creation if output publication fails.
    if let Err(error) = m.write_u64(out, ptr) {
        o.0.remove(&ptr);

        o.0.get_mut(&a.rcx).expect("parent device").references -= 1;

        if !m.release_heap_allocation(PROCESS_HEAP, ptr) {
            return Err(FAULT);
        }

        return Err(ExitReason::MemoryFault(error));
    }

    eprintln!(
        "[CLXXIX] command signature created object={ptr:#x} stride={stride} type={kind} execution=unsupported"
    );

    Ok(0)
}

fn clxxi_create_query_heap(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.rdx == 0 || a.r8 == 0 {
        return Ok(INVALID);
    }
    let mut o = objects.lock().map_err(|_| FAULT)?;
    if a.r9 != 0 {
        let end = a.r9.checked_add(8).ok_or(FAULT)?;
        let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|stop| a.r9 < stop && p < end);
        if overlaps(a.rdx, 12) || overlaps(a.r8, 16) {
            return Ok(INVALID);
        }
        // Never clear or publish through another live COM object's storage.
        for &p in o.0.keys() {
            let n = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
            if overlaps(p, n as u64) {
                return Ok(INVALID);
            }
        }
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    let Some(dev) = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    let refs = dev.references;
    let iid = read_iid(m, a.r8)?;
    if iid != Some(CLXXI_QUERY_HEAP_IID) && iid != Some(UNKNOWN) {
        return Ok(NO_INTERFACE);
    }
    let mut raw = [0u8; 12];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let desc = [read32(&raw, 0), read32(&raw, 4), read32(&raw, 8)];
    let [ty, count, node] = desc;
    eprintln!(
        "[CLXXI] CreateQueryHeap device={:#x} type={ty} count={count} node={node:#x} out={:#x}",
        a.rcx, a.r9
    );
    if count == 0 || !matches!(node, 0 | 1) {
        return Ok(INVALID);
    }
    // Public heap types: occlusion, timestamps, pipeline statistics.
    if !matches!(ty, 0..=2) {
        return Ok(UNSUPPORTED);
    }
    if count > CLXXI_MAX_QUERIES {
        return Ok(OUT_OF_MEMORY);
    }
    // NULL output is a documented descriptor-validation probe, not creation.
    if a.r9 == 0 {
        return Ok(1);
    }
    let live: usize =
        o.0.values()
            .filter_map(|x| x.clxxi_query_heap)
            .map(|d| d[1] as usize)
            .sum();
    if live
        .checked_add(count as usize)
        .is_none_or(|n| n > CLXXI_MAX_TOTAL_QUERIES)
        || refs == u32::MAX
    {
        return Ok(OUT_OF_MEMORY);
    }
    let Some(p) = allocate(
        m,
        &mut o,
        Kind::QueryHeap,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    // Keep the validated descriptor and reserved logical slots in the COM
    // object. No query is valid/resolved until a real execution path exists.
    o.0.get_mut(&p).expect("new query heap").clxxi_query_heap = Some(desc);
    if let Err(e) = m.write_u64(a.r9, p) {
        o.0.remove(&p);
        o.0.get_mut(&a.rcx).expect("parent device").references -= 1;
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(FAULT);
        }
        return Err(ExitReason::MemoryFault(e));
    }
    eprintln!(
        "[CLXXI] query heap created object={p:#x} type={ty} count={count} execution=unsupported"
    );
    Ok(0)
}

#[cfg(test)]
mod phoenix_clxxi_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_clxxi_query_heap_lifetime() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        m.write_u32(0x10000, 2).unwrap();
        m.write_u32(0x10004, 32).unwrap();
        m.write_u32(0x10008, 1).unwrap();
        m.write_bytes(0x10020, &CLXXI_QUERY_HEAP_IID).unwrap();
        let mut a = Win64Args {
            rcx: dev,
            rdx: 0x10000,
            r8: 0x10020,
            r9: 0x10040,
            rsp: 0,
        };
        let vt = [0x1234u64; 8];
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            0
        );
        let p = m.read_u64(a.r9).unwrap();
        assert_ne!(p, 0);
        {
            let o = objects.lock().unwrap();
            assert!(o.0[&p].kind == Kind::QueryHeap);
            assert_eq!(o.0[&p].clxxi_query_heap, Some([2, 32, 1]));
            assert_eq!(o.0[&p].parent, Some(dev));
            assert_eq!(o.0[&dev].references, 2);
        }
        a.rcx = p;
        a.rdx = 0x10020;
        a.r8 = 0x10060;
        assert_eq!(query(&objects, &a, &mut m).unwrap(), 0);
        assert_eq!(m.read_u64(0x10060).unwrap(), p);
        assert_eq!(release(&objects, &state, &mut m, p).unwrap(), 1);
        assert_eq!(release(&objects, &state, &mut m, p).unwrap(), 0);
        assert!(!objects.lock().unwrap().0.contains_key(&p));
        assert_eq!(objects.lock().unwrap().0[&dev].references, 1);
        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }

    #[test]
    fn phoenix_clxxi_query_heap_validation() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        m.write_bytes(0x10020, &CLXXI_QUERY_HEAP_IID).unwrap();
        let mut a = Win64Args {
            rcx: dev,
            rdx: 0x10000,
            r8: 0x10020,
            r9: 0x10040,
            rsp: 0,
        };
        let vt = [0x1234u64; 8];
        for (ty, count, node, expected) in [
            (0, 0, 1, INVALID),
            (2, 1, 3, INVALID),
            (4, 1, 1, UNSUPPORTED),
            (0, CLXXI_MAX_QUERIES + 1, 1, OUT_OF_MEMORY),
        ] {
            m.write_u32(0x10000, ty).unwrap();
            m.write_u32(0x10004, count).unwrap();
            m.write_u32(0x10008, node).unwrap();
            assert_eq!(
                clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
                expected
            );
            assert_eq!(m.read_u64(a.r9).unwrap(), 0);
        }
        m.write_u32(0x10000, 0).unwrap();
        m.write_u32(0x10004, 8).unwrap();
        m.write_u32(0x10008, 1).unwrap();
        a.r9 = 0;
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            1
        );
        a.r9 = 0x10000;
        assert_eq!(
            clxxi_create_query_heap(&objects, &vt, &a, &mut m).unwrap(),
            INVALID
        );
        assert_eq!(objects.lock().unwrap().0.len(), 1);
        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }
}

#[cfg(test)]
mod phoenix_clxxv_tests {
    use super::*;

    fn descriptor(format: u32, count: u32, flags: u32, extension: u32) -> [u8; 48] {
        let mut raw = [0u8; 48];

        for (at, value) in [
            (0, format),
            (4, 1),
            (8, 5768),
            (24, count),
            (32, flags),
            (36, extension),
        ] {
            raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }

        raw[40..48].copy_from_slice(&0x20000u64.to_le_bytes());
        raw
    }

    #[test]
    fn phoenix_clxxv_typed_r16_layout() {
        let raw = descriptor(57, 3072, 0, 0);
        assert_eq!(clxxv_parse_r16_srv(&raw), Some((0x20000, 0, 3072)));
        assert!(cxliii_parse_raw_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_raw_layout_preserved() {
        let raw = descriptor(39, 64, 1, 0xffff);
        assert_eq!(cxliii_parse_raw_srv(&raw), Some((0x20000, 0, 64)));
        assert!(clxxv_parse_r16_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_reject_invalid_typed_layouts() {
        for raw in [
            descriptor(57, 0, 0, 0),
            descriptor(57, 3072, 1, 0),
            descriptor(57, 3072, 0, 0xffff),
            descriptor(39, 3072, 0, 0),
        ] {
            assert!(clxxv_parse_r16_srv(&raw).is_none());
        }

        let mut raw = descriptor(57, 3072, 0, 0);
        raw[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(clxxv_parse_r16_srv(&raw).is_none());
    }

    #[test]
    fn phoenix_clxxv_two_byte_element_offset() {
        let mut raw = descriptor(57, 16, 0, 0);
        raw[16..24].copy_from_slice(&3u64.to_le_bytes());

        assert_eq!(clxxv_parse_r16_srv(&raw), Some((0x20000, 6, 16)));
    }
}

#[cfg(test)]
mod phoenix_clxxvi_tests {
    use super::*;

    #[test]
    fn phoenix_clxxvi_contained_typed_view() {
        assert_eq!(
            clxxvi_buffer_relative_offset(0x10000, 65536, 0x12000, 6144, 0, 6144),
            Some(8192)
        );

        assert_eq!(
            clxxvi_buffer_relative_offset(0x10000, 65536, 0x12000, 6144, 6, 32),
            Some(8198)
        );
    }

    #[test]
    fn phoenix_clxxvi_reject_invalid_ranges() {
        for args in [
            (0x10000, 65536, 0xffff, 6144, 0, 6144),
            (0x10000, 65536, 0x1f000, 6144, 0, 6144),
            (0x10000, 65536, 0x12000, 6144, 2, 6144),
            (0x10000, 65536, 0x12000, 0, 0, 0),
            (u64::MAX - 16, 65536, u64::MAX - 8, 8, 0, 8),
        ] {
            assert_eq!(
                clxxvi_buffer_relative_offset(args.0, args.1, args.2, args.3, args.4, args.5),
                None
            );
        }
    }
}

#[cfg(test)]
mod phoenix_clxxix_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn phoenix_clxxix_command_sizes() {
        assert_eq!(clxxix_command_bytes(0), Some(16));
        assert_eq!(clxxix_command_bytes(1), Some(20));
        assert_eq!(clxxix_command_bytes(2), Some(12));
        assert_eq!(clxxix_command_bytes(255), None);
    }

    #[test]
    fn phoenix_clxxix_valid_signatures() {
        assert!(clxxix_validate_signature(16, 1, 0, 0).is_ok());

        assert!(clxxix_validate_signature(20, 1, 0, 1).is_ok());

        assert!(clxxix_validate_signature(16, 1, 0, 2).is_ok());

        assert!(clxxix_validate_signature(12, 1, 1, 2).is_ok());
    }

    #[test]
    fn phoenix_clxxix_invalid_signatures() {
        for (stride, count, node, kind) in [
            (0, 1, 0, 0),
            (12, 1, 0, 0),
            (16, 1, 0, 1),
            (17, 1, 0, 0),
            (16, 0, 0, 0),
            (16, 2, 0, 0),
            (16, 1, 3, 0),
            (16, 1, 0, 255),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, kind).is_err());
        }
    }

    #[test]
    fn phoenix_clxxix_signature_lifecycle() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));

        let mut registry = ImportRegistry::new();

        let objects = register_objects(&mut registry, &state);

        let mut m = GuestMemory::new();

        for base in [0x8000, 0x10000] {
            m.map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }

        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10100,).unwrap(),
            0
        );

        let dev = m.read_u64(0x10100).unwrap();

        // D3D12_COMMAND_SIGNATURE_DESC
        m.write_u32(0x10200, 16).unwrap();
        m.write_u32(0x10204, 1).unwrap();
        m.write_u64(0x10208, 0x10300).unwrap();
        m.write_u32(0x10210, 0).unwrap();

        // DRAW
        m.write_u32(0x10300, 0).unwrap();

        m.write_bytes(0x10400, &CLXXIX_SIGNATURE_IID).unwrap();

        m.write_u64(0x8028, 0x10108).unwrap();

        let a = Win64Args {
            rcx: dev,
            rdx: 0x10200,
            r8: 0,
            r9: 0x10400,
            rsp: 0x8000,
        };

        let vt = [0x1234u64; 8];

        assert_eq!(
            clxxix_create_command_signature(&objects, &vt, &a, &mut m).unwrap(),
            0
        );

        let sig = m.read_u64(0x10108).unwrap();

        assert_ne!(sig, 0);

        {
            let o = objects.lock().unwrap();

            assert!(o.0[&sig].kind == Kind::CommandSignature);

            assert_eq!(o.0[&sig].clxxix_signature, Some([16, 0, 0]));

            assert_eq!(o.0[&sig].parent, Some(dev));

            assert_eq!(o.0[&dev].references, 2);
        }

        let dvt = m.read_u64(dev).unwrap();

        let expected = registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, "CreateCommandSignature")
                .unwrap(),
        );

        assert_eq!(m.read_u64(dvt + 41 * 8).unwrap(), expected);

        assert_eq!(release(&objects, &state, &mut m, sig).unwrap(), 0);

        {
            let o = objects.lock().unwrap();

            assert!(!o.0.contains_key(&sig));
            assert_eq!(o.0[&dev].references, 1);
        }

        assert_eq!(release(&objects, &state, &mut m, dev).unwrap(), 0);
    }
}

#[cfg(test)]
mod phoenix_clxxx_tests {
    use super::*;

    #[test]
    fn phoenix_clxxx_console_signature() {
        assert_eq!(clxxix_command_bytes(CLXXX_CONSOLE_DISPATCH), Some(12));

        assert_eq!(clxxix_validate_signature(12, 1, 0, 105), Ok(()));
    }

    #[test]
    fn phoenix_clxxx_reject_invalid_console_signatures() {
        for (stride, count, node) in [
            (8, 1, 0),
            (16, 1, 0),
            (12, 0, 0),
            (12, 2, 0),
            (12, 1, 1),
            (12, 1, 2),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, 105).is_err());
        }
    }

    #[test]
    fn phoenix_clxxx_standard_signatures_preserved() {
        assert_eq!(clxxix_validate_signature(16, 1, 0, 0), Ok(()));

        assert_eq!(clxxix_validate_signature(20, 1, 0, 1), Ok(()));

        assert_eq!(clxxix_validate_signature(12, 1, 0, 2), Ok(()));

        assert!(clxxix_validate_signature(12, 1, 0, 106).is_err());
    }
}

#[cfg(test)]
mod phoenix_clxxxi_tests {
    use super::*;

    #[test]
    fn phoenix_clxxxi_mesh_argument_size() {
        assert_eq!(clxxix_command_bytes(CLXXXI_DISPATCH_MESH), Some(12));
    }

    #[test]
    fn phoenix_clxxxi_mesh_validation() {
        assert_eq!(clxxix_validate_signature(12, 1, 0, 10), Ok(()));

        assert_eq!(clxxix_validate_signature(16, 1, 0, 10), Ok(()));

        for (stride, count, node) in [
            (0, 1, 0),
            (8, 1, 0),
            (13, 1, 0),
            (12, 0, 0),
            (12, 2, 0),
            (12, 1, 3),
        ] {
            assert!(clxxix_validate_signature(stride, count, node, 10).is_err());
        }
    }

    #[test]
    fn phoenix_clxxxi_previous_contracts() {
        for (stride, kind) in [(16, 0), (20, 1), (12, 2), (12, 105)] {
            assert_eq!(clxxix_validate_signature(stride, 1, 0, kind), Ok(()));
        }
    }
}

#[derive(Default)]
struct ClxxxviPagePools {
    next_handle: u64,
    pools: BTreeMap<u64, (u64, u64)>,
}

impl ClxxxviPagePools {
    fn clxxxvi_register_page_pool(
        &mut self,
        memory: &mut GuestMemory,
        base: u64,
        pages: u32,
        out: u64,
    ) -> Result<u64, u64> {
        const PAGE: u64 = 65536;
        const MAX_POOLS: usize = 128;

        if base == 0 || base % PAGE != 0 || pages == 0 || pages > 262144 || out == 0 || out % 8 != 0
        {
            return Err(INVALID);
        }

        let size = u64::from(pages).checked_mul(PAGE).ok_or(INVALID)?;

        let end = base.checked_add(size).ok_or(INVALID)?;

        let out_end = out.checked_add(8).ok_or(INVALID)?;

        // Never overwrite pool backing with its output handle.
        if out < end && base < out_end {
            return Err(INVALID);
        }

        // Require actual mapped physical backing.
        // Ordinary heap allocations are insufficient.
        if !memory.cxxviii_is_physical_span(base, size) {
            return Err(INVALID);
        }

        if memory.check_write(out, 8).is_err() {
            return Err(INVALID);
        }

        // Duplicate and overlapping pool registration
        // semantics remain unsupported.
        if self.pools.values().any(|&(lo, hi)| base < hi && lo < end) {
            return Err(INVALID);
        }

        if self.pools.len() >= MAX_POOLS {
            return Err(OUT_OF_MEMORY);
        }

        let handle = self.next_handle.checked_add(1).ok_or(OUT_OF_MEMORY)?;

        // Publish only after all validation succeeds.
        memory.write_u64(out, handle).map_err(|_| INVALID)?;

        self.pools.insert(handle, (base, end));
        self.next_handle = handle;

        Ok(handle)
    }
}

#[cfg(test)]
mod phoenix_clxxxvi_tests {
    use super::*;

    fn setup() -> (GuestMemory, u64) {
        let mut m = GuestMemory::new();

        m.wave48_configure_gpu_va(4).unwrap();

        m.map_region(0x100000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        m.write_u64(0x100000, 2).unwrap();

        assert_eq!(m.cxiv_allocate_pages(0x280, 0x100000, 0x100008,), Ok(2));

        let base = m.cxxvi_reserve_placeholder(131072).unwrap();

        m.cxxvi_replace_placeholder(base, 131072, 0x2004).unwrap();

        m.cxxvii_map_physical_pages(base, 2, 0x100008).unwrap();

        (m, base)
    }

    #[test]
    fn phoenix_clxxxvi_register() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        let handle = pools
            .clxxxvi_register_page_pool(&mut m, base, 2, 0x100100)
            .unwrap();

        assert_ne!(handle, 0);

        assert_eq!(m.read_u64(0x100100), Ok(handle));

        assert_eq!(pools.pools.get(&handle), Some(&(base, base + 131072)));
    }

    #[test]
    fn phoenix_clxxxvi_invalid_requests() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        m.write_u64(0x100100, 0xfeedface).unwrap();

        for (address, pages, out) in [
            (0, 2, 0x100100),
            (base + 1, 2, 0x100100),
            (base, 0, 0x100100),
            (base, 3, 0x100100),
            (base, 2, 0),
            (base, 2, 0x100101),
            (base, 2, base),
            (0x100000, 1, 0x100100),
        ] {
            assert!(
                pools
                    .clxxxvi_register_page_pool(&mut m, address, pages, out,)
                    .is_err()
            );
        }

        assert!(pools.pools.is_empty());
        assert_eq!(pools.next_handle, 0);

        assert_eq!(m.read_u64(0x100100), Ok(0xfeedface));
    }

    #[test]
    fn phoenix_clxxxvi_unique_handles() {
        let (mut m, base) = setup();
        let mut pools = ClxxxviPagePools::default();

        let first = pools
            .clxxxvi_register_page_pool(&mut m, base, 1, 0x100100)
            .unwrap();

        let second = pools
            .clxxxvi_register_page_pool(&mut m, base + 65536, 1, 0x100108)
            .unwrap();

        assert_ne!(first, second);

        assert!(
            pools
                .clxxxvi_register_page_pool(&mut m, base, 2, 0x100110,)
                .is_err()
        );

        assert_eq!(pools.pools.len(), 2);
    }
}

#[cfg(test)]
mod phoenix_slot86_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::graphics::CompiledRdna2Pipeline;
    use crate::memory::MemoryPermissions;
    use xenora_shader::{Architecture, CompileError, GraphicsAbi};

    const VERTEX_CODE: &[u8] = include_bytes!("../../../../fixtures/rdna2/x9-varying-vs.bin");
    const PIXEL_CODE: &[u8] = include_bytes!("../../../../fixtures/rdna2/x9-varying-ps.bin");

    fn call(
        registry: &ImportRegistry,
        module: &str,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        let binding = registry.binding(module, name).unwrap();
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (binding.handler)(
            &Win64Args {
                rcx: args[0],
                rdx: args[1],
                r8: args[2],
                r9: args[3],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    /// Two `D3D12_INPUT_ELEMENT_DESC` records: position then colour, both
    /// `R32G32B32A32_FLOAT` in vertex buffer 0.
    fn input_elements() -> [u8; 64] {
        let mut out = [0u8; 64];
        for (index, offset) in [(0usize, 0u32), (1, 16)] {
            let at = index * 32;
            out[at + 12..at + 16].copy_from_slice(&2u32.to_le_bytes());
            out[at + 16..at + 20].copy_from_slice(&0u32.to_le_bytes());
            out[at + 20..at + 24].copy_from_slice(&offset.to_le_bytes());
        }
        out
    }

    /// Offsets of the shader records in the authored stream.
    ///
    /// Record 0 is the root signature: the type word is at 0 and its
    /// eight-byte payload at 8. Record 1 is the vertex stage: type at 16 and
    /// payload at 24. Record 2 is the pixel stage: type at 40 and payload at
    /// 48.
    const PIXEL_SHADER_TYPE: usize = 40;

    fn pipeline_stream(
        vertex: (u64, u64),
        pixel: (u64, u64),
        input_pointer: u64,
        input_count: u32,
    ) -> Vec<u8> {
        crate::pipeline_stream::PipelineStreamBuilder::new()
            .subobject(
                crate::pipeline_stream::SubobjectKind::RootSignature,
                &crate::pipeline_stream::root_signature_payload(0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::VertexShader,
                &crate::pipeline_stream::shader_payload(vertex.0, vertex.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PixelShader,
                &crate::pipeline_stream::shader_payload(pixel.0, pixel.1),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Blend,
                &crate::pipeline_stream::blend_disabled_payload(&[0xf, 0, 0, 0, 0, 0, 0, 0]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleMask,
                &u32::MAX.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::Rasterizer,
                &crate::pipeline_stream::rasterizer_payload(3, 1, true),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::SampleDesc,
                &crate::pipeline_stream::sample_desc_payload(1, 0),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::InputLayout,
                &crate::pipeline_stream::input_layout_payload(input_pointer, input_count),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::PrimitiveTopology,
                &3u32.to_le_bytes(),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::RenderTargetFormats,
                &crate::pipeline_stream::render_target_formats_payload(&[28]),
            )
            .subobject(
                crate::pipeline_stream::SubobjectKind::DepthStencilFormat,
                &0u32.to_le_bytes(),
            )
            .build()
    }

    fn write_blob(memory: &mut GuestMemory, at: u64, bytes: &[u8]) -> u64 {
        memory.write_bytes(at, bytes).unwrap();
        at + bytes.len() as u64
    }

    fn install_backend(state: &ServicesState) {
        state
            .graphics
            .lock()
            .unwrap()
            .set_rdna2_abi_pipeline_backend(
                |vs, ps, abi: &GraphicsAbi| {
                    let compiled = xenora_shader::compile_graphics_with_abi(
                        Architecture::Gfx1030,
                        vs,
                        ps,
                        abi,
                    )
                    .map_err(|error: CompileError| {
                        GraphicsError::BackendError(error.to_string())
                    })?;
                    Ok(CompiledRdna2Pipeline {
                        uses_textures: false,
                        msl: compiled.msl,
                        prepared: None,
                    })
                },
                |_| Err(GraphicsError::Unsupported("test renderer")),
            );
    }

    #[test]
    fn phoenix_v8_compute_extended_abi_clears_output() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        let cs = crate::cci::ContainerBuilder::new()
            .part(*b"TEST", vec![1, 2, 3, 4])
            .build();
        m.write_bytes(0x20800, &cs).unwrap();
        m.write_u64(0x20700, 0).unwrap();
        m.write_u64(0x20708, 0x20800).unwrap();
        m.write_u64(0x20710, cs.len() as u64).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_u64(0x8028, 0x20900).unwrap();
        m.write_u64(0x8030, 0x20920).unwrap();
        let before = objects.lock().unwrap().0.len();
        m.write_u64(0x20920, 0xdeadbeef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineStateX",
                &mut m,
                [dev, 0x20700, 0, 0]
            ),
            0x80004001
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        m.write_u64(0x20920, 0xdeadbeef).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineState",
                &mut m,
                [dev, 0x20700, 0x20900, 0x20920]
            ),
            0x80004001
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        m.write_u64(0x8030, 0x20800).unwrap();
        assert_eq!(
            call(
                &registry,
                PRIVATE,
                "CreateComputePipelineStateX",
                &mut m,
                [dev, 0x20700, 0, 0]
            ),
            INVALID
        );
        assert_eq!(objects.lock().unwrap().0.len(), before);
    }

    #[test]
    fn phoenix_v5_precompiled_cache_returns_failure_without_object() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        assert_eq!(
            call(
                &registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let dev = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        let before = objects.lock().unwrap().0.len();
        for name in [
            "CreatePrecompiledGraphicsPipelineX",
            "CreatePrecompiledComputePipelineX",
        ] {
            m.write_u64(0x20920, 0xdead_beef).unwrap();
            assert_eq!(
                call(
                    &registry,
                    PRIVATE,
                    name,
                    &mut m,
                    [dev, 0x20800, 0x20900, 0x20920]
                ),
                0x8000_4001
            );
            assert_eq!(m.read_u64(0x20920).unwrap(), 0);
            assert_eq!(objects.lock().unwrap().0.len(), before);
            assert_eq!(
                call(&registry, PRIVATE, name, &mut m, [dev, 0x20800, 0x20900, 0]),
                0x8000_4003
            );
        }
    }

    #[test]
    fn slot86_creates_only_executable_pipelines() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        for base in [0x8000u64, 0x10000, 0x20000] {
            m.map_region(base, 0x2000, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x10000, &DEVICE).unwrap();
        m.write_bytes(0x10020, &QUEUE).unwrap();
        assert_eq!(
            call(
                &mut registry,
                DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10000, 0x10100]
            ),
            0
        );
        let device = m.read_u64(0x10100).unwrap();
        m.write_bytes(0x20900, &DXIL_PIPELINE).unwrap();
        m.write_bytes(0x20400, &input_elements()).unwrap();

        // A vertex and a pixel container that carry a native RDNA2 program.
        let vs =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Vertex, 6, VERTEX_CODE, 0, 0);
        let ps =
            crate::cci::build_console_shader(crate::cci::ShaderStage::Pixel, 6, PIXEL_CODE, 0, 0);
        let ps_at = (0x20000 + vs.len() as u64 + 3) & !3;
        write_blob(&mut m, 0x20000, &vs);
        write_blob(&mut m, ps_at, &ps);
        let containers = ((0x20000, vs.len() as u64), (ps_at, ps.len() as u64));

        // Case 1: no explicit-ABI compiler. The containers are valid but the
        // runtime cannot build an executable pipeline, so nothing is created.
        let stream = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        m.write_u64(0x20808, 0x21000).unwrap();
        m.write_u64(0x20920, 0xdead_beef).unwrap();
        let before = objects.lock().unwrap().0.len();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before);

        // Case 2: containers without a native program. The DXIL directory is
        // structurally valid but carries only metadata, so no pipeline exists.
        let metadata = |stage| {
            let xdat = crate::cci::build_xdat(&[(
                crate::cci::FSSM_MAGIC,
                crate::cci::build_fssm(stage, 0, 0),
            )]);
            crate::cci::ContainerBuilder::new()
                .part(*b"DXIL", crate::cci::build_dxil_part(stage, 6, &xdat))
                .build()
        };
        let vs_metadata = metadata(crate::cci::ShaderStage::Vertex);
        let ps_metadata = metadata(crate::cci::ShaderStage::Pixel);
        let vs_at = 0x21800;
        let ps_metadata_at = vs_at + vs_metadata.len() as u64;
        m.write_bytes(vs_at, &vs_metadata).unwrap();
        m.write_bytes(ps_metadata_at, &ps_metadata).unwrap();
        let stream = pipeline_stream(
            (vs_at, vs_metadata.len() as u64),
            (ps_metadata_at, ps_metadata.len() as u64),
            0x20400,
            2,
        );
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            UNSUPPORTED
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before);

        // Case 3: a stream that repeats a subobject is rejected before any
        // shader is read.
        let mut duplicate = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        duplicate[PIXEL_SHADER_TYPE] = 1;
        m.write_bytes(0x21000, &duplicate).unwrap();
        m.write_u64(0x20800, duplicate.len() as u64).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            INVALID
        );
        assert_eq!(m.read_u64(0x20920).unwrap(), 0);
        assert_eq!(objects.lock().unwrap().0.len(), before);

        // Case 4: a wrong IID is not an interface.
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x100c0, 0x20920]
            ),
            NO_INTERFACE
        );

        // Case 5: a null pipeline-state output cannot receive the handle, so
        // creation is refused before the shaders are read.
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0]
            ),
            INVALID
        );
        assert_eq!(objects.lock().unwrap().0.len(), before);

        // Case 6: with the real translator attached the same stream creates an
        // executable pipeline and a COM object that refers to it.
        install_backend(&state);
        let stream = pipeline_stream(containers.0, containers.1, 0x20400, 2);
        m.write_bytes(0x21000, &stream).unwrap();
        m.write_u64(0x20800, stream.len() as u64).unwrap();
        assert_eq!(
            call(
                &mut registry,
                PRIVATE,
                "CreatePipelineStateX",
                &mut m,
                [device, 0x20800, 0x20900, 0x20920]
            ),
            0
        );
        let pointer = m.read_u64(0x20920).unwrap();
        assert_ne!(pointer, 0);
        let (kind, handle) = {
            let objects = objects.lock().unwrap();
            let object = objects.0.get(&pointer).expect("the pipeline object");
            (object.kind, object.handle)
        };
        assert_eq!(kind, Kind::Rdna2Pipeline);
        state
            .graphics
            .lock()
            .unwrap()
            .destroy_rdna2_pipeline(handle)
            .expect("the pipeline was executable");
    }
}

#[cfg(test)]
mod phoenix_allocation_info_tests {
    use super::*;

    #[test]
    fn allocation_info_sizes_r8_arrays_3d_and_buffers_cleanly() {
        let mut r8 = [0u8; 56];
        r8[0..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
        r8[16..24].copy_from_slice(&256u64.to_le_bytes());
        r8[24..28].copy_from_slice(&128u32.to_le_bytes());
        r8[28..30].copy_from_slice(&1u16.to_le_bytes());
        r8[30..32].copy_from_slice(&1u16.to_le_bytes());
        r8[32..36].copy_from_slice(&61u32.to_le_bytes()); // R8_UNORM
        // 256 * 128 * 1 = 32768 -> 64 KiB aligned.
        assert_eq!(resource_desc_size(&r8), 65536);

        // 4 array slices -> 4 * 32768 = 131072.
        r8[28..30].copy_from_slice(&4u16.to_le_bytes());
        assert_eq!(resource_desc_size(&r8), 131072);

        // Buffer > 64 KiB aligns to 64 KiB.
        let mut buf = [0u8; 56];
        buf[0..4].copy_from_slice(&1u32.to_le_bytes());
        buf[16..24].copy_from_slice(&70000u64.to_le_bytes());
        assert_eq!(resource_desc_size(&buf), 131072);
    }
}

// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_FIRST_LIGHT_V19

// PHOENIX_FIRST_LIGHT_V20

// PHOENIX_FIRST_LIGHT_V21

// PHOENIX_FIRST_LIGHT_V22

// PHOENIX_FIRST_LIGHT_V23

// PHOENIX_FIRST_LIGHT_V27

// PHOENIX_FIRST_LIGHT_V28

// PHOENIX_FIRST_LIGHT_V29

// PHOENIX_FIRST_LIGHT_V33 cooperative service polling
// PHOENIX_V35_ORDERED_WAIT: the flag is not a comparison override.
fn phoenix_v35_wait_flags(is32: bool, op: u32, flags: u32, ordered: bool) -> bool {
    (1..=8).contains(&op) && (flags == 0 || (!is32 && flags == 1 && ordered))
}
// PHOENIX_V36_WAIT_FLAGS: the observed legitimate Wait64 call carries flags=1
// with comparison GREATER_EQUAL. The flag bit is unverified console state
// (evidence class U), so it is tolerated only where observed (Wait64, bit 0)
// and the predicate itself is never relaxed. Unknown flags and unknown
// comparisons still fail closed.
fn phoenix_v36_wait_flags(is32: bool, op: u32, flags: u32) -> bool {
    (1..=8).contains(&op) && (flags == 0 || (!is32 && flags == 1))
}
#[cfg(test)]
#[test]
fn phoenix_v36_wait_flag_contract() {
    for op in 1..=8 {
        assert!(phoenix_v36_wait_flags(false, op, 0));
        assert!(phoenix_v36_wait_flags(true, op, 0));
        // The observed Wait64 shape: flags=1 tolerated, predicate untouched.
        assert!(phoenix_v36_wait_flags(false, op, 1));
        // Wait32 keeps the strict rule; other flag values fail closed.
        assert!(!phoenix_v36_wait_flags(true, op, 1));
        assert!(!phoenix_v36_wait_flags(false, op, 2));
        assert!(!phoenix_v36_wait_flags(false, op, u32::MAX));
    }
    for op in [0, 9, u32::MAX] {
        assert!(!phoenix_v36_wait_flags(false, op, 0));
        assert!(!phoenix_v36_wait_flags(false, op, 1));
    }
}
#[cfg(test)]
#[test]
fn phoenix_v35_wait_flag_contract() {
    for op in 1..=8 {
        assert!(phoenix_v35_wait_flags(false, op, 0, false));
        assert!(phoenix_v35_wait_flags(true, op, 0, false));
        assert!(phoenix_v35_wait_flags(false, op, 1, true));
        assert!(!phoenix_v35_wait_flags(false, op, 1, false));
        assert!(!phoenix_v35_wait_flags(true, op, 1, true));
        assert!(!phoenix_v35_wait_flags(false, op, 2, true));
        assert!(!phoenix_v35_wait_flags(false, op, u32::MAX, true));
    }
    for op in [0, 9, u32::MAX] {
        assert!(!phoenix_v35_wait_flags(false, op, 0, true));
        assert!(!phoenix_v35_wait_flags(false, op, 1, true));
    }
}

#[cfg(test)]
#[test]
fn phoenix_v37_0_bgra_allocation() {
    let mut d = [0u8; 72];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (28, 0x10001),
        (32, 87),
        (36, 1),
        (48, 0x00300001),
        (64, 1),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(
        phoenix_v367_a8_allocation(&d, true),
        Some((16777216, 65536))
    );
    assert!(phoenix_v367_a8_allocation(&d, false).is_none());
    let mut raw = [0u8; 64];
    raw[..56].copy_from_slice(&d[..56]);
    let mut cv = [0u8; 20];
    cv[..4].copy_from_slice(&87u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&raw, &cv, 6),
        Some((16777216, false))
    );
    cv[..4].copy_from_slice(&65u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&raw, &cv, 6).is_none());
    d[64..68].copy_from_slice(&2u32.to_le_bytes());
    assert!(phoenix_v367_a8_allocation(&d, true).is_none());
}

// PHOENIX_V48_VERTEX_FETCH
fn phoenix_v48_semantic(memory: &GuestMemory, address: u64) -> Result<String, &'static str> {
    if address == 0 {
        return Err("V48 null input semantic");
    }
    let mut bytes = Vec::new();
    for i in 0..129u64 {
        let mut one = [0u8; 1];
        memory
            .read_bytes(
                address
                    .checked_add(i)
                    .ok_or("V48 semantic address overflow")?,
                &mut one,
            )
            .map_err(|_| "V48 semantic read")?;
        if one[0] == 0 {
            if bytes.is_empty() {
                return Err("V48 empty semantic");
            }
            return String::from_utf8(bytes)
                .map(|x| x.to_ascii_uppercase())
                .map_err(|_| "V48 semantic text");
        }
        if !one[0].is_ascii_alphanumeric() && one[0] != b'_' {
            return Err("V48 invalid semantic character");
        }
        bytes.push(one[0]);
    }
    Err("V48 semantic too long")
}

fn phoenix_v48_remap_fetch(
    abi: &xenora_shader::GraphicsAbi,
    elements: &[crate::graphics_pipeline::InputElement],
    names: &[String],
    fetched: &[crate::cci::PhoenixV48FetchInput],
) -> Result<xenora_shader::GraphicsAbi, &'static str> {
    if elements.is_empty()
        || elements.len() != names.len()
        || elements.len() != abi.vertex_attributes.len()
        || fetched.is_empty()
        || fetched.len() > elements.len()
    {
        return Err("V49 incomplete fetch/layout mapping");
    }
    let mut remapped = abi.clone();
    let mut seen = std::collections::BTreeSet::new();
    for f in fetched {
        let mut matches = elements
            .iter()
            .zip(names)
            .enumerate()
            .filter(|(_, (e, n))| {
                n.as_str() == f.semantic.as_str() && e.semantic_index == f.semantic_index
            });
        let (i, (e, _)) = matches
            .next()
            .ok_or("V48 fetch semantic absent in input layout")?;
        if matches.next().is_some() || !seen.insert(i) {
            return Err("V48 ambiguous fetch semantic");
        }
        let format = e.vertex_format().map_err(|_| "V48 fetch vertex format")?;
        let component_type = match e.format {
            3 | 7 | 17 | 30 | 42 => 1,
            32 => 2,
            2 | 6 | 16 | 28 | 31 | 41 => 3,
            _ => return Err("V48 fetch component format"),
        };
        let a = &mut remapped.vertex_attributes[i];
        if e.classification != 0
            || e.step_rate != 0
            || format.components() < f.components
            || f.component_type != component_type
            || a.format != format
            || u32::from(a.buffer) != e.slot
            || a.offset != e.offset
        {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V50-LAYOUT] semantic={}:{} layout_format={} layout_components={} shader_type={} shader_components={}",
                    f.semantic,
                    f.semantic_index,
                    e.format,
                    format.components(),
                    f.component_type,
                    f.components
                );
            }
            return Err("V48 fetch input type/layout mismatch");
        } // PHOENIX_V50_SHADER_RESOURCE_RECOVERY
        a.vgpr = f.vgpr;
    }
    // Remove unused shader inputs, but preserve the original stride of
    // every retained stream. Never compact the guest's vertex records.
    remapped.vertex_attributes = remapped
        .vertex_attributes
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| seen.contains(&i).then_some(a))
        .collect();
    let slots: std::collections::BTreeSet<u8> = remapped
        .vertex_attributes
        .iter()
        .map(|a| a.buffer)
        .collect();
    remapped.vertex_buffers.retain(|b| slots.contains(&b.slot));
    xenora_shader::validate_graphics_abi(&remapped).map_err(|_| "V49 remapped graphics ABI")?;
    Ok(remapped)
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_mapping_uses_real_semantics() {
    use crate::{cci::PhoenixV48FetchInput, graphics_pipeline::InputElement};
    use xenora_shader::{GraphicsAbi, InputRate, VertexAttribute, VertexBuffer, VertexFormat};
    let elements = [
        InputElement {
            semantic_index: 0,
            format: 16,
            slot: 0,
            offset: 0,
            classification: 0,
            step_rate: 0,
        },
        InputElement {
            semantic_index: 0,
            format: 28,
            slot: 0,
            offset: 8,
            classification: 0,
            step_rate: 0,
        },
    ];
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 12,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Float32x2,
            },
            VertexAttribute {
                vgpr: 2,
                buffer: 0,
                offset: 8,
                format: VertexFormat::Unorm8x4,
            },
        ],
        ..Default::default()
    };
    let names = [String::from("POSITION"), String::from("COLOR")];
    let plan = [
        PhoenixV48FetchInput {
            semantic: "COLOR".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 8,
            components: 4,
        },
        PhoenixV48FetchInput {
            semantic: "POSITION".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 2,
            components: 2,
        },
    ];
    let x = phoenix_v48_remap_fetch(&abi, &elements, &names, &plan).unwrap();
    assert_eq!(x.vertex_attributes[0].vgpr, 2);
    assert_eq!(x.vertex_attributes[1].vgpr, 8);
    let mut bad = plan.clone();
    bad[1].vgpr = 9;
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
    let mut bad = plan.clone();
    bad[1].semantic = "OTHER".into();
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
    let mut bad = plan.clone();
    bad[1].component_type = 1;
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
}

// PHOENIX_V49_SIGNATURE_RECOVERY
#[cfg(test)]
#[test]
fn phoenix_v49_unused_input_preserves_real_stride() {
    use crate::{cci::PhoenixV48FetchInput, graphics_pipeline::InputElement};
    use xenora_shader::{GraphicsAbi, InputRate, VertexAttribute, VertexBuffer, VertexFormat};
    let elem = |offset, format| InputElement {
        semantic_index: 0,
        format,
        slot: 0,
        offset,
        classification: 0,
        step_rate: 0,
    };
    let elements = [elem(0, 28), elem(4, 16), elem(12, 16)];
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 20,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Unorm8x4,
            },
            VertexAttribute {
                vgpr: 4,
                buffer: 0,
                offset: 4,
                format: VertexFormat::Float32x2,
            },
            VertexAttribute {
                vgpr: 6,
                buffer: 0,
                offset: 12,
                format: VertexFormat::Float32x2,
            },
        ],
        ..Default::default()
    };
    let names = ["UNUSED".into(), "POSITION".into(), "TEXCOORD".into()];
    let plan = [
        PhoenixV48FetchInput {
            semantic: "TEXCOORD".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 8,
            components: 2,
        },
        PhoenixV48FetchInput {
            semantic: "POSITION".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 4,
            components: 2,
        },
    ];
    let out = phoenix_v48_remap_fetch(&abi, &elements, &names, &plan).unwrap();
    assert_eq!(out.vertex_buffers[0].stride, 20);
    assert_eq!(out.vertex_attributes.len(), 2);
    assert_eq!(
        (
            out.vertex_attributes[0].offset,
            out.vertex_attributes[0].vgpr
        ),
        (4, 4)
    );
    assert_eq!(
        (
            out.vertex_attributes[1].offset,
            out.vertex_attributes[1].vgpr
        ),
        (12, 8)
    );
    let mut bad = plan.clone();
    bad[0].semantic = "MISSING".into();
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
}
