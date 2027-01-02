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
            Self::DxilPipeline | Self::Rdna2Pipeline => is_pipeline_iid(iid),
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
/// Every interface a pipeline object answers for, in memory order: the
/// DXIL pipeline IID above plus the three pageable IIDs every device
/// child also answers for (larp `pipeline.rs` `PIPELINE_IIDS` =
/// the DXIL IID + `resource.rs` `PAGEABLE_IIDS`:
/// 63ee58fb-1268-4835-86da-f008ce62f0d6,
/// 905db94b-a00c-4140-9df5-2b64ca9ea357,
/// c4fec28f-7966-4e95-9f94-f431cb56c3b8).
pub(super) const PIPELINE_IIDS: [[u8; 16]; 4] = [
    DXIL_PIPELINE,
    [
        0xfb, 0x58, 0xee, 0x63, 0x68, 0x12, 0x35, 0x48, 0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0,
        0xd6,
    ],
    [
        0x4b, 0xb9, 0x5d, 0x90, 0x0c, 0xa0, 0x40, 0x41, 0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3,
        0x57,
    ],
    [
        0x8f, 0xc2, 0xfe, 0xc4, 0x66, 0x79, 0x95, 0x4e, 0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3,
        0xb8,
    ],
];
pub(super) fn is_pipeline_iid(iid: &[u8; 16]) -> bool {
    PIPELINE_IIDS.contains(iid)
}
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
    /// The list bound a recorded-but-uncompiled pipeline. Draws on this
    /// list are dropped until a compiled pipeline is bound again, so a
    /// previous list's pipeline can never leak into the frame.
    dxil_suppressed: bool,
    /// The list bound more than one render target. Multi-target output is
    /// not translated yet, so its draws are dropped rather than recorded
    /// against a single attachment.
    multi_target: bool,
    cxviii_queue_desc: Option<[u8; 16]>,
    cxx_list_desc: Option<[u8; 16]>,
    cxxviii_placed_desc: Option<[u8; 64]>,
    /// Created through the generic `CreateCommittedResource` path, so its
    /// bytes count against `MAX_TOTAL_RESOURCE_BYTES`.
    pub(super) generic_resource_budgeted: bool,
    clxvi_backing: Option<(u64, u64)>,
    pub(super) dxgi: Option<super::dxgi::DxgiObject>,
}
#[derive(Default)]
pub(super) struct Objects(
    pub(super) BTreeMap<u64, Object>,
    pub(super) u64,
    pub(super) Vec<u64>,
    pub(super) Vec<u64>,
    // Invalidated under the objects lock on cell allocation and final release.
    std::sync::OnceLock<Vec<(GraphicsHandle, u64)>>,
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
    // Publish the vptr last: a concurrent guest reader that observes a
    // nonzero first qword must never see a half-filled (zero-entry) table.
    let write = (|| {
        memory
            .write_bytes(at + 8, &[0u8; HEADER])
            .map_err(ExitReason::MemoryFault)?;
        for (i, entry) in vtable.iter().enumerate() {
            memory
                .write_u64(table + i as u64 * 8, *entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        memory
            .write_u64(at, table)
            .map_err(ExitReason::MemoryFault)?;
        Ok::<_, ExitReason>(())
    })();
    if let Err(error) = write {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        return Err(error);
    }
    // A reused heap base must never clobber a live registered object;
    // refuse the allocation instead of silently replacing it in the map.
    if objects.0.contains_key(&at) {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        return Ok(None);
    }
    // Take the parent reference before publishing the child: on failure
    // the half-built object is freed, not left registered unreachable.
    // checked_add keeps a saturated parent at the cap (refused here)
    // instead of wrapping to zero and freeing it under its holders.
    if let Some(parent) = parent {
        let Some(parent_obj) = objects.0.get_mut(&parent) else {
            memory.release_heap_allocation(PROCESS_HEAP, at);
            return Err(FAULT);
        };
        let Some(next) = parent_obj.references.checked_add(1) else {
            memory.release_heap_allocation(PROCESS_HEAP, at);
            return Ok(None);
        };
        parent_obj.references = next;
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
            dxil_suppressed: false,
            multi_target: false,
            cxviii_queue_desc: None,
            cxx_list_desc: None,
            cxxviii_placed_desc: None,
            generic_resource_budgeted: false,
            clxxi_query_heap: None,
            clxxix_signature: None,
            clxxxvi_page_pools: ClxxxviPagePools::default(),
            clxvi_backing: None,
            phoenix_v28_callback: None,
            dxgi: None,
        },
    );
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
        let mut released_buffers = Vec::new();
        let mut first = true;
        let mut first_remaining = 0u64;
        while let Some(cur) = queue.pop_front() {
            let Some(object) = objects.0.get_mut(&cur) else {
                if first {
                    first_remaining = 0;
                    break;
                }
                // Already released through another path (e.g. a
                // swapchain buffer the guest released before the
                // swapchain): skip it rather than aborting the cascade,
                // which would strand every queued parent reference.
                continue;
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
                Kind::Resource if released_buffers.contains(&cur) => {
                    graphics.release_recorded_buffer(object.handle)
                }
                Kind::Resource if object.cxxviii_placed_desc.is_some()
                        && object.resource.as_ref().is_some_and(|r|
                            r.maps == 0 && matches!(r.dimension, ResourceDimension::Buffer
                                | ResourceDimension::Texture3D | ResourceDimension::Texture1D)) => {
                    graphics.release_placed_resource(object.handle)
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
                        released_buffers.push(buf_ptr);
                        queue.push_back(buf_ptr);
                    }
                    queue.push_back(sc.queue_ptr);
                    graphics.destroy_swapchain(sc_id).map(|_| ())
                }
            }
            .map_err(|error| {
                if object.kind == Kind::Resource {
                    eprintln!(
                        "[graphics-release] object={cur:#x} handle={:?} refs={:?} error={error:?}",
                        object.handle, graphics.resource_references(object.handle)
                    );
                } else if std::env::var_os("XENORA_GRAPHICS_TRACE").is_some() {
                    eprintln!(
                        "[graphics-release] handle={:?} error={error:?}",
                        object.handle
                    );
                }
                FAULT
            })?;
            let parent = object.parent;
            let backing = if object.cxxviii_placed_desc.is_none() {
                object.resource.as_ref().and_then(|r| r.upload)
            } else {
                None
            };
            let descriptor_backing = object.descriptor_backing;
            let fence_completed_cell = object.fence_completed_cell;
            objects.0.remove(&cur);
            if fence_completed_cell.is_some() {
                objects.4.take();
            }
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

// Avoid formatting command records or locking stderr on every submission.
fn command_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_COMMAND_TRACE").is_some_and(|v| v == "1"))
}

macro_rules! trace_command {
    ($($arg:tt)*) => {
        if command_trace_enabled() {
            eprintln!($($arg)*);
        }
    };
}

include!("d3d12_device/device.rs");
include!("d3d12_device/list_create.rs");
include!("d3d12_device/fences.rs");
include!("d3d12_device/barriers.rs");
include!("d3d12_device/lists.rs");
include!("d3d12_device/queues.rs");
include!("d3d12_device/present.rs");
include!("d3d12_device/command_method.rs");
include!("d3d12_device/resources.rs");
include!("d3d12_device/committed.rs");
include!("d3d12_device/heaps.rs");
include!("d3d12_device/views.rs");
include!("d3d12_device/rtv_method.rs");
include!("d3d12_device/root.rs");
include!("d3d12_device/dxil.rs");
include!("d3d12_device/list_batch.rs");
include!("d3d12_device/device_misc.rs");
include!("d3d12_device/alloc.rs");
include!("d3d12_device/queue_create.rs");
include!("d3d12_device/pso.rs");
include!("d3d12_device/register_services.rs");
include!("d3d12_device/register_objects.rs");
include!("d3d12_device/phoenix_iv_tests.rs");
include!("d3d12_device/query_signature.rs");
include!("d3d12_device/page_pools.rs");
include!("d3d12_device/tests_tail.rs");
include!("d3d12_device/helpers_tail.rs");
