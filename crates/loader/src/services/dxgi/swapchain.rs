// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, headless HWND flip presentation on Xenora's synthetic graphics queue.
//! Descriptor layouts follow the public Microsoft Learn DXGI documentation.

use super::{
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_UNSUPPORTED, DxgiState, E_NOINTERFACE, E_NOTIMPL,
    E_OUTOFMEMORY, E_POINTER, IID_OBJECT, IID_UNKNOWN, ObjectKind, S_OK, expose,
    finish_device_releases, guid, read_guid, write_output,
};
use crate::cpu::{CpuState, ExitReason};
use crate::graphics::dxgi::{DxgiPartialPresent, DxgiPresentUpdate};
use crate::graphics::{GraphicsError, GraphicsHandle};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::GuestMemory;
use crate::services::{ServicesState, events, user32};

const IID_DEVICE_SUBOBJECT: [u8; 16] = guid(
    0x3d3e0379,
    0xf9de,
    0x4d58,
    [0xbb, 0x6c, 0x18, 0xd6, 0x29, 0x92, 0xf1, 0xa6],
);
const IID_SWAP_CHAIN: [u8; 16] = guid(
    0x310d36a0,
    0xd2e7,
    0x4c0a,
    [0xaa, 0x04, 0x6a, 0x9d, 0x23, 0xb8, 0x88, 0x6a],
);
const IID_SWAP_CHAIN1: [u8; 16] = guid(
    0x790a45f7,
    0x0d42,
    0x4876,
    [0x98, 0x3a, 0x0a, 0x55, 0xcf, 0xe6, 0xf4, 0xaa],
);
const IID_SWAP_CHAIN2: [u8; 16] = guid(
    0xa8be2ac4,
    0x199f,
    0x4946,
    [0xb3, 0x31, 0x79, 0x59, 0x9f, 0xb9, 0x8d, 0xe7],
);
const IID_SWAP_CHAIN3: [u8; 16] = guid(
    0x94d99bdb,
    0xf1f8,
    0x4ab0,
    [0xb2, 0x36, 0x7d, 0xa0, 0x17, 0x0e, 0xda, 0xb1],
);
const IID_SURFACE: [u8; 16] = guid(
    0xcafcb56c,
    0x6ac3,
    0x4889,
    [0xbf, 0x47, 0x9e, 0x23, 0xbb, 0xd2, 0x60, 0xec],
);
const IID_D3D11_DEVICE_CHILD: [u8; 16] = guid(
    0x1841e5c8,
    0x16b0,
    0x489b,
    [0xbc, 0xc8, 0x44, 0xcf, 0xb0, 0xd5, 0xde, 0xae],
);
const IID_D3D11_RESOURCE: [u8; 16] = guid(
    0xdc8e63f3,
    0xd12b,
    0x4952,
    [0xb4, 0x7b, 0x5e, 0x45, 0x02, 0x6a, 0x86, 0x2d],
);
const IID_D3D11_TEXTURE2D: [u8; 16] = guid(
    0x6f15aaf2,
    0xd208,
    0x4e89,
    [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c],
);
const LATENCY_WAITABLE: u32 = 64;
const RENDER_TARGET_OUTPUT: u32 = 0x20;
const PRESENT_TEST: u32 = 1;
const PRESENT_DO_NOT_WAIT: u32 = 8;
const E_FAIL: u64 = 0x8000_4005;

#[derive(Clone, Copy)]
struct Description {
    width: u32,
    height: u32,
    format: u32,
    count: u32,
    scaling: u32,
    effect: u32,
    alpha: u32,
    flags: u32,
}

impl Description {
    fn from_guest(
        memory: &GuestMemory,
        ptr: u64,
        extent: [u32; 2],
        d3d11: bool,
    ) -> Result<Self, u64> {
        // DXGI_SWAP_CHAIN_DESC1 has twelve consecutive DWORD fields.
        let mut bytes = [0; 48];
        if ptr == 0 {
            return Err(DXGI_ERROR_INVALID_CALL);
        }
        if memory.read_bytes(ptr, &mut bytes).is_err() {
            return Err(E_POINTER);
        }
        let field =
            |index: usize| u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap());
        let desc = Self {
            width: if field(0) == 0 { extent[0] } else { field(0) },
            height: if field(1) == 0 { extent[1] } else { field(1) },
            format: field(2),
            count: field(7),
            scaling: field(8),
            effect: field(9),
            alpha: field(10),
            flags: field(11),
        };
        if field(3) != 0
            || field(4) != 1
            || field(5) != 0
            || field(6) != RENDER_TARGET_OUTPUT
            || !matches!(desc.scaling, 0 | 1)
            || !matches!(desc.effect, 3 | 4)
            || !matches!(desc.alpha, 0 | 3)
            || desc.flags & !LATENCY_WAITABLE != 0
            || !desc.valid_buffers(d3d11)
        {
            return Err(DXGI_ERROR_INVALID_CALL);
        }
        Ok(desc)
    }

    fn valid_buffers(self, d3d11: bool) -> bool {
        let maximum = if d3d11 {
            crate::graphics::dxgi::MAX_D3D11_SWAPCHAIN_DIMENSION
        } else {
            crate::graphics::MAX_TEXTURE_DIMENSION
        };
        (1..=maximum).contains(&self.width)
            && (1..=maximum).contains(&self.height)
            && (2..=3).contains(&self.count)
            && matches!(self.format, 28 | 87)
    }

    fn desc1(self) -> [u8; 48] {
        let fields = [
            self.width,
            self.height,
            self.format,
            0,
            1,
            0,
            RENDER_TARGET_OUTPUT,
            self.count,
            self.scaling,
            self.effect,
            self.alpha,
            self.flags,
        ];
        let mut bytes = [0; 48];
        for (field, dst) in fields
            .into_iter()
            .zip(bytes.as_chunks_mut::<4>().0.iter_mut())
        {
            dst.copy_from_slice(&field.to_le_bytes());
        }
        bytes
    }

    fn legacy(self, hwnd: u64) -> [u8; 72] {
        let mut bytes = [0; 72];
        // DXGI_MODE_DESC (28 bytes), sample description, usage, count,
        // aligned HWND and three DWORDs with zero padding.
        for (index, field) in [
            (0, self.width),
            (4, self.height),
            (12, 1),
            (16, self.format),
            (28, 1),
            (36, RENDER_TARGET_OUTPUT),
            (40, self.count),
            (56, 1),
            (60, self.effect),
            (64, self.flags),
        ] {
            bytes[index..index + 4].copy_from_slice(&field.to_le_bytes());
        }
        bytes[48..56].copy_from_slice(&hwnd.to_le_bytes());
        bytes
    }

    fn surface(self) -> [u8; 20] {
        let mut bytes = [0; 20];
        for (field, dst) in [self.width, self.height, self.format, 1, 0]
            .into_iter()
            .zip(bytes.as_chunks_mut::<4>().0.iter_mut())
        {
            dst.copy_from_slice(&field.to_le_bytes());
        }
        bytes
    }
}

pub(super) struct SwapChain {
    pub(super) hwnd: u64,
    queue: GraphicsHandle,
    device11: Option<u64>,
    /// Owning D3D12 device object when the swapchain was created from a
    /// D3D12 command queue; GetBuffer then exposes ID3D12Resource objects.
    device12: Option<u64>,
    desc: Description,
    fullscreen: [u8; 20],
    buffers: Vec<GraphicsHandle>,
    surfaces: [u64; 3],
    index: usize,
    presents: u64,
    // Bounded by one image per live sequential swapchain.
    previous: Option<Vec<u8>>,
    refreshes: u32,
    qpc: u64,
    maximum_latency: u32,
    latency: Option<events::DxgiLatencySignal>,
}

pub(super) struct Surface {
    desc: Description,
}

pub(super) fn supported(kind: &ObjectKind, iid: &[u8; 16]) -> bool {
    match kind {
        ObjectKind::SwapChain(_) => matches!(
            *iid,
            IID_DEVICE_SUBOBJECT
                | IID_SWAP_CHAIN
                | IID_SWAP_CHAIN1
                | IID_SWAP_CHAIN2
                | IID_SWAP_CHAIN3
        ),
        ObjectKind::Surface(_) => matches!(*iid, IID_DEVICE_SUBOBJECT | IID_SURFACE),
        _ => false,
    }
}

pub(super) fn release(state: &ServicesState, address: u64, kind: ObjectKind) -> Option<u64> {
    match kind {
        ObjectKind::SwapChain(chain) => {
            if let Some(latency) = chain.latency {
                latency.close(state);
            }
            state.graphics.lock().unwrap().dxgi_destroy_back_buffers(
                chain.queue,
                &chain.buffers,
                (!chain.buffers.is_empty()).then_some(address),
            );
            return chain.device11;
        }
        ObjectKind::Surface(_) => state
            .graphics
            .lock()
            .unwrap()
            .dxgi_unbind_surface_alias(address),
        _ => {}
    }
    None
}

fn chain(d: &DxgiState, address: u64) -> Option<&SwapChain> {
    match &d.live(address)?.kind {
        ObjectKind::SwapChain(chain) => Some(chain),
        _ => None,
    }
}

fn chain_mut(d: &mut DxgiState, address: u64) -> Option<&mut SwapChain> {
    match &mut d.live_mut(address)?.kind {
        ObjectKind::SwapChain(chain) => Some(chain),
        _ => None,
    }
}

fn put(memory: &mut GuestMemory, address: u64, bytes: &[u8]) -> u64 {
    if address != 0 && memory.write_bytes(address, bytes).is_ok() {
        S_OK
    } else {
        E_POINTER
    }
}

fn graphics_error(error: GraphicsError) -> u64 {
    match error {
        GraphicsError::InvalidQueueHandle
        | GraphicsError::InvalidDescriptor
        | GraphicsError::InvalidResourceHandle
        | GraphicsError::ResourceLifetimeViolation => DXGI_ERROR_INVALID_CALL,
        GraphicsError::Unsupported(_) => DXGI_ERROR_UNSUPPORTED,
        _ => E_FAIL,
    }
}

pub(super) fn create_swapchain(
    _: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !write_output(memory, args.r9, 0) {
        E_POINTER
    } else {
        E_NOTIMPL
    }
}

fn fullscreen_description(memory: &GuestMemory, address: u64) -> Result<[u8; 20], u64> {
    let mut bytes = [0; 20];
    if address == 0 {
        // Refresh rate and scanline/scaling unspecified; windowed = TRUE.
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
        return Ok(bytes);
    }
    memory
        .read_bytes(address, &mut bytes)
        .map_err(|_| E_POINTER)?;
    let [numerator, denominator, scanline, scaling, windowed] =
        std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()));
    if (numerator != 0 && denominator == 0) || scanline > 3 || scaling > 2 {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    if windowed == 0 {
        return Err(DXGI_ERROR_UNSUPPORTED);
    }
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
    Ok(bytes)
}

pub(super) fn expose_create_swapchain_for_hwnd(
    registry: &mut ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) -> u64 {
    let shared = std::sync::Arc::clone(state);
    registry.register_with_status(
        super::INTERNAL,
        "CreateSwapChainForHwnd",
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, memory: &mut GuestMemory| {
            // D3D11 calls happen outside the DXGI lock. The synthetic command
            // queue path remains available to the original Xenora witnesses.
            let retained = match crate::services::d3d11::retain_swapchain_device(&shared, args.rdx)
            {
                Ok(device) => Some(device),
                Err(super::E_INVALIDARG) => None,
                Err(error) => return Ok(error),
            };
            let result = {
                let mut d = shared.dxgi.lock().expect("DXGI state");
                create_swapchain_for_hwnd(&mut d, &shared, args, cpu, memory, retained)
            };
            if result != S_OK
                && let Some((device, _, _)) = retained
            {
                crate::services::d3d11::release_swapchain_device(&shared, device);
            }
            Ok(result)
        },
    );
    let index = registry
        .service_index(super::INTERNAL, "CreateSwapChainForHwnd")
        .unwrap();
    registry.dynamic_trampolines().expose(index)
}

fn create_swapchain_for_hwnd(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    device: Option<(u64, GraphicsHandle, u64)>,
) -> u64 {
    let Ok(output) = args.get(6, memory) else {
        return E_POINTER;
    };
    if output == 0 {
        return DXGI_ERROR_INVALID_CALL;
    }
    if !write_output(memory, output, 0) {
        return E_POINTER;
    }
    if !matches!(
        d.live(args.rcx).map(|obj| &obj.kind),
        Some(ObjectKind::Factory { .. })
    ) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let (Ok(fullscreen), Ok(restrict_output)) = (args.get(4, memory), args.get(5, memory)) else {
        return E_POINTER;
    };
    if restrict_output != 0 {
        return DXGI_ERROR_UNSUPPORTED;
    }
    let Some(extent) = user32::dxgi_client_extent(state, args.r8) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if d.has_swapchain_for_hwnd(args.r8) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let desc = match Description::from_guest(memory, args.r9, extent, device.is_some()) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let fullscreen = match fullscreen_description(memory, fullscreen) {
        Ok(fullscreen) => fullscreen,
        Err(error) => return error,
    };
    // The device parameter is either a D3D11 device resolved by the
    // caller, a Xenora graphics queue handle from the translated ABI or
    // a live D3D12 command queue object, resolved cross-service into
    // its underlying graphics queue.
    let raw = GraphicsHandle::from_u64(args.rdx);
    let (queue, device12) = if let Some((_, queue, _)) = device {
        (queue, None)
    } else if state
        .graphics
        .lock()
        .unwrap()
        .dxgi_validate_queue(raw)
        .is_ok()
    {
        (raw, None)
    } else if let Some((device, graphics_queue)) =
        crate::services::d3d12::resolve_queue_graphics(state, args.rdx)
    {
        (graphics_queue, Some(device))
    } else {
        return graphics_error(GraphicsError::InvalidQueueHandle);
    };
    let address = match d.create(
        memory,
        ObjectKind::SwapChain(SwapChain {
            hwnd: args.r8,
            queue,
            device11: None,
            device12,
            desc,
            fullscreen,
            buffers: Vec::new(),
            surfaces: [0; 3],
            index: 0,
            presents: 0,
            previous: None,
            refreshes: 0,
            qpc: 0,
            maximum_latency: 1,
            latency: None,
        }),
        Some(args.rcx),
    ) {
        Ok(address) => address,
        Err(error) => return error,
    };
    // Release rolls back the parent reference and any completed allocations.
    let result = (|| {
        if desc.flags & LATENCY_WAITABLE != 0 {
            chain_mut(d, address).unwrap().latency =
                Some(events::create_dxgi_latency_signal(state, cpu.gs_base, 1)?);
        }
        let buffers = state
            .graphics
            .lock()
            .unwrap()
            .dxgi_create_back_buffers(
                queue,
                desc.width,
                desc.height,
                desc.count,
                desc.format,
                device.is_some(),
            )
            .map_err(graphics_error)?;
        chain_mut(d, address).unwrap().buffers = buffers;
        if !write_output(memory, output, address) {
            return Err(E_POINTER);
        }
        chain_mut(d, address).unwrap().device11 = device.map(|(device, _, _)| device);
        Ok(S_OK)
    })();
    match result {
        Ok(status) => status,
        Err(error) => {
            d.release(state, address);
            error
        }
    }
}

/// Admit the windowed, two- or three-buffer flip profile through the legacy
/// Win64 DXGI_SWAP_CHAIN_DESC layout used by D3D11CreateDeviceAndSwapChain.
pub(super) fn create_d3d11_swapchain(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    queue: GraphicsHandle,
    desc_addr: u64,
    device: u64,
    factory: u64,
) -> Result<u64, u64> {
    if desc_addr == 0 || device == 0 {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    let mut bytes = [0; 72];
    memory
        .read_bytes(desc_addr, &mut bytes)
        .map_err(|_| E_POINTER)?;
    let field = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let hwnd = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
    let extent = user32::dxgi_client_extent(state, hwnd).ok_or(DXGI_ERROR_INVALID_CALL)?;
    let desc = Description {
        width: if field(0) == 0 { extent[0] } else { field(0) },
        height: if field(4) == 0 { extent[1] } else { field(4) },
        format: field(16),
        count: field(40),
        scaling: 0,
        effect: field(60),
        alpha: 0,
        flags: field(64),
    };
    if field(20) != 0
        || field(24) != 0
        || field(28) != 1
        || field(32) != 0
        || field(36) != RENDER_TARGET_OUTPUT
        || field(56) != 1
        || !matches!(desc.effect, 3 | 4)
        || desc.flags != 0
        || !desc.valid_buffers(true)
        || d.has_swapchain_for_hwnd(hwnd)
    {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .dxgi_validate_queue(queue)
        .map_err(graphics_error)?;
    let mut fullscreen = [0; 20];
    fullscreen[..8].copy_from_slice(&bytes[8..16]);
    fullscreen[8..16].copy_from_slice(&bytes[20..28]);
    fullscreen[16..20].copy_from_slice(&bytes[56..60]);
    let result = d.create(
        memory,
        ObjectKind::SwapChain(SwapChain {
            hwnd,
            queue,
            device11: None,
            device12: None,
            desc,
            fullscreen,
            buffers: Vec::new(),
            surfaces: [0; 3],
            index: 0,
            presents: 0,
            previous: None,
            refreshes: 0,
            qpc: 0,
            maximum_latency: 1,
            latency: None,
        }),
        Some(factory),
    );
    let address = result?;
    let buffers = state.graphics.lock().unwrap().dxgi_create_back_buffers(
        queue,
        desc.width,
        desc.height,
        desc.count,
        desc.format,
        true,
    );
    match buffers {
        Ok(buffers) => {
            let chain = chain_mut(d, address).unwrap();
            chain.buffers = buffers;
            chain.device11 = Some(device);
            Ok(address)
        }
        Err(error) => {
            d.release(state, address);
            Err(graphics_error(error))
        }
    }
}

/// D3D12 back-buffer exposure: physical indexing, resource objects in the
/// D3D12 service table, canonical pixels in the graphics engine.
fn get_buffer12(state: &ServicesState, memory: &mut GuestMemory, args: &Win64Args) -> u64 {
    if !write_output(memory, args.r9, 0) {
        return E_POINTER;
    }
    let Some(iid) = read_guid(memory, args.r8) else {
        return E_POINTER;
    };
    if iid != crate::services::d3d12::IID_RESOURCE && iid != IID_UNKNOWN {
        return E_NOINTERFACE;
    }
    let (device, buffer, width, height, format) = {
        let d = state.dxgi.lock().expect("DXGI state");
        let Some(chain) = chain(&d, args.rcx) else {
            return DXGI_ERROR_INVALID_CALL;
        };
        let index = args.rdx as u32 as usize;
        let (Some(device), Some(&buffer)) = (chain.device12, chain.buffers.get(index)) else {
            return DXGI_ERROR_INVALID_CALL;
        };
        (
            device,
            buffer,
            chain.desc.width,
            chain.desc.height,
            chain.desc.format,
        )
    };
    match crate::services::d3d12::back_buffer_resource(
        state, memory, device, buffer, width, height, format,
    ) {
        Ok(address) => {
            assert!(write_output(memory, args.r9, address));
            S_OK
        }
        Err(error) => error,
    }
}

fn get_buffer(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !write_output(memory, args.r9, 0) {
        return E_POINTER;
    }
    let Some(iid) = read_guid(memory, args.r8) else {
        return E_POINTER;
    };
    if !matches!(
        iid,
        IID_UNKNOWN | IID_OBJECT | IID_DEVICE_SUBOBJECT | IID_SURFACE
    ) {
        return E_NOINTERFACE;
    }
    let address = match acquire_surface(d, state, memory, args.rcx, args.rdx as u32 as usize) {
        Ok(address) => address,
        Err(error) => return error,
    };
    if !write_output(memory, args.r9, address) {
        d.release(state, address);
        return E_POINTER;
    }
    S_OK
}

fn acquire_surface(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    chain_address: u64,
    index: usize,
) -> Result<u64, u64> {
    let chain = chain(d, chain_address).ok_or(DXGI_ERROR_INVALID_CALL)?;
    // D3D11's logical buffer zero changes physical backing as frames flip.
    // The legacy synthetic queue contract retains explicitly indexed backing.
    let physical = if chain.device11.is_some() {
        if index != 0 {
            return Err(DXGI_ERROR_UNSUPPORTED);
        }
        chain.index
    } else {
        index
    };
    let &buffer = chain.buffers.get(physical).ok_or(DXGI_ERROR_INVALID_CALL)?;
    let existing = chain.surfaces[index];
    let desc = chain.desc;
    if d.live(existing).is_some() {
        d.add_ref(existing).ok_or(E_OUTOFMEMORY)?;
        return Ok(existing);
    }
    let address = if existing == 0 {
        d.create(
            memory,
            ObjectKind::Surface(Surface { desc }),
            Some(chain_address),
        )?
    } else {
        d.revive_surface(existing, Surface { desc }, chain_address)?
    };
    let result = state
        .graphics
        .lock()
        .unwrap()
        .dxgi_bind_surface_alias(address, buffer);
    if let Err(error) = result {
        d.release(state, address);
        return Err(graphics_error(error));
    }
    chain_mut(d, chain_address).unwrap().surfaces[index] = address;
    Ok(address)
}

fn acquire_texture_lease(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    chain_address: u64,
    index: usize,
) -> Result<(u64, u64, Description), u64> {
    let chain = chain(d, chain_address).ok_or(DXGI_ERROR_INVALID_CALL)?;
    let device = chain.device11.ok_or(E_NOINTERFACE)?;
    let desc = chain.desc;
    let surface = acquire_surface(d, state, memory, chain_address, index)?;
    Ok((device, surface, desc))
}

/// The D3D11 texture wrapper has a different guest vtable and keeps one
/// DXGI surface reference for its entire lifetime. Never enter D3D11 while
/// holding the DXGI state lock.
fn expose_get_buffer(registry: &mut ImportRegistry, state: &std::sync::Arc<ServicesState>) -> u64 {
    let shared = std::sync::Arc::clone(state);
    registry.register_with_status(
        super::INTERNAL,
        "SwapChain_GetBuffer",
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, memory: &mut GuestMemory| {
            if !write_output(memory, args.r9, 0) {
                return Ok(E_POINTER);
            }
            let Some(iid) = read_guid(memory, args.r8) else {
                return Ok(E_POINTER);
            };
            // The d3d12 bridge acquires the DXGI lock itself; holding the
            // guard here across that call self-deadlocks the non-reentrant
            // mutex. Classify first, drop the guard, then dispatch.
            let is_device12 = {
                let d = shared.dxgi.lock().expect("DXGI state");
                chain(&d, args.rcx).map(|chain| chain.device12.is_some())
            };
            if is_device12 == Some(true) {
                // D3D12 GetBuffer returns physical back-buffer
                // resources; the bridge owns COM identity and
                // reference counting across calls.
                return Ok(get_buffer12(&shared, memory, args));
            }
            let (lease, released) = {
                let mut d = shared.dxgi.lock().expect("DXGI state");
                let lease = match chain(&d, args.rcx) {
                    None => Err(DXGI_ERROR_INVALID_CALL),
                    Some(chain) if chain.device12.is_some() => {
                        unreachable!("device12 chains returned above")
                    }
                    Some(chain) if chain.device11.is_some() => {
                        // All published interfaces of the D3D11 texture share
                        // one controlling IUnknown. Until the DXGI surface
                        // tear-off can reciprocate QI, it is an internal lease
                        // only, and exposing it would split COM identity.
                        if matches!(
                            iid,
                            IID_UNKNOWN
                                | IID_D3D11_DEVICE_CHILD
                                | IID_D3D11_RESOURCE
                                | IID_D3D11_TEXTURE2D
                        ) {
                            acquire_texture_lease(
                                &mut d,
                                &shared,
                                memory,
                                args.rcx,
                                args.rdx as u32 as usize,
                            )
                            .map(Some)
                        } else {
                            Err(E_NOINTERFACE)
                        }
                    }
                    Some(_) => {
                        let status = get_buffer(&mut d, &shared, args, cpu, memory);
                        if status == S_OK {
                            Ok(None)
                        } else {
                            Err(status)
                        }
                    }
                };
                (lease, std::mem::take(&mut d.released_d3d11_devices))
            };
            finish_device_releases(&shared, released);
            let (device, surface, desc) = match lease {
                Ok(Some(value)) => value,
                Ok(None) => return Ok(S_OK),
                Err(error) => return Ok(error),
            };
            match crate::services::d3d11::back_buffer_texture(
                &shared,
                memory,
                device,
                surface,
                desc.width,
                desc.height,
                desc.format,
            ) {
                Ok(address) => {
                    // The null store validated this pointer and no guest can
                    // run while the helper creates its separate allocation.
                    assert!(write_output(memory, args.r9, address));
                    Ok(S_OK)
                }
                Err(error) => {
                    super::release_d3d11_surface(&shared, surface);
                    Ok(error)
                }
            }
        },
    );
    let index = registry
        .service_index(super::INTERNAL, "SwapChain_GetBuffer")
        .unwrap();
    registry.dynamic_trampolines().expose(index)
}

fn present(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    present_frame(d, state, args, None)
}

fn present_frame(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    partial: Option<&DxgiPartialPresent>,
) -> u64 {
    let Some(chain) = chain_mut(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let sync = args.rdx as u32;
    let flags = args.r8 as u32;
    if sync > 4
        || flags & !(PRESENT_TEST | PRESENT_DO_NOT_WAIT) != 0
        || user32::dxgi_client_extent(state, chain.hwnd).is_none()
    {
        return DXGI_ERROR_INVALID_CALL;
    }
    if partial.is_some() && (chain.desc.effect != 3 || chain.previous.is_none()) {
        return DXGI_ERROR_INVALID_CALL;
    }
    if flags & PRESENT_TEST != 0 {
        return match state.graphics.lock().unwrap().dxgi_validate_present(
            chain.queue,
            chain.buffers[chain.index],
            chain.desc.format,
        ) {
            Ok(()) => S_OK,
            Err(error) => graphics_error(error),
        };
    }
    let Some(sequence) = chain.presents.checked_add(1) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let next_index = (chain.index + 1) % chain.buffers.len();
    let rotation = chain
        .device11
        .map(|_| (chain.surfaces[0], chain.buffers[next_index]));
    let update = if chain.desc.effect == 3 {
        DxgiPresentUpdate::Sequential {
            previous: &mut chain.previous,
            partial,
        }
    } else {
        DxgiPresentUpdate::Full
    };
    // D3D12 chains validate the documented present state machine: the
    // current back buffer must have transitioned back to PRESENT before
    // presentation, exactly as Microsoft Learn specifies.
    if chain.device12.is_some() {
        let buffer = chain.buffers[chain.index];
        let object_state = crate::services::d3d12::backbuffer_live_state(state, buffer);
        if object_state != Some(0) {
            return DXGI_ERROR_INVALID_CALL;
        }
    }
    let result = state.graphics.lock().unwrap().dxgi_present_with_rotation(
        chain.queue,
        chain.buffers[chain.index],
        args.rcx,
        sequence,
        chain.desc.format,
        rotation,
        update,
    );
    if let Err(error) = result {
        return graphics_error(error);
    }
    chain.presents = sequence;
    chain.refreshes = chain.refreshes.wrapping_add(sync.max(1));
    chain.qpc = state.clock.performance_count();
    chain.index = next_index;
    if let Some(latency) = &chain.latency {
        latency.release_credit(state);
    }
    S_OK
}

fn read_present_rect(
    memory: &GuestMemory,
    address: u64,
    width: usize,
    height: usize,
) -> Result<[usize; 4], u64> {
    let mut bytes = [0; 16];
    if address == 0 || memory.read_bytes(address, &mut bytes).is_err() {
        return Err(E_POINTER);
    }
    let [left, top, right, bottom] = std::array::from_fn(|index| {
        i32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
    });
    if left < 0
        || top < 0
        || right <= left
        || bottom <= top
        || right as usize > width
        || bottom as usize > height
    {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    Ok([left as usize, top as usize, right as usize, bottom as usize])
}

fn read_partial_present(
    memory: &GuestMemory,
    bytes: &[u8; 32],
    desc: Description,
) -> Result<Option<DxgiPartialPresent>, u64> {
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    let dirty_address = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let scroll_address = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let offset_address = u64::from_le_bytes(bytes[24..].try_into().unwrap());
    if count == 0 && scroll_address == 0 && offset_address == 0 {
        return Ok(None);
    }
    if desc.effect != 3 || count > 64 {
        return Err(DXGI_ERROR_UNSUPPORTED);
    }
    if (count != 0 && dirty_address == 0) || (scroll_address == 0 && offset_address != 0) {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    let width = desc.width as usize;
    let height = desc.height as usize;
    let mut dirty = Vec::with_capacity(count as usize);
    for i in 0..u64::from(count) {
        let address = dirty_address.checked_add(i * 16).ok_or(E_POINTER)?;
        dirty.push(read_present_rect(memory, address, width, height)?);
    }
    let scroll = if scroll_address == 0 {
        None
    } else {
        let destination = read_present_rect(memory, scroll_address, width, height)?;
        let mut offset = [0; 8];
        if offset_address != 0 && memory.read_bytes(offset_address, &mut offset).is_err() {
            return Err(E_POINTER);
        }
        let [dx, dy] = std::array::from_fn(|i| {
            i32::from_le_bytes(offset[i * 4..i * 4 + 4].try_into().unwrap())
        });
        // The scroll rectangle gives destination coordinates. Subtract the
        // signed scroll offset to locate the source in the previous frame.
        let source_x = destination[0] as i64 - i64::from(dx);
        let source_y = destination[1] as i64 - i64::from(dy);
        let extent_x = (destination[2] - destination[0]) as i64;
        let extent_y = (destination[3] - destination[1]) as i64;
        if source_x < 0
            || source_y < 0
            || source_x + extent_x > width as i64
            || source_y + extent_y > height as i64
        {
            return Err(DXGI_ERROR_INVALID_CALL);
        }
        Some((destination, [source_x as usize, source_y as usize]))
    };
    // A zero dirty count denotes a full-frame update. Any validated
    // scroll description is superseded by the complete current image.
    Ok((count != 0).then_some(DxgiPartialPresent { dirty, scroll }))
}

fn present1(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    // Win64 DXGI_PRESENT_PARAMETERS: UINT, pad, three pointers.
    let mut bytes = [0; 32];
    if args.r9 == 0 || memory.read_bytes(args.r9, &mut bytes).is_err() {
        return E_POINTER;
    }
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    match read_partial_present(memory, &bytes, chain.desc) {
        Ok(partial) => present_frame(d, state, args, partial.as_ref()),
        Err(error) => error,
    }
}

fn resize_buffers(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(old) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if old
        .surfaces
        .iter()
        .any(|&address| d.live(address).is_some())
    {
        return DXGI_ERROR_INVALID_CALL;
    }
    // Microsoft Learn requires every ID3D12Resource handed out through
    // GetBuffer to be released before a D3D12 swapchain resizes; a live
    // alias means an outstanding reference.
    if old.device12.is_some()
        && old
            .buffers
            .iter()
            .any(|&buffer| crate::services::d3d12::backbuffer_live_state(state, buffer).is_some())
    {
        return DXGI_ERROR_INVALID_CALL;
    }
    let Some(extent) = user32::dxgi_client_extent(state, old.hwnd) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let (Ok(format), Ok(flags)) = (args.get(4, memory), args.get(5, memory)) else {
        return E_POINTER;
    };
    let mut desc = old.desc;
    desc.width = if args.r8 as u32 == 0 {
        extent[0]
    } else {
        args.r8 as u32
    };
    desc.height = if args.r9 as u32 == 0 {
        extent[1]
    } else {
        args.r9 as u32
    };
    if args.rdx as u32 != 0 {
        desc.count = args.rdx as u32;
    }
    if format as u32 != 0 {
        desc.format = format as u32;
    }
    if flags as u32 != desc.flags || !desc.valid_buffers(old.device11.is_some()) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let buffers = match state.graphics.lock().unwrap().dxgi_resize_back_buffers(
        old.queue,
        &old.buffers,
        desc.width,
        desc.height,
        desc.count,
        desc.format,
        old.device11.is_some(),
    ) {
        Ok(buffers) => buffers,
        Err(error) => return graphics_error(error),
    };
    let chain = chain_mut(d, args.rcx).unwrap();
    chain.buffers = buffers;
    chain.desc = desc;
    chain.surfaces = [0; 3];
    chain.index = 0;
    chain.previous = None;
    S_OK
}

struct ResizeTargetNotification;

impl CallbackTask for ResizeTargetNotification {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(S_OK))
    }
}

fn expose_resize_target(
    registry: &mut ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) -> u64 {
    let shared = std::sync::Arc::clone(state);
    registry.register_callback_task(
        super::INTERNAL,
        "SwapChain_ResizeTarget",
        ServiceStatus::Partial,
        move |args, teb, memory, _| {
            let (hwnd, format) = {
                let d = shared.dxgi.lock().expect("DXGI state");
                let Some(chain) = chain(&d, args.rcx) else {
                    return Ok(CallbackStart::Return(DXGI_ERROR_INVALID_CALL));
                };
                (chain.hwnd, chain.desc.format)
            };
            let mut bytes = [0; 28];
            if args.rdx == 0 || memory.read_bytes(args.rdx, &mut bytes).is_err() {
                return Ok(CallbackStart::Return(E_POINTER));
            }
            let [
                width,
                height,
                numerator,
                denominator,
                requested_format,
                scanline,
                scaling,
            ] = std::array::from_fn(|i| {
                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            });
            if !(1..=1920).contains(&width)
                || !(1..=1080).contains(&height)
                || (numerator != 0 && denominator == 0)
                || scanline > 3
                || scaling > 2
                || !matches!(requested_format, 0) && requested_format != format
            {
                return Ok(CallbackStart::Return(DXGI_ERROR_INVALID_CALL));
            }
            // A windowed ResizeTarget changes the window, independently of
            // back-buffer dimensions. Deliver its WM_SIZE synchronously.
            match user32::dxgi_resize_client(&shared, teb, hwnd, [width, height]) {
                Ok(Some((entry, args))) => Ok(CallbackStart::Call {
                    task: Box::new(ResizeTargetNotification),
                    entry,
                    args,
                }),
                Ok(None) => Ok(CallbackStart::Return(S_OK)),
                Err(_) => Ok(CallbackStart::Return(DXGI_ERROR_INVALID_CALL)),
            }
        },
    );
    let index = registry
        .service_index(super::INTERNAL, "SwapChain_ResizeTarget")
        .unwrap();
    registry.dynamic_trampolines().expose(index)
}

fn get_desc(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let mut bytes = chain.desc.legacy(chain.hwnd);
    bytes[8..16].copy_from_slice(&chain.fullscreen[..8]);
    bytes[20..28].copy_from_slice(&chain.fullscreen[8..16]);
    put(memory, args.rdx, &bytes)
}

fn get_desc1(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    put(memory, args.rdx, &chain.desc.desc1())
}

fn get_fullscreen_desc(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    put(memory, args.rdx, &chain.fullscreen)
}

fn get_fullscreen_state(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if chain(d, args.rcx).is_none() {
        return DXGI_ERROR_INVALID_CALL;
    }
    if (args.rdx != 0 && memory.check_write(args.rdx, 4).is_err())
        || (args.r8 != 0 && memory.check_write(args.r8, 8).is_err())
    {
        return E_POINTER;
    }
    if args.rdx != 0 && memory.write_u32(args.rdx, 0).is_err() {
        return E_POINTER;
    }
    if args.r8 != 0 && !write_output(memory, args.r8, 0) {
        return E_POINTER;
    }
    S_OK
}

fn get_surface_desc(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(ObjectKind::Surface(surface)) = d.live(args.rcx).map(|object| &object.kind) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    put(memory, args.rdx, &surface.desc.surface())
}

fn get_hwnd(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    put(memory, args.rdx, &chain.hwnd.to_le_bytes())
}

fn get_last_present_count(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    put(memory, args.rdx, &(chain.presents as u32).to_le_bytes())
}

fn get_frame_statistics(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    // Synthetic synchronous counts; no monitor vblank or GPU timestamp.
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&(chain.presents as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&chain.refreshes.to_le_bytes());
    bytes[8..12].copy_from_slice(&chain.refreshes.to_le_bytes());
    bytes[16..24].copy_from_slice(&chain.qpc.to_le_bytes());
    put(memory, args.rdx, &bytes)
}

fn get_index(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    chain(d, args.rcx).map_or(0, |chain| chain.index as u64)
}

fn get_latency_handle(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    chain(d, args.rcx)
        .and_then(|chain| chain.latency.as_ref())
        .map_or(0, events::DxgiLatencySignal::handle)
}

fn get_max_latency(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if chain.latency.is_none() {
        return DXGI_ERROR_INVALID_CALL;
    }
    put(memory, args.rdx, &chain.maximum_latency.to_le_bytes())
}

fn set_max_latency(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    let Some(chain) = chain_mut(d, args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let Some(latency) = &chain.latency else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let value = args.rdx as u32;
    if !(1..=3).contains(&value) {
        return DXGI_ERROR_INVALID_CALL;
    }
    latency.set_maximum(state, value);
    chain.maximum_latency = value;
    S_OK
}

fn unsupported(
    _: &mut DxgiState,
    _: &ServicesState,
    _: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    E_NOTIMPL
}

fn false_result(
    _: &mut DxgiState,
    _: &ServicesState,
    _: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    0
}

/// Pace synchronous (non-test) presents on the guest clock. On scheduler
/// resumption the pending sleep is consumed before any presentation state
/// changes; competing guest threads can invalidate the HWND in the meantime.
fn expose_paced_present(
    registry: &mut ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
    name: &str,
    method: super::Method,
) -> u64 {
    let shared = std::sync::Arc::clone(state);
    registry.register_with_status(
        super::INTERNAL,
        name,
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, memory: &mut GuestMemory| {
            let sync = args.rdx as u32;
            if (1..=4).contains(&sync) && args.r8 as u32 == 0 {
                crate::services::sysinfo::sleep_typed(
                    &shared,
                    cpu.gs_base,
                    sync * super::SYNTHETIC_REFRESH_MS,
                )?;
            }
            let (status, presented) = {
                let mut d = shared.dxgi.lock().expect("DXGI state");
                let status = method(&mut d, &shared, args, cpu, memory);
                let presented = if status == S_OK && args.r8 as u32 & PRESENT_TEST == 0 {
                    chain(&d, args.rcx)
                        .and_then(|chain| chain.device11.map(|device| (device, chain.surfaces[0])))
                } else {
                    None
                };
                (status, presented)
            };
            if let Some((device, surface)) = presented
                && let Err(error) = crate::services::d3d11::unbind_presented_surface(
                    &shared, memory, device, surface,
                )
            {
                return Ok(error);
            }
            Ok(status)
        },
    );
    let index = registry
        .service_index(super::INTERNAL, name)
        .expect("registered DXGI present");
    registry.dynamic_trampolines().expose(index)
}

/// The actual D3D11 parent device is returned through its own controlling
/// interface. Release the DXGI lock before entering the D3D11 object model.
fn expose_get_device(registry: &mut ImportRegistry, state: &std::sync::Arc<ServicesState>) -> u64 {
    let shared = std::sync::Arc::clone(state);
    registry.register_with_status(
        super::INTERNAL,
        "DeviceSubObject_GetDevice",
        ServiceStatus::Partial,
        move |args: &Win64Args, _: &mut CpuState, memory: &mut GuestMemory| {
            if !write_output(memory, args.r8, 0) {
                return Ok(E_POINTER);
            }
            let device = {
                let d = shared.dxgi.lock().expect("DXGI state");
                let Some(object) = d.live(args.rcx) else {
                    return Ok(DXGI_ERROR_INVALID_CALL);
                };
                match &object.kind {
                    ObjectKind::SwapChain(chain) => chain.device11,
                    ObjectKind::Surface(_) => object
                        .parent
                        .and_then(|parent| chain(&d, parent))
                        .and_then(|chain| chain.device11),
                    _ => None,
                }
            };
            let Some(device) = device else {
                return Ok(E_NOTIMPL);
            };
            Ok(crate::services::d3d11::query_swapchain_device(
                &shared, memory, device, args.rdx, args.r8,
            ))
        },
    );
    let index = registry
        .service_index(super::INTERNAL, "DeviceSubObject_GetDevice")
        .expect("registered DXGI device retrieval");
    registry.dynamic_trampolines().expose(index)
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
    common: [u64; 7],
) -> (Vec<u64>, Vec<u64>) {
    let mut swapchain = common.to_vec();
    let mut surface = common.to_vec();
    let paced_present = expose_paced_present(registry, state, "SwapChain_Present", present);
    let paced_present1 = expose_paced_present(registry, state, "SwapChain1_Present1", present1);
    let buffer = expose_get_buffer(registry, state);
    let get_device = expose_get_device(registry, state);
    let resize_target = expose_resize_target(registry, state);
    let mut slot = |name, method: super::Method| expose(registry, name, state, method);
    swapchain.extend([
        get_device, // IDXGIDeviceSubObject, slot 7
        paced_present,
        buffer,
        slot("SwapChain_SetFullscreenState", unsupported),
        slot("SwapChain_GetFullscreenState", get_fullscreen_state),
        slot("SwapChain_GetDesc", get_desc),
        slot("SwapChain_ResizeBuffers", resize_buffers),
        resize_target,
        slot("SwapChain_GetContainingOutput", unsupported),
        slot("SwapChain_GetFrameStatistics", get_frame_statistics),
        slot("SwapChain_GetLastPresentCount", get_last_present_count),
        // IDXGISwapChain1, slots 18–28.
        slot("SwapChain1_GetDesc1", get_desc1),
        slot("SwapChain1_GetFullscreenDesc", get_fullscreen_desc),
        slot("SwapChain1_GetHwnd", get_hwnd),
        slot("SwapChain1_GetCoreWindow", unsupported),
        paced_present1,
        slot("SwapChain1_IsTemporaryMonoSupported", false_result),
        slot("SwapChain1_GetRestrictToOutput", unsupported),
        slot("SwapChain1_SetBackgroundColor", unsupported),
        slot("SwapChain1_GetBackgroundColor", unsupported),
        slot("SwapChain1_SetRotation", unsupported),
        slot("SwapChain1_GetRotation", unsupported),
        // IDXGISwapChain2, slots 29–35.
        slot("SwapChain2_SetSourceSize", unsupported),
        slot("SwapChain2_GetSourceSize", unsupported),
        slot("SwapChain2_SetMaximumFrameLatency", set_max_latency),
        slot("SwapChain2_GetMaximumFrameLatency", get_max_latency),
        slot(
            "SwapChain2_GetFrameLatencyWaitableObject",
            get_latency_handle,
        ),
        slot("SwapChain2_SetMatrixTransform", unsupported),
        slot("SwapChain2_GetMatrixTransform", unsupported),
        // IDXGISwapChain3, slots 36–39.
        slot("SwapChain3_GetCurrentBackBufferIndex", get_index),
        slot("SwapChain3_CheckColorSpaceSupport", unsupported),
        slot("SwapChain3_SetColorSpace1", unsupported),
        slot("SwapChain3_ResizeBuffers1", unsupported),
    ]);
    surface.extend([
        get_device,
        slot("Surface_GetDesc", get_surface_desc),
        slot("Surface_Map", unsupported),
        slot("Surface_Unmap", unsupported),
    ]);
    (swapchain, surface)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn partial_present_parameters_validate_guest_rectangles_and_signed_scroll_offset() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let desc = Description {
            width: 4,
            height: 2,
            format: 28,
            count: 2,
            scaling: 0,
            effect: 3,
            alpha: 0,
            flags: 0,
        };
        // One dirty rectangle and a 3x1 destination rectangle. Translating
        // the scroll destination by the inverse offset reaches (1,1).
        for (index, word) in [1i32, 0, 2, 1, 0, 0, 3, 1, -1, -1].into_iter().enumerate() {
            memory
                .write_u32(0x1000 + index as u64 * 4, word as u32)
                .unwrap();
        }
        let mut parameters = [0; 32];
        parameters[..4].copy_from_slice(&1u32.to_le_bytes());
        parameters[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
        parameters[16..24].copy_from_slice(&0x1010u64.to_le_bytes());
        parameters[24..32].copy_from_slice(&0x1020u64.to_le_bytes());
        let partial = read_partial_present(&memory, &parameters, desc)
            .unwrap()
            .unwrap();
        assert_eq!(partial.dirty, vec![[1, 0, 2, 1]]);
        assert_eq!(partial.scroll, Some(([0, 0, 3, 1], [1, 1])));
        // A zero dirty count means the complete frame is dirty, even
        // when a valid scroll description is supplied.
        parameters[..4].fill(0);
        assert!(
            read_partial_present(&memory, &parameters, desc)
                .unwrap()
                .is_none()
        );
        parameters[..4].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(
            read_partial_present(&memory, &parameters, Description { effect: 4, ..desc }),
            Err(DXGI_ERROR_UNSUPPORTED)
        ));
        memory.write_u32(0x1020, (-2i32) as u32).unwrap();
        assert!(matches!(
            read_partial_present(&memory, &parameters, desc),
            Err(DXGI_ERROR_INVALID_CALL)
        ));
        memory.write_u32(0x1020, (-1i32) as u32).unwrap();
        memory.write_u32(0x1008, 5).unwrap();
        assert!(matches!(
            read_partial_present(&memory, &parameters, desc),
            Err(DXGI_ERROR_INVALID_CALL)
        ));
        parameters[8..16].copy_from_slice(&0x5000u64.to_le_bytes());
        assert!(matches!(
            read_partial_present(&memory, &parameters, desc),
            Err(E_POINTER)
        ));
    }
}
