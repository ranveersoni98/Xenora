// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest D3D11 device, immediate context and resource interfaces.
//! The public Win64 COM layouts are described in Microsoft Learn's d3d11.h
//! and dxgi.h references.
mod abi;
mod context;
mod device;
mod device_calls;
mod execute;
mod queries;
mod resources;

use super::ServicesState;
use crate::cpu::{CpuState, ExitReason};
use crate::graphics::{CommandListType, GraphicsHandle};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use abi::Interface;
use context::Bindings;
use device::{InputLayout, ShaderObject, StateDesc};
use resources::{Resource, ResourceDesc, Texture2dDesc, ViewDesc};
use std::collections::BTreeMap;
use std::sync::Arc;

const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_POINTER: u64 = 0x8000_4003;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_OUTOFMEMORY: u64 = 0x8007_000e;
const E_FAIL: u64 = 0x8000_4005;
const DXGI_ERROR_INVALID_CALL: u64 = 0x887a_0001;
const DXGI_ERROR_NOT_FOUND: u64 = 0x887a_0002;
const DXGI_ERROR_MORE_DATA: u64 = 0x887a_0003;
const MAX_OBJECTS: usize = 4096;
const MAX_RESOURCE_TOTAL: usize = 128 * 1024 * 1024;
const MAX_PRIVATE_BYTES: usize = 4096;

pub use xenora_dxbc::color_format::ColorFormat;
pub use xenora_dxbc::dimensional_texture::{
    DimensionalTexture, FormattedTexture, FormattedTextureLevel, TextureDimension, TextureLevel,
};
pub use xenora_dxbc::interp::{
    AddressMode, AlphaBlend, BlendState, BorderColor, Compare, CullMode, DepthFormat,
    DepthSampleTexture, Filter, FormattedColor, GraphicsBufferBindings, GraphicsSampler,
    GraphicsSampling, GraphicsStageSampling, GraphicsTexture, GraphicsUavBindings, MrtRasterResult,
    RasterInputs, RasterResult, RasterState, RasterStatistics, StencilFace, StencilOp,
    StencilState, Texture,
};

pub enum Execution<'a> {
    GenerateMips {
        format: ColorFormat,
        width: usize,
        height: usize,
        base: &'a [u8],
        levels: usize,
    },
    Compute {
        source: &'a str,
        constants: &'a [u32],
        structured: &'a [u32],
        initial_uav: &'a [u32],
        group_width: usize,
        groups: usize,
    },
    Compute3d {
        source: &'a str,
        constants: &'a [u32],
        structured: &'a [u32],
        initial_uav: &'a [u32],
        group: [usize; 3],
        groups: [usize; 3],
    },
    ComputeSlots {
        source: &'a str,
        constants: &'a [&'a [u32]; 8],
        structured: &'a [&'a [u32]; 8],
        initial_uavs: &'a [&'a [u32]; 8],
        group: [usize; 3],
        groups: [usize; 3],
    },
    ComputeSampled {
        source: &'a str,
        constants: &'a [&'a [u32]; 8],
        structured: &'a [&'a [u32]; 8],
        initial_uavs: &'a [&'a [u32]; 8],
        group: [usize; 3],
        groups: [usize; 3],
        sampling: &'a GraphicsStageSampling<'a>,
    },
    DrawFormatted {
        source: &'a str,
        instance_count: usize,
        wireframe: bool,
        inputs: &'a RasterInputs<'a>,
        state: &'a RasterState,
        colors: &'a [FormattedColor<'a>],
        stencil: Option<StencilState>,
        sampling: &'a GraphicsSampling<'a>,
        vertex_sampling: Option<&'a GraphicsStageSampling<'a>>,
        buffers: &'a GraphicsBufferBindings<'a>,
        writes_depth: bool,
        depth_bias: Option<(f32, f32, f32)>,
        system_ids: Option<&'a [[u32; 2]]>,
    },
    DrawSlots {
        source: &'a str,
        instance_count: usize,
        wireframe: bool,
        inputs: &'a RasterInputs<'a>,
        state: &'a RasterState,
        additional_colors: &'a [&'a [u8]],
        additional_blends: &'a [BlendState],
        stencil: Option<StencilState>,
        sampling: &'a GraphicsSampling<'a>,
        vertex_sampling: Option<&'a GraphicsStageSampling<'a>>,
        buffers: &'a GraphicsBufferBindings<'a>,
        writes_depth: bool,
        depth_bias: Option<(f32, f32, f32)>,
        system_ids: Option<&'a [[u32; 2]]>,
    },
    DrawWithUavs {
        source: &'a str,
        instance_count: usize,
        inputs: &'a RasterInputs<'a>,
        state: &'a RasterState,
        additional_colors: &'a [&'a [u8]],
        additional_blends: &'a [BlendState],
        formatted: Option<&'a [FormattedColor<'a>]>,
        sampling: &'a GraphicsSampling<'a>,
        vertex_sampling: Option<&'a GraphicsStageSampling<'a>>,
        buffers: &'a GraphicsBufferBindings<'a>,
        uavs: &'a GraphicsUavBindings<'a>,
        system_ids: Option<&'a [[u32; 2]]>,
    },
    DrawMrt {
        source: &'a str,
        instance_count: usize,
        wireframe: bool,
        inputs: &'a RasterInputs<'a>,
        state: &'a RasterState,
        additional_colors: &'a [&'a [u8]],
        additional_blends: &'a [BlendState],
        stencil: Option<StencilState>,
        mip_levels: &'a [Texture],
        mip_filter: Filter,
        shadow: Option<(DepthSampleTexture<'a>, Compare)>,
        writes_depth: bool,
        depth_bias: Option<(f32, f32, f32)>,
        system_ids: Option<&'a [[u32; 2]]>,
    },
    Draw {
        source: &'a str,
        instance_count: usize,
        inputs: &'a RasterInputs<'a>,
        state: &'a RasterState,
        instances: u32,
    },
}

pub enum ExecutionResult {
    MipChain(Vec<Vec<u8>>),
    Compute(Vec<u32>),
    ComputeSlots([Vec<u32>; 8]),
    Draw(RasterResult),
    DrawMrt(MrtRasterResult),
    DrawWithUavs(MrtRasterResult, [Vec<u32>; 8]),
}

/// Number of shader/input bindings cleared because their resources were
/// simultaneously selected for write access.
pub fn binding_conflicts(state: &ServicesState) -> u64 {
    state.d3d11.lock().expect("D3D11 state").binding_conflicts
}

type Backend = Arc<dyn for<'a> Fn(Execution<'a>) -> Result<ExecutionResult, String> + Send + Sync>;

/// Install a native executor. The CPU interpreter independently validates
/// concrete inputs and their expected outputs before committing GPU results.
pub fn set_backend<F>(state: &ServicesState, backend: F)
where
    F: for<'a> Fn(Execution<'a>) -> Result<ExecutionResult, String> + Send + Sync + 'static,
{
    state.d3d11.lock().expect("D3D11 state").backend = Some(Arc::new(backend));
}

struct Device {
    feature_level: u32,
    flags: u32,
    external_refs: u32,
    graphics_device: GraphicsHandle,
    queue: GraphicsHandle,
    adapter: u64,
    immediate: Option<u64>,
    gpu_thread_priority: i32,
}

struct View {
    resource: u64,
    desc: ViewDesc,
    counter: Option<u32>,
}

enum Kind {
    Device(Device),
    Context(Box<Bindings>),
    CommandList(Vec<context::RecordedCommand>),
    Query(queries::Query),
    Resource(Resource),
    View(View),
    Shader(ShaderObject),
    InputLayout(InputLayout),
    State(StateDesc),
}

struct Object {
    interface: Interface,
    kind: Kind,
    device: Option<u64>,
    refs: u32,
    private_data: BTreeMap<[u8; 16], Vec<u8>>,
    surface: Option<u64>,
    dxgi_view: Option<u64>,
}

#[derive(Default)]
struct Cleanup {
    surfaces: Vec<u64>,
    adapters: Vec<u64>,
    devices: Vec<(GraphicsHandle, GraphicsHandle)>,
    maps: Vec<(u64, u64)>,
}

impl Cleanup {
    fn run(self, state: &ServicesState, memory: Option<&mut GuestMemory>) {
        if let Some(memory) = memory {
            for (heap, address) in self.maps {
                memory.release_heap_allocation(heap, address);
            }
        }
        for surface in self.surfaces {
            super::dxgi::release_d3d11_surface(state, surface);
        }
        for adapter in self.adapters {
            super::dxgi::release_d3d11_adapter(state, adapter);
        }
        if self.devices.is_empty() {
            return;
        }
        let mut graphics = state.graphics.lock().expect("graphics state");
        for (device, queue) in self.devices {
            // The last D3D11 device reference cannot be released while a
            // D3D11 swapchain or a child owns its graphics queue.
            let queue_result = graphics.destroy_command_queue(queue);
            let device_result = graphics.destroy_device(device);
            if let Err(error) = queue_result {
                eprintln!("D3D11 queue teardown failed: {error:?}");
            }
            if let Err(error) = device_result {
                eprintln!("D3D11 device teardown failed: {error:?}");
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct D3d11 {
    heap: Option<u64>,
    objects: BTreeMap<u64, Option<Object>>,
    dxgi_views: BTreeMap<u64, u64>,
    aliases: BTreeMap<u64, u64>,
    vtables: BTreeMap<Interface, Vec<u64>>,
    resource_bytes: usize,
    backend: Option<Backend>,
    cleanup: Cleanup,
    binding_conflicts: u64,
    deferred: BTreeMap<u64, Vec<context::RecordedCommand>>,
    recorded_count: usize,
    recorded_upload_bytes: usize,
    active_queries: BTreeMap<u64, Vec<u64>>,
}

impl D3d11 {
    fn canonical(&self, address: u64) -> u64 {
        self.dxgi_views.get(&address).copied().unwrap_or(address)
    }

    fn live(&self, address: u64) -> Option<&Object> {
        self.objects
            .get(&self.canonical(address))?
            .as_ref()
            .filter(|object| object.refs != 0)
    }

    fn live_mut(&mut self, address: u64) -> Option<&mut Object> {
        let address = self.canonical(address);
        self.objects
            .get_mut(&address)?
            .as_mut()
            .filter(|object| object.refs != 0)
    }

    fn resource(&self, address: u64) -> Result<&Resource, u64> {
        match self.live(address).map(|obj| &obj.kind) {
            Some(Kind::Resource(resource)) => Ok(resource),
            _ => Err(E_INVALIDARG),
        }
    }

    fn resource_mut(&mut self, address: u64) -> Result<&mut Resource, u64> {
        match self.live_mut(address).map(|obj| &mut obj.kind) {
            Some(Kind::Resource(resource)) => Ok(resource),
            _ => Err(E_INVALIDARG),
        }
    }

    fn view_resource(&self, address: u64) -> Result<u64, u64> {
        match self.live(address).map(|obj| &obj.kind) {
            Some(Kind::View(view)) => Ok(view.resource),
            _ => Err(E_INVALIDARG),
        }
    }

    fn allocate_identity(
        &mut self,
        memory: &mut GuestMemory,
        interface: Interface,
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
        interface: Interface,
        kind: Kind,
        device: Option<u64>,
    ) -> Result<u64, u64> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(E_OUTOFMEMORY);
        }
        let size = match &kind {
            Kind::Resource(resource) => resource.bytes.len(),
            _ => 0,
        };
        if self
            .resource_bytes
            .checked_add(size)
            .is_none_or(|sum| sum > MAX_RESOURCE_TOTAL)
        {
            return Err(E_OUTOFMEMORY);
        }
        let resource = match &kind {
            Kind::View(view) => Some(view.resource),
            _ => None,
        };
        for parent in [device, resource].into_iter().flatten() {
            if self.live(parent).is_none_or(|obj| obj.refs == u32::MAX) {
                return Err(E_INVALIDARG);
            }
        }
        let address = self.allocate_identity(memory, interface)?;
        let dxgi_view = if interface == Interface::Device {
            match self.allocate_identity(memory, Interface::DxgiDevice) {
                Ok(view) => Some(view),
                Err(error) => {
                    if let Some(heap) = self.heap {
                        memory.release_heap_allocation(heap, address);
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        if let Some(view) = dxgi_view {
            self.dxgi_views.insert(view, address);
        }
        for parent in [device, resource].into_iter().flatten() {
            self.add_ref(parent)?;
        }
        self.resource_bytes += size;
        self.objects.insert(
            address,
            Some(Object {
                interface,
                kind,
                device,
                refs: 1,
                private_data: BTreeMap::new(),
                surface: None,
                dxgi_view,
            }),
        );
        Ok(address)
    }

    fn add_ref(&mut self, address: u64) -> Result<u32, u64> {
        let obj = self.live_mut(address).ok_or(E_INVALIDARG)?;
        obj.refs = obj.refs.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        Ok(obj.refs)
    }

    // Public device references are distinct from the implicit references
    // held by resource children and by the DXGI chain.
    fn add_public_ref(&mut self, address: u64) -> Result<u32, u64> {
        let object = self.live_mut(address).ok_or(E_INVALIDARG)?;
        let next = object.refs.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        if let Kind::Device(device) = &mut object.kind {
            device.external_refs = device.external_refs.checked_add(1).ok_or(E_OUTOFMEMORY)?;
        }
        object.refs = next;
        Ok(next)
    }

    fn release_public_ref(&mut self, address: u64) -> Result<u32, u64> {
        let object = self.live_mut(address).ok_or(E_INVALIDARG)?;
        if let Kind::Device(device) = &mut object.kind {
            device.external_refs = device.external_refs.checked_sub(1).ok_or(E_INVALIDARG)?;
            if device.external_refs == 0
                && let Some(context) = device.immediate
                && self
                    .objects
                    .get(&context)
                    .and_then(Option::as_ref)
                    .is_some_and(|object| object.refs == 0)
                && let Some(Object {
                    kind: Kind::Context(bindings),
                    ..
                }) = self.objects.get_mut(&context).and_then(Option::take)
            {
                queries::retire_context(self, context)?;
                self.retire_context_maps(context);
                // Keep the device reference alive while dropping the dormant
                // context's children, avoiding a context/device-child cycle.
                for child in bindings.retained() {
                    self.release(child)?;
                }
            }
        }
        self.release(address)
    }

    fn release(&mut self, address: u64) -> Result<u32, u64> {
        let address = self.canonical(address);
        let deferred = self.deferred.contains_key(&address);
        let obj = self.live_mut(address).ok_or(E_INVALIDARG)?;
        obj.refs -= 1;
        if obj.refs != 0 {
            return Ok(obj.refs);
        }
        // While the device still has a direct public reference, its immediate
        // context retains its identity, pipeline state and private data at
        // external refcount zero. It stops retaining the parent until revived.
        let dormant_parent = if matches!(&obj.kind, Kind::Context(_)) && !deferred {
            obj.device
        } else {
            None
        };
        if let Some(parent) = dormant_parent
            && matches!(self.live(parent).map(|object|&object.kind),
                Some(Kind::Device(device)) if device.external_refs!=0)
        {
            self.release(parent)?;
            return Ok(0);
        }
        let obj = self
            .objects
            .get_mut(&address)
            .and_then(Option::take)
            .ok_or(E_INVALIDARG)?;
        match obj.kind {
            Kind::Device(device) => {
                self.cleanup.adapters.push(device.adapter);
                self.cleanup
                    .devices
                    .push((device.graphics_device, device.queue));
            }
            Kind::CommandList(commands) => {
                self.recorded_count -= commands.len();
                for command in commands {
                    self.recorded_upload_bytes -= command.payload_bytes();
                    for child in command.retained() {
                        self.release(child)?;
                    }
                }
            }
            Kind::Context(bindings) => {
                queries::retire_context(self, address)?;
                self.retire_context_maps(address);
                if let Some(commands) = self.deferred.remove(&address) {
                    self.recorded_count -= commands.len();
                    for command in commands {
                        self.recorded_upload_bytes -= command.payload_bytes();
                        for child in command.retained() {
                            self.release(child)?;
                        }
                    }
                }
                // With no direct device/context owner, retire the pipeline
                // to avoid a dormant context/device-child ownership cycle.
                for child in bindings.retained() {
                    self.release(child)?;
                }
            }
            Kind::Resource(resource) => {
                self.resource_bytes -= resource.bytes.len();
                if let Some(heap) = self.heap {
                    self.cleanup
                        .maps
                        .extend(resource.mapped.values().map(|map| (heap, map.address)));
                }
            }
            Kind::View(view) => {
                self.release(view.resource)?;
            }
            _ => {}
        }
        if let Some(surface) = obj.surface {
            self.aliases.remove(&surface);
            self.cleanup.surfaces.push(surface);
        }
        if let Some(parent) = obj.device {
            self.release(parent)?;
        }
        Ok(0)
    }

    fn has_context_maps(&self, context: u64) -> bool {
        self.objects.values().flatten().any(|object| {
            matches!(&object.kind, Kind::Resource(resource) if resource.mapped.values().any(|map| map.context == context))
        })
    }

    fn retire_context_maps(&mut self, context: u64) {
        for object in self.objects.values_mut().flatten() {
            if let Kind::Resource(resource) = &mut object.kind {
                resource.mapped.retain(|_, map| {
                    if map.context != context {
                        return true;
                    }
                    if let Some(heap) = self.heap {
                        self.cleanup.maps.push((heap, map.address));
                    }
                    false
                });
            }
        }
    }

    fn context(&self, address: u64) -> Result<&Bindings, u64> {
        match self.live(address).map(|o| &o.kind) {
            Some(Kind::Context(bindings)) => Ok(bindings),
            _ => Err(E_INVALIDARG),
        }
    }

    fn context_mut(&mut self, address: u64) -> Result<&mut Bindings, u64> {
        match self.live_mut(address).map(|o| &mut o.kind) {
            Some(Kind::Context(bindings)) => Ok(bindings),
            _ => Err(E_INVALIDARG),
        }
    }

    fn immediate(&mut self, memory: &mut GuestMemory, device: u64) -> Result<u64, u64> {
        let Some(Kind::Device(d)) = self.live(device).map(|o| &o.kind) else {
            return Err(E_INVALIDARG);
        };
        if let Some(id) = d.immediate {
            if self.live(id).is_some() {
                self.add_ref(id)?;
            } else {
                match self.objects.get(&id) {
                    Some(Some(object))
                        if object.refs == 0 && matches!(object.kind, Kind::Context(_)) =>
                    {
                        self.add_ref(device)?;
                        self.objects
                            .get_mut(&id)
                            .and_then(Option::as_mut)
                            .ok_or(E_FAIL)?
                            .refs = 1;
                    }
                    Some(None) => {
                        self.add_ref(device)?;
                        self.objects.insert(
                            id,
                            Some(Object {
                                interface: Interface::Context,
                                kind: Kind::Context(Box::default()),
                                device: Some(device),
                                refs: 1,
                                private_data: BTreeMap::new(),
                                surface: None,
                                dxgi_view: None,
                            }),
                        );
                    }
                    _ => return Err(E_FAIL),
                }
            }
            return Ok(id);
        }
        let context = self.create(
            memory,
            Interface::Context,
            Kind::Context(Box::default()),
            Some(device),
        )?;
        let Kind::Device(d) = &mut self.live_mut(device).ok_or(E_INVALIDARG)?.kind else {
            return Err(E_INVALIDARG);
        };
        d.immediate = Some(context);
        Ok(context)
    }

    fn invoke(
        &mut self,
        state: &ServicesState,
        interface: Interface,
        method: &str,
        args: &Win64Args,
        memory: &mut GuestMemory,
    ) -> Result<u64, u64> {
        let address = self.canonical(args.rcx);
        let object = self.live(address).ok_or(E_INVALIDARG)?;
        if (interface == Interface::DxgiDevice && object.dxgi_view != Some(args.rcx))
            || (interface != Interface::DxgiDevice
                && (address != args.rcx || object.interface != interface))
        {
            return Err(E_INVALIDARG);
        }
        match method {
            "QueryInterface" => self.query_interface(memory, address, args.rdx, args.r8),
            "AddRef" => Ok(self.add_public_ref(address)?.into()),
            "Release" => Ok(self.release_public_ref(address)?.into()),
            "GetPrivateData" => self.get_private_data(memory, address, args.rdx, args.r8, args.r9),
            "SetPrivateData" => {
                self.set_private_data(memory, address, args.rdx, args.r8 as u32, args.r9)
            }
            "SetPrivateDataInterface" => Err(E_NOTIMPL),
            "GetDevice" if interface != Interface::DxgiDevice => {
                let device = object.device.ok_or(E_INVALIDARG)?;
                memory.check_write(args.rdx, 8).map_err(|_| E_POINTER)?;
                self.add_public_ref(device)?;
                put64(memory, args.rdx, device)?;
                Ok(S_OK)
            }
            "GetResource" => {
                let resource = self.view_resource(address)?;
                memory.check_write(args.rdx, 8).map_err(|_| E_POINTER)?;
                self.add_ref(resource)?;
                put64(memory, args.rdx, resource)?;
                Ok(S_OK)
            }
            "GetAdapter" | "GetParent" if interface == Interface::DxgiDevice => {
                let Kind::Device(device) = &object.kind else {
                    return Err(E_INVALIDARG);
                };
                let (iid, output) = if method == "GetParent" {
                    (Some(args.rdx), args.r8)
                } else {
                    (None, args.rdx)
                };
                super::dxgi::return_d3d11_adapter(state, memory, device.adapter, iid, output)
            }
            _ if interface == Interface::Device || interface == Interface::DxgiDevice => {
                device_calls::call(self, state, interface, method, address, args, memory)
            }
            _ if interface == Interface::Context => {
                context::call(self, state, method, address, args, memory)
            }
            "GetContextFlags" if interface == Interface::CommandList => Ok(0),
            "GetDataSize" => match &object.kind {
                Kind::Query(query) => Ok(query.data_size() as u64),
                _ => Err(E_INVALIDARG),
            },
            "GetType" => {
                let dimension = match object.interface {
                    Interface::Buffer => 1,
                    Interface::Texture1d => 2,
                    Interface::Texture2d => 3,
                    Interface::Texture3d => 4,
                    _ => return Err(E_NOTIMPL),
                };
                if args.rdx == 0 {
                    return Err(E_POINTER);
                }
                memory
                    .write_u32(args.rdx, dimension)
                    .map_err(|_| E_POINTER)?;
                Ok(S_OK)
            }
            "GetDesc1" if interface == Interface::Blend => {
                let Kind::State(desc) = &object.kind else {
                    return Err(E_INVALIDARG);
                };
                desc.write_blend1(memory, args.rdx)?;
                Ok(S_OK)
            }
            "GetDesc" => {
                match &object.kind {
                    Kind::Query(query) => query.write_desc(memory, args.rdx)?,
                    Kind::Resource(resource) => resource.desc.write(memory, args.rdx)?,
                    Kind::State(desc) => desc.write(memory, args.rdx)?,
                    Kind::View(view) => device_calls::write_view_desc(
                        object.interface,
                        view.desc,
                        memory,
                        args.rdx,
                    )?,
                    _ => return Err(E_NOTIMPL),
                }
                Ok(S_OK)
            }
            _ => Err(E_NOTIMPL),
        }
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
        let target = if obj.interface.supports(&id) {
            object
        } else if Interface::DxgiDevice.supports(&id) {
            obj.dxgi_view.ok_or(E_NOINTERFACE)?
        } else {
            return Err(E_NOINTERFACE);
        };
        self.add_public_ref(object)?;
        put64(memory, out, target)?;
        Ok(S_OK)
    }

    fn set_private_data(
        &mut self,
        memory: &GuestMemory,
        address: u64,
        id: u64,
        size: u32,
        data: u64,
    ) -> Result<u64, u64> {
        let id = read_guid(memory, id)?;
        let obj = self.live_mut(address).ok_or(E_INVALIDARG)?;
        if size == 0 {
            obj.private_data.remove(&id);
            return Ok(S_OK);
        }
        let prior = obj.private_data.get(&id).map_or(0, Vec::len);
        if size as usize > MAX_PRIVATE_BYTES
            || obj.private_data.values().map(Vec::len).sum::<usize>() - prior + size as usize
                > MAX_PRIVATE_BYTES
        {
            return Err(E_OUTOFMEMORY);
        }
        let mut bytes = vec![0; size as usize];
        memory.read_bytes(data, &mut bytes).map_err(|_| E_POINTER)?;
        obj.private_data.insert(id, bytes);
        Ok(S_OK)
    }

    fn get_private_data(
        &self,
        memory: &mut GuestMemory,
        address: u64,
        id: u64,
        size: u64,
        data: u64,
    ) -> Result<u64, u64> {
        let id = read_guid(memory, id)?;
        let obj = self.live(address).ok_or(E_INVALIDARG)?;
        let bytes = obj.private_data.get(&id).ok_or(DXGI_ERROR_NOT_FOUND)?;
        let capacity = memory.read_u32(size).map_err(|_| E_POINTER)? as usize;
        memory
            .write_u32(size, bytes.len() as u32)
            .map_err(|_| E_POINTER)?;
        if data != 0 {
            if capacity < bytes.len() {
                return Err(DXGI_ERROR_MORE_DATA);
            }
            memory.write_bytes(data, bytes).map_err(|_| E_POINTER)?;
        }
        Ok(S_OK)
    }
}

fn put64(memory: &mut GuestMemory, address: u64, value: u64) -> Result<(), u64> {
    if address == 0 {
        return Err(E_POINTER);
    }
    memory.write_u64(address, value).map_err(|_| E_POINTER)
}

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

fn arg(args: &Win64Args, memory: &GuestMemory, index: usize) -> Result<u64, u64> {
    args.get(index, memory).map_err(|_| E_POINTER)
}

fn register_method(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    interface: Interface,
    method: &'static str,
) -> u64 {
    const INTERNAL: &str = "xenora_d3d11_internal.dll";
    let name = format!("{interface:?}_{method}");
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        &name,
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, memory: &mut GuestMemory| {
            let mut args = *args;
            if interface == Interface::Context && method == "ClearDepthStencilView" {
                args.r9 = cpu.xmm[3] as u64;
            }
            let (result, cleanup) = {
                let mut d = shared.d3d11.lock().expect("D3D11 state");
                let result = d.invoke(&shared, interface, method, &args, memory);
                (result, std::mem::take(&mut d.cleanup))
            };
            cleanup.run(&shared, Some(memory));
            match result {
                Ok(value) => Ok(value),
                // A void method has no HRESULT return channel. Fail the
                // guest explicitly, rather than silently discard invalid or
                // unsupported operations.
                Err(error)
                    if abi::is_void(interface, method)
                        || matches!(
                            method,
                            "GetResourceMinLOD"
                                | "GetEvictionPriority"
                                | "GetContextFlags"
                                | "GetType"
                                | "GetFeatureLevel"
                                | "GetCreationFlags"
                                | "GetExceptionMode"
                                | "AddRef"
                                | "Release"
                        ) =>
                {
                    eprintln!("D3D11 {interface:?}::{method} failed with HRESULT {error:#x}");
                    Err(ExitReason::ProcessExit(error as u32))
                }
                Err(error) => Ok(error),
            }
        },
    );
    let index = registry
        .service_index(INTERNAL, &name)
        .expect("registered D3D11 method");
    registry.dynamic_trampolines().expose(index)
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let tables = Interface::ALL
        .iter()
        .copied()
        .map(|interface| {
            let table = interface
                .methods()
                .iter()
                .chain(interface.extension_methods())
                .map(|method| register_method(registry, state, interface, method))
                .collect();
            (interface, table)
        })
        .collect();
    state.d3d11.lock().expect("D3D11 state").vtables = tables;
}

// The chain's last reference releases its retained D3D11 device, after DXGI
// has dropped its own lock and destroyed the graphics back buffers.
pub(super) fn retain_swapchain_device(
    state: &ServicesState,
    ptr: u64,
) -> Result<(u64, GraphicsHandle, u64), u64> {
    let mut d = state.d3d11.lock().expect("D3D11 state");
    let canonical = d.canonical(ptr);
    let Some(Kind::Device(device)) = d.live(canonical).map(|object| &object.kind) else {
        return Err(E_INVALIDARG);
    };
    let result = (canonical, device.queue, device.adapter);
    d.add_ref(canonical)?;
    Ok(result)
}

pub(super) fn release_swapchain_device(state: &ServicesState, device: u64) {
    let cleanup = {
        let mut d = state.d3d11.lock().expect("D3D11 state");
        let _ = d.release(device);
        std::mem::take(&mut d.cleanup)
    };
    cleanup.run(state, None);
}

/// IDXGIDeviceSubObject::GetDevice uses the controlling device's ordinary QI.
/// The DXGI caller has dropped its state lock before invoking this helper.
pub(super) fn query_swapchain_device(
    state: &ServicesState,
    memory: &mut GuestMemory,
    device: u64,
    iid: u64,
    output: u64,
) -> u64 {
    let mut d = state.d3d11.lock().expect("D3D11 state");
    d.query_interface(memory, device, iid, output)
        .unwrap_or_else(|error| error)
}

/// On a successful flip Present the public D3D11 runtime unbinds output
/// views of logical back buffer zero. Other pipeline bindings remain intact.
/// https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/d3d10-graphics-programming-guide-dxgi
pub(super) fn unbind_presented_surface(
    state: &ServicesState,
    memory: &mut GuestMemory,
    device: u64,
    surface: u64,
) -> Result<(), u64> {
    let cleanup = {
        let mut d = state.d3d11.lock().expect("D3D11 state");
        let Some(&resource) = d.aliases.get(&surface) else {
            return Ok(());
        };
        let Some(Kind::Device(device)) = d.live(device).map(|obj| &obj.kind) else {
            return Err(E_INVALIDARG);
        };
        let Some(context) = device.immediate else {
            return Ok(());
        };
        let Some(Kind::Context(bindings)) = d
            .objects
            .get(&context)
            .and_then(Option::as_ref)
            .map(|object| &object.kind)
        else {
            return Ok(());
        };
        let mut bindings = bindings.as_ref().clone();
        let mut released = Vec::new();
        for slot in &mut bindings.render_targets {
            if *slot != 0 && d.view_resource(*slot) == Ok(resource) {
                released.push(std::mem::take(slot));
            }
        }
        let Some(Kind::Context(current)) = d
            .objects
            .get_mut(&context)
            .and_then(Option::as_mut)
            .map(|object| &mut object.kind)
        else {
            return Err(E_FAIL);
        };
        **current = bindings;
        for view in released {
            d.release(view)?;
        }
        std::mem::take(&mut d.cleanup)
    };
    cleanup.run(state, Some(memory));
    Ok(())
}

// Adopt exactly one reference to the corresponding DXGI surface alias.
pub(super) fn back_buffer_texture(
    state: &ServicesState,
    memory: &mut GuestMemory,
    device: u64,
    surface: u64,
    width: u32,
    height: u32,
    format: u32,
) -> Result<u64, u64> {
    let existing = {
        let mut d = state.d3d11.lock().expect("D3D11 state");
        if let Some(&object) = d.aliases.get(&surface) {
            d.add_ref(object)?;
            Some(object)
        } else {
            let desc = ResourceDesc::Texture2d(Texture2dDesc {
                width,
                height,
                format,
                mip_levels: 1,
                array_size: 1,
                sample_count: 1,
                sample_quality: 0,
                usage: 0,
                bind_flags: resources::BIND_RTV,
                cpu_access_flags: 0,
                misc_flags: 0,
            });
            let resource = Resource::create(desc, 0, memory)?;
            let object = d.create(
                memory,
                Interface::Texture2d,
                Kind::Resource(resource),
                Some(device),
            )?;
            d.live_mut(object).ok_or(E_FAIL)?.surface = Some(surface);
            d.aliases.insert(surface, object);
            return Ok(object);
        }
    };
    super::dxgi::release_d3d11_surface(state, surface);
    existing.ok_or(E_FAIL)
}

fn create_device_outputs(
    context: &mut ServiceContext<'_>,
    creation: device::Creation,
    swapchain_desc: Option<u64>,
    swapchain_output: u64,
    device_output: u64,
    feature_output: u64,
    immediate_output: u64,
) -> Result<(), u64> {
    let state = context.state;
    let memory = &mut *context.memory;
    let mut spans = Vec::new();
    for (pointer, size) in [
        (device_output, 8),
        (immediate_output, 8),
        (swapchain_output, 8),
        (feature_output, 4),
    ] {
        if pointer != 0 {
            memory.check_write(pointer, size).map_err(|_| E_POINTER)?;
            let end = pointer.checked_add(size as u64).ok_or(E_POINTER)?;
            if spans
                .iter()
                .any(|&(start, stop)| pointer < stop && start < end)
            {
                return Err(E_INVALIDARG);
            }
            spans.push((pointer, end));
        }
    }
    if device_output == 0 && immediate_output == 0 && swapchain_output == 0 {
        if feature_output == 0 {
            return Err(E_INVALIDARG);
        }
        if creation.adapter != 0 {
            let adapter = super::dxgi::retain_d3d11_adapter(state, creation.adapter)?;
            super::dxgi::release_d3d11_adapter(state, adapter);
        }
        memory
            .write_u32(feature_output, creation.feature_level)
            .map_err(|_| E_POINTER)?;
        return Ok(());
    }
    let (graphics_device, queue) = {
        let mut g = state.graphics.lock().expect("graphics state");
        let device = g.create_device().map_err(|_| E_FAIL)?;
        let queue = match g.create_command_queue(device, CommandListType::Direct) {
            Ok(queue) => queue,
            Err(_) => {
                let _ = g.destroy_device(device);
                return Err(E_FAIL);
            }
        };
        (device, queue)
    };
    let adapter = match if creation.adapter == 0 {
        super::dxgi::create_d3d11_adapter(state, memory)
    } else {
        super::dxgi::retain_d3d11_adapter(state, creation.adapter)
    } {
        Ok(adapter) => adapter,
        Err(error) => {
            let mut g = state.graphics.lock().expect("graphics state");
            let _ = g.destroy_command_queue(queue);
            let _ = g.destroy_device(graphics_device);
            return Err(error);
        }
    };
    let device_result = {
        let mut d = state.d3d11.lock().expect("D3D11 state");
        d.create(
            memory,
            Interface::Device,
            Kind::Device(Device {
                feature_level: creation.feature_level,
                flags: creation.flags,
                external_refs: 1,
                graphics_device,
                queue,
                adapter,
                immediate: None,
                gpu_thread_priority: 0,
            }),
            None,
        )
    };
    let address = match device_result {
        Ok(address) => address,
        Err(error) => {
            super::dxgi::release_d3d11_adapter(state, adapter);
            let mut g = state.graphics.lock().expect("graphics state");
            let _ = g.destroy_command_queue(queue);
            let _ = g.destroy_device(graphics_device);
            return Err(error);
        }
    };
    let mut immediate = None;
    let mut swapchain = None;
    let result = (|| {
        if immediate_output != 0 {
            immediate = Some(
                state
                    .d3d11
                    .lock()
                    .expect("D3D11 state")
                    .immediate(memory, address)?,
            );
        }
        if let Some(desc) = swapchain_desc {
            if swapchain_output == 0 {
                return Err(E_POINTER);
            }
            state.d3d11.lock().expect("D3D11 state").add_ref(address)?;
            match super::dxgi::create_d3d11_swapchain(state, memory, queue, desc, address, adapter)
            {
                Ok(chain) => swapchain = Some(chain),
                Err(error) => {
                    release_swapchain_device(state, address);
                    return Err(error);
                }
            }
        }
        if device_output != 0 {
            put64(memory, device_output, address)?;
        }
        if let Some(immediate) = immediate {
            put64(memory, immediate_output, immediate)?;
        }
        if let Some(swapchain) = swapchain {
            put64(memory, swapchain_output, swapchain)?;
        }
        if feature_output != 0 {
            memory
                .write_u32(feature_output, creation.feature_level)
                .map_err(|_| E_POINTER)?;
        }
        Ok(())
    })();
    if result.is_err()
        && let Some(chain) = swapchain
    {
        super::dxgi::release_d3d11_swapchain(state, chain);
    }
    let cleanup = {
        let mut d = state.d3d11.lock().expect("D3D11 state");
        if result.is_err()
            && let Some(immediate) = immediate
        {
            let _ = d.release(immediate);
        }
        if result.is_err() || device_output == 0 {
            let _ = d.release_public_ref(address);
        }
        std::mem::take(&mut d.cleanup)
    };
    cleanup.run(state, Some(memory));
    result
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn d3d11_create_device(
    context: &mut ServiceContext<'_>,
    adapter: u64,
    driver_type: u32,
    software: u64,
    flags: u32,
    feature_levels: u64,
    level_count: u32,
    sdk_version: u32,
    device: u64,
    feature: u64,
    immediate: u64,
) -> Result<i32, ExitReason> {
    let result = (|| {
        for ptr in [device, immediate] {
            if ptr != 0 {
                put64(context.memory, ptr, 0)?;
            }
        }
        let creation = device::Creation::read(
            adapter,
            driver_type,
            software,
            flags,
            feature_levels,
            level_count,
            sdk_version,
            context.memory,
        )?;
        create_device_outputs(context, creation, None, 0, device, feature, immediate)
    })();
    Ok(result.err().unwrap_or(S_OK) as i32)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn d3d11_create_device_and_swapchain(
    context: &mut ServiceContext<'_>,
    adapter: u64,
    driver_type: u32,
    software: u64,
    flags: u32,
    feature_levels: u64,
    level_count: u32,
    sdk_version: u32,
    desc: u64,
    swapchain: u64,
    device: u64,
    feature: u64,
    immediate: u64,
) -> Result<i32, ExitReason> {
    let result = (|| {
        for ptr in [swapchain, device, immediate] {
            if ptr != 0 {
                put64(context.memory, ptr, 0)?;
            }
        }
        if (desc == 0) != (swapchain == 0) {
            return Err(E_INVALIDARG);
        }
        let creation = device::Creation::read(
            adapter,
            driver_type,
            software,
            flags,
            feature_levels,
            level_count,
            sdk_version,
            context.memory,
        )?;
        create_device_outputs(
            context,
            creation,
            (desc != 0).then_some(desc),
            swapchain,
            device,
            feature,
            immediate,
        )
    })();
    Ok(result.err().unwrap_or(S_OK) as i32)
}
