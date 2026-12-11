// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded DXGI factory, adapter, and swapchain COM surface.

use super::d3d12_device::{
    FAULT, INVALID, Kind, NO_INTERFACE, OUT_OF_MEMORY, Objects, PRIVATE as D3D_PRIV, RESOURCE,
    ResourceInfo, UNKNOWN, allocate, read_iid, read32,
};
use super::{ServicesState, user32};
use crate::cpu::{CpuState, ExitReason};
use crate::graphics::{GraphicsError, GraphicsHandle, ResourceDimension, SwapChainDesc};
use crate::imports::{CallbackStart, ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "dxgi.dll";
const PRIVATE: &str = "xenora_dxgi_com.dll";

const DXGI_ERROR_INVALID_CALL: u64 = 0x887a_0001;
const DXGI_ERROR_UNSUPPORTED: u64 = 0x887a_0004;

pub(super) const ADAPTER_LUID: u64 = 0x584e_0001;
const APPLE_VENDOR_ID: u32 = 0x106b;
const ADAPTER_DEVICE_ID: u32 = 0x0001;
const DEDICATED_VRAM_BYTES: u64 = 512 * 1024 * 1024;
const SHARED_SYSTEM_BYTES: u64 = 1024 * 1024 * 1024;

const IID_DXGI_OBJECT: [u8; 16] = [
    0xb8, 0x2f, 0xc2, 0xae, 0xf3, 0x76, 0x39, 0x46, 0x9b, 0xe0, 0x28, 0xeb, 0x43, 0xa6, 0x7a, 0x2e,
];
const IID_DXGI_DEVICE_SUB_OBJECT: [u8; 16] = [
    0x79, 0x03, 0x3e, 0x3d, 0xde, 0xf9, 0x58, 0x4d, 0xbb, 0x6c, 0x18, 0xd6, 0x29, 0x92, 0xf1, 0xa6,
];

const IID_DXGI_FACTORY: [u8; 16] = [
    0xec, 0x66, 0x71, 0x7b, 0xc7, 0x21, 0xae, 0x44, 0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69,
];
const IID_DXGI_FACTORY1: [u8; 16] = [
    0x78, 0xae, 0x0a, 0x77, 0x6f, 0xf2, 0xba, 0x4d, 0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87,
];
const IID_DXGI_FACTORY2: [u8; 16] = [
    0x1c, 0x3a, 0xc8, 0x50, 0x72, 0xe0, 0x48, 0x4c, 0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0,
];
const IID_DXGI_FACTORY3: [u8; 16] = [
    0x23, 0x38, 0x48, 0x25, 0x46, 0xcd, 0x7d, 0x4c, 0x86, 0xca, 0x47, 0xaa, 0x95, 0xb8, 0x37, 0xbd,
];
pub(super) const IID_DXGI_FACTORY4: [u8; 16] = [
    0x02, 0xea, 0xc6, 0x1b, 0x36, 0xef, 0x4f, 0x46, 0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a,
];

const IID_DXGI_ADAPTER: [u8; 16] = [
    0xe1, 0xe7, 0x11, 0x24, 0xac, 0x12, 0xcf, 0x4c, 0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0,
];
const IID_DXGI_ADAPTER1: [u8; 16] = [
    0x61, 0x8f, 0x03, 0x29, 0x39, 0x38, 0x26, 0x46, 0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05,
];
const IID_DXGI_ADAPTER2: [u8; 16] = [
    0x0a, 0xae, 0xa1, 0x0a, 0x0e, 0xfa, 0x84, 0x4b, 0x86, 0x44, 0xe0, 0x5f, 0xf8, 0xe5, 0xac, 0xb5,
];
pub(super) const IID_DXGI_ADAPTER3: [u8; 16] = [
    0xa4, 0x67, 0x59, 0x64, 0x92, 0x13, 0x10, 0x43, 0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd,
];

const IID_DXGI_SWAP_CHAIN: [u8; 16] = [
    0xa0, 0x36, 0x0d, 0x31, 0xe7, 0xd2, 0x0a, 0x4c, 0xaa, 0x04, 0x6a, 0x9d, 0x23, 0xb8, 0x88, 0x6a,
];
const IID_DXGI_SWAP_CHAIN1: [u8; 16] = [
    0xf7, 0x45, 0x0a, 0x79, 0x42, 0x0d, 0x76, 0x48, 0x98, 0x3a, 0x0a, 0x55, 0xcf, 0xe6, 0xf4, 0xaa,
];
const IID_DXGI_SWAP_CHAIN2: [u8; 16] = [
    0xc4, 0x2a, 0xbe, 0xa8, 0x9f, 0x19, 0x46, 0x49, 0xb3, 0x31, 0x79, 0x59, 0x9f, 0xb9, 0x8d, 0xeb,
];
pub(super) const IID_DXGI_SWAP_CHAIN3: [u8; 16] = [
    0xdb, 0x9b, 0xd9, 0x94, 0xf8, 0xf1, 0xb0, 0x4a, 0xb2, 0x36, 0x7d, 0xa0, 0x17, 0x0e, 0xda, 0xb1,
];

pub(super) enum DxgiObject {
    Factory { flags: u32 },
    Adapter { _ordinal: u32 },
    SwapChain(SwapChainInfo),
}

pub(super) struct SwapChainInfo {
    pub(super) id: u32,
    pub(super) device_ptr: u64,
    pub(super) queue_ptr: u64,
    pub(super) hwnd: u64,
    pub(super) buffer_usage: u32,
    pub(super) scaling: u32,
    pub(super) alpha_mode: u32,
    pub(super) buffer_ptrs: Vec<u64>,
}

struct Vtables {
    factory: Vec<u64>,
    adapter: Vec<u64>,
    swapchain: Vec<u64>,
}

pub(super) fn is_factory_iid(iid: &[u8; 16]) -> bool {
    matches!(
        *iid,
        IID_DXGI_OBJECT
            | IID_DXGI_FACTORY
            | IID_DXGI_FACTORY1
            | IID_DXGI_FACTORY2
            | IID_DXGI_FACTORY3
            | IID_DXGI_FACTORY4
    )
}

pub(super) fn is_adapter_iid(iid: &[u8; 16]) -> bool {
    matches!(
        *iid,
        IID_DXGI_OBJECT
            | IID_DXGI_ADAPTER
            | IID_DXGI_ADAPTER1
            | IID_DXGI_ADAPTER2
            | IID_DXGI_ADAPTER3
    )
}

pub(super) fn is_swapchain_iid(iid: &[u8; 16]) -> bool {
    matches!(
        *iid,
        IID_DXGI_OBJECT
            | IID_DXGI_DEVICE_SUB_OBJECT
            | IID_DXGI_SWAP_CHAIN
            | IID_DXGI_SWAP_CHAIN1
            | IID_DXGI_SWAP_CHAIN2
            | IID_DXGI_SWAP_CHAIN3
    )
}

fn fault(err: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(err)
}

fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
    buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

#[allow(clippy::too_many_arguments)]
fn create_factory_impl(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtables: &Vtables,
    flags: u32,
    iid_addr: u64,
    out_addr: u64,
    memory: &mut GuestMemory,
    allow_guest_bridge: bool,
) -> Result<CallbackStart, ExitReason> {
    if out_addr == 0 || iid_addr == 0 {
        return Ok(CallbackStart::Return(INVALID));
    }
    if out_addr < iid_addr.saturating_add(16) && iid_addr < out_addr.saturating_add(8) {
        return Ok(CallbackStart::Return(INVALID));
    }
    memory.check_write(out_addr, 8).map_err(fault)?;
    let mut iid = [0u8; 16];
    memory.read_bytes(iid_addr, &mut iid).map_err(fault)?;
    memory.write_u64(out_addr, 0).map_err(fault)?;
    if flags != 0 {
        return Ok(CallbackStart::Return(DXGI_ERROR_UNSUPPORTED));
    }
    if allow_guest_bridge
        && let Some(step) = super::phoenix_provider_services::try_guest_dxgi_factory_start(
            state, iid_addr, out_addr, memory,
        )?
    {
        return Ok(step);
    }
    if iid == [0u8; 16] {
        return Ok(CallbackStart::Return(DXGI_ERROR_UNSUPPORTED));
    }
    if iid != UNKNOWN && !is_factory_iid(&iid) {
        return Ok(CallbackStart::Return(NO_INTERFACE));
    }
    let mut o = objects.lock().unwrap();
    let Some(ptr) = allocate(
        memory,
        &mut o,
        Kind::DxgiFactory,
        GraphicsHandle::NULL,
        None,
        &vtables.factory,
    )?
    else {
        return Ok(CallbackStart::Return(OUT_OF_MEMORY));
    };
    o.0.get_mut(&ptr).unwrap().dxgi = Some(DxgiObject::Factory { flags });
    memory.write_u64(out_addr, ptr).map_err(fault)?;
    Ok(CallbackStart::Return(0))
}

fn allocate_adapter(
    objects: &Mutex<Objects>,
    vtables: &Vtables,
    factory_ptr: u64,
    memory: &mut GuestMemory,
    out_addr: u64,
) -> Result<u64, ExitReason> {
    let mut o = objects.lock().unwrap();
    let Some(factory) = o.0.get(&factory_ptr) else {
        return Ok(INVALID);
    };
    if factory.kind != Kind::DxgiFactory {
        return Ok(INVALID);
    }
    let Some(ptr) = allocate(
        memory,
        &mut o,
        Kind::DxgiAdapter,
        GraphicsHandle::NULL,
        Some(factory_ptr),
        &vtables.adapter,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    o.0.get_mut(&ptr).unwrap().dxgi = Some(DxgiObject::Adapter { _ordinal: 0 });
    memory.write_u64(out_addr, ptr).map_err(fault)?;
    Ok(0)
}

fn enum_adapters(
    objects: &Mutex<Objects>,
    vtables: &Vtables,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r8 == 0 {
        return Ok(INVALID);
    }
    m.check_write(a.r8, 8).map_err(fault)?;
    m.write_u64(a.r8, 0).map_err(fault)?;
    if a.rdx as u32 != 0 {
        return Ok(DXGI_ERROR_NOT_FOUND);
    }
    allocate_adapter(objects, vtables, a.rcx, m, a.r8)
}

fn enum_adapter_by_luid(
    objects: &Mutex<Objects>,
    vtables: &Vtables,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 == 0 {
        return Ok(INVALID);
    }
    m.check_write(a.r9, 8).map_err(fault)?;
    m.write_u64(a.r9, 0).map_err(fault)?;
    let Some(iid) = read_iid(m, a.r8)? else {
        return Ok(INVALID);
    };
    if iid != UNKNOWN && !is_adapter_iid(&iid) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx != ADAPTER_LUID {
        return Ok(DXGI_ERROR_NOT_FOUND);
    }
    allocate_adapter(objects, vtables, a.rcx, m, a.r9)
}

fn allocate_backbuffer_com_objects(
    memory: &mut GuestMemory,
    o: &mut Objects,
    handles: &[GraphicsHandle],
    device_ptr: u64,
    bytes: usize,
) -> Result<Option<Vec<u64>>, ExitReason> {
    let vt = o.2.clone();
    let mut ptrs = Vec::with_capacity(handles.len());
    for &handle in handles {
        let Some(ptr) = allocate(memory, o, Kind::Resource, handle, Some(device_ptr), &vt)? else {
            for allocated in ptrs {
                if let Some(obj) = o.0.remove(&allocated)
                    && let Some(parent) = obj.parent
                    && let Some(p) = o.0.get_mut(&parent)
                {
                    p.references = p.references.saturating_sub(1);
                }
                memory.release_heap_allocation(crate::memory::PROCESS_HEAP, allocated);
            }
            return Ok(None);
        };
        o.0.get_mut(&ptr).unwrap().resource = Some(ResourceInfo {
            bytes,
            upload: None,
            dimension: ResourceDimension::Texture2D,
            width: 0,
            height: 0,
            mip_levels: 1,
            format: 28,
            initial_state: 0, // PRESENT
            flags: 1,         // ALLOW_RENDER_TARGET
            device_ptr,
            maps: 0,
        });
        ptrs.push(ptr);
    }
    Ok(Some(ptrs))
}

fn create_swapchain_for_hwnd(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vtables: &Vtables,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let fullscreen_desc = a.get(4, m).map_err(fault)?;
    let restrict_output = a.get(5, m).map_err(fault)?;
    let out_addr = a.get(6, m).map_err(fault)?;
    if out_addr == 0 {
        return Ok(INVALID);
    }
    m.check_write(out_addr, 8).map_err(fault)?;
    m.write_u64(out_addr, 0).map_err(fault)?;
    if a.rdx == 0 || a.r8 == 0 || a.r9 == 0 {
        return Ok(INVALID);
    }
    if restrict_output != 0 {
        return Ok(DXGI_ERROR_UNSUPPORTED);
    }
    if fullscreen_desc != 0 {
        // Validate pointer readability even for windowed swapchains.
        let mut fs = [0u8; 24];
        m.read_bytes(fullscreen_desc, &mut fs).map_err(fault)?;
    }
    let Some((win_w, win_h)) = state.windows.lock().unwrap().client_extent(a.r8) else {
        return Ok(DXGI_ERROR_INVALID_CALL);
    };
    let mut raw = [0u8; 48];
    m.read_bytes(a.r9, &mut raw).map_err(fault)?;
    let raw_w = read32(&raw, 0);
    let raw_h = read32(&raw, 4);
    let width = if raw_w == 0 { win_w } else { raw_w };
    let height = if raw_h == 0 { win_h } else { raw_h };
    let format = read32(&raw, 8);
    let stereo = read32(&raw, 12);
    let sample_count = read32(&raw, 16);
    let sample_quality = read32(&raw, 20);
    let buffer_usage = read32(&raw, 24);
    let buffer_count = read32(&raw, 28);
    let scaling = read32(&raw, 32);
    let swap_effect = read32(&raw, 36);
    let alpha_mode = read32(&raw, 40);
    let flags = read32(&raw, 44);
    if stereo != 0
        || sample_count != 1
        || sample_quality != 0
        || buffer_usage & 0x20 == 0
        || flags & !0x802 != 0
    {
        return Ok(DXGI_ERROR_UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(factory_obj) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if factory_obj.kind != Kind::DxgiFactory {
        return Ok(INVALID);
    }
    let Some(queue_obj) = o.0.get(&a.rdx) else {
        return Ok(DXGI_ERROR_INVALID_CALL);
    };
    if queue_obj.kind != Kind::Queue {
        return Ok(DXGI_ERROR_INVALID_CALL);
    }
    let queue_handle = queue_obj.handle;
    let Some(device_ptr) = queue_obj.parent else {
        return Err(FAULT);
    };
    let Some(device_obj) = o.0.get(&device_ptr) else {
        return Err(FAULT);
    };
    if device_obj.kind != Kind::Device {
        return Err(FAULT);
    }
    let device_handle = device_obj.handle;

    let sc_desc = SwapChainDesc {
        queue: queue_handle,
        device: device_handle,
        hwnd: a.r8,
        width,
        height,
        format,
        buffer_count,
        swap_effect,
        flags,
    };
    let (sc_id, handles) = {
        let mut g = state.graphics.lock().unwrap();
        match g.create_swapchain_resources(sc_desc) {
            Ok(pair) => pair,
            Err(_) => return Ok(DXGI_ERROR_UNSUPPORTED),
        }
    };
    let bytes = (width as usize) * (height as usize) * 4;
    let Some(buffer_ptrs) =
        allocate_backbuffer_com_objects(m, &mut o, &handles, device_ptr, bytes)?
    else {
        let mut g = state.graphics.lock().unwrap();
        if let Ok(hs) = g.destroy_swapchain(sc_id) {
            for h in hs {
                let _ = g.destroy_resource(h);
            }
        }
        return Ok(OUT_OF_MEMORY);
    };
    let Some(sc_ptr) = allocate(
        m,
        &mut o,
        Kind::DxgiSwapChain,
        GraphicsHandle::NULL,
        Some(a.rcx),
        &vtables.swapchain,
    )?
    else {
        let mut g = state.graphics.lock().unwrap();
        for buf_ptr in buffer_ptrs {
            if let Some(obj) = o.0.remove(&buf_ptr) {
                if let Some(p) = obj.parent.and_then(|pp| o.0.get_mut(&pp)) {
                    p.references = p.references.saturating_sub(1);
                }
                let _ = g.destroy_resource(obj.handle);
            }
            m.release_heap_allocation(crate::memory::PROCESS_HEAP, buf_ptr);
        }
        let _ = g.destroy_swapchain(sc_id);
        return Ok(OUT_OF_MEMORY);
    };
    // SwapChain retains one COM ref to the queue it presents through.
    o.0.get_mut(&a.rdx).ok_or(FAULT)?.references += 1;
    o.0.get_mut(&sc_ptr).unwrap().dxgi = Some(DxgiObject::SwapChain(SwapChainInfo {
        id: sc_id,
        device_ptr,
        queue_ptr: a.rdx,
        hwnd: a.r8,
        buffer_usage,
        scaling,
        alpha_mode,
        buffer_ptrs,
    }));
    m.write_u64(out_addr, sc_ptr).map_err(fault)?;
    Ok(0)
}

fn adapter_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
    let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::DxgiAdapter) else {
        return Err(FAULT);
    };
    if matches!(name, "AdapterGetParent") {
        if a.r8 == 0 {
            return Ok(INVALID);
        }
        m.check_write(a.r8, 8).map_err(fault)?;
        m.write_u64(a.r8, 0).map_err(fault)?;
        let Some(iid) = read_iid(m, a.rdx)? else {
            return Ok(INVALID);
        };
        let Some(parent_ptr) = obj.parent else {
            return Ok(NO_INTERFACE);
        };
        if iid != UNKNOWN && !is_factory_iid(&iid) {
            return Ok(NO_INTERFACE);
        }
        drop(o);
        let mut o = objects.lock().unwrap();
        let Some(parent) = o.0.get_mut(&parent_ptr) else {
            return Err(FAULT);
        };
        parent.references = parent.references.saturating_add(1);
        m.write_u64(a.r8, parent_ptr).map_err(fault)?;
        return Ok(0);
    }
    match name {
        "AdapterEnumOutputs" => {
            if a.r8 != 0 {
                m.check_write(a.r8, 8).map_err(fault)?;
                m.write_u64(a.r8, 0).map_err(fault)?;
            }
            Ok(DXGI_ERROR_NOT_FOUND)
        }
        "AdapterCheckInterface" => Ok(DXGI_ERROR_UNSUPPORTED),
        "AdapterGetDesc" | "AdapterGetDesc1" | "AdapterGetDesc2" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            let size = match name {
                "AdapterGetDesc" => 304,
                "AdapterGetDesc1" => 312,
                _ => 320,
            };
            m.check_write(a.rdx, size).map_err(fault)?;
            let mut buf = vec![0u8; size];
            for (idx, ch) in "Apple Silicon Metal (Xenora)".encode_utf16().enumerate() {
                let off = idx * 2;
                buf[off..off + 2].copy_from_slice(&ch.to_le_bytes());
            }
            write_u32_le(&mut buf, 256, APPLE_VENDOR_ID);
            write_u32_le(&mut buf, 260, ADAPTER_DEVICE_ID);
            write_u32_le(&mut buf, 268, 1);
            write_u64_le(&mut buf, 272, DEDICATED_VRAM_BYTES);
            write_u64_le(&mut buf, 288, SHARED_SYSTEM_BYTES);
            write_u64_le(&mut buf, 296, ADAPTER_LUID);
            m.write_bytes(a.rdx, &buf).map_err(fault)?;
            Ok(0)
        }
        "AdapterQueryVideoMemory" => {
            if a.r9 == 0 {
                return Ok(INVALID);
            }
            if a.rdx as u32 != 0 || a.r8 as u32 > 1 {
                return Ok(INVALID);
            }
            m.check_write(a.r9, 24).map_err(fault)?;
            let usage = state
                .graphics
                .lock()
                .unwrap()
                .total_allocated_resource_bytes() as u64;
            let budget = if a.r8 as u32 == 0 {
                DEDICATED_VRAM_BYTES
            } else {
                SHARED_SYSTEM_BYTES
            };
            let mut info = [0u8; 24];
            write_u64_le(&mut info, 0, budget);
            write_u64_le(&mut info, 8, usage);
            write_u64_le(&mut info, 16, budget / 2);
            m.write_bytes(a.r9, &info).map_err(fault)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

fn swapchain_present_impl(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    sc_ptr: u64,
    sync_interval: u32,
    flags: u32,
    present_params: Option<u64>,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    if let Some(params_addr) = present_params
        && params_addr != 0
    {
        let mut raw = [0u8; 32];
        m.read_bytes(params_addr, &mut raw).map_err(fault)?;
        let dirty_count = read32(&raw, 0);
        let dirty_ptr = super::d3d12_device::read64(&raw, 8);
        if dirty_count > 0 && (dirty_ptr == 0 || !m.can_read(dirty_ptr, dirty_count as usize * 16))
        {
            return Ok(INVALID);
        }
    }
    let sc_id = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&sc_ptr).filter(|x| x.kind == Kind::DxgiSwapChain) else {
            return Err(FAULT);
        };
        let Some(DxgiObject::SwapChain(sc)) = &obj.dxgi else {
            return Err(FAULT);
        };
        sc.id
    };
    let mut g = state.graphics.lock().unwrap();
    match g.present_swapchain(sc_id, sync_interval, flags) {
        Ok(_) => Ok(0),
        Err(GraphicsError::Unsupported(_)) => Ok(DXGI_ERROR_INVALID_CALL),
        Err(_) => Ok(DXGI_ERROR_INVALID_CALL),
    }
}

#[allow(clippy::too_many_arguments)]
fn swapchain_resize_impl(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    sc_ptr: u64,
    buffer_count: u32,
    width: u32,
    height: u32,
    new_format: u32,
    flags: u32,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if flags & !0x802 != 0 {
        return Ok(DXGI_ERROR_UNSUPPORTED);
    }
    let hwnd = {
        let o = objects.lock().unwrap();
        let Some(obj) = o.0.get(&sc_ptr).filter(|x| x.kind == Kind::DxgiSwapChain) else {
            return Err(FAULT);
        };
        let Some(DxgiObject::SwapChain(sc)) = &obj.dxgi else {
            return Err(FAULT);
        };
        sc.hwnd
    };
    let Some((win_w, win_h)) = state.windows.lock().unwrap().client_extent(hwnd) else {
        return Ok(DXGI_ERROR_INVALID_CALL);
    };
    let req_w = if width == 0 { win_w } else { width };
    let req_h = if height == 0 { win_h } else { height };

    let mut o = objects.lock().unwrap();
    let (sc_id, device_ptr, old_ptrs) = {
        let obj = o.0.get(&sc_ptr).ok_or(FAULT)?;
        let Some(DxgiObject::SwapChain(sc)) = &obj.dxgi else {
            return Err(FAULT);
        };
        for &buf_ptr in &sc.buffer_ptrs {
            let Some(buf_obj) = o.0.get(&buf_ptr) else {
                return Ok(DXGI_ERROR_INVALID_CALL);
            };
            if buf_obj.references > 1 {
                return Ok(DXGI_ERROR_INVALID_CALL);
            }
        }
        (sc.id, sc.device_ptr, sc.buffer_ptrs.clone())
    };

    let (old_handles, new_handles, new_desc) = {
        let mut g = state.graphics.lock().unwrap();
        match g.resize_swapchain_resources(sc_id, buffer_count, req_w, req_h, new_format, flags) {
            Ok((old_h, new_h)) => (old_h, new_h, g.swapchain_desc(sc_id).map_err(|_| FAULT)?),
            Err(GraphicsError::ResourceLifetimeViolation) => return Ok(DXGI_ERROR_INVALID_CALL),
            Err(_) => return Ok(DXGI_ERROR_UNSUPPORTED),
        }
    };
    let _ = old_handles;
    let new_bytes = (new_desc.width as usize) * (new_desc.height as usize) * 4;
    let Some(new_ptrs) =
        allocate_backbuffer_com_objects(m, &mut o, &new_handles, device_ptr, new_bytes)?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    for old_ptr in old_ptrs {
        if let Some(old_obj) = o.0.remove(&old_ptr)
            && let Some(parent) = old_obj.parent
            && let Some(p) = o.0.get_mut(&parent)
        {
            p.references = p.references.saturating_sub(1);
        }
        if !m.release_heap_allocation(crate::memory::PROCESS_HEAP, old_ptr) {
            return Err(FAULT);
        }
    }
    let Some(DxgiObject::SwapChain(sc)) = o.0.get_mut(&sc_ptr).and_then(|x| x.dxgi.as_mut()) else {
        return Err(FAULT);
    };
    sc.buffer_ptrs = new_ptrs;
    Ok(0)
}

fn swapchain_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    match name {
        "SwapPresent" => {
            return swapchain_present_impl(
                state,
                objects,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                None,
                m,
            );
        }
        "SwapPresent1" => {
            return swapchain_present_impl(
                state,
                objects,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                Some(a.r9),
                m,
            );
        }
        "SwapResizeBuffersWithFormat" => {
            // Standard ResizeBuffers(BufferCount, Width, Height, NewFormat, SwapChainFlags)
            let new_format = a.get(4, m).map_err(fault)? as u32;
            let flags = a.get(5, m).map_err(fault)? as u32;
            return swapchain_resize_impl(
                state,
                objects,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                a.r9 as u32,
                new_format,
                flags,
                m,
            );
        }
        "SwapResizeBuffers1" => {
            let new_format = a.get(4, m).map_err(fault)? as u32;
            let flags = a.get(5, m).map_err(fault)? as u32;
            let node_mask_ptr = a.get(6, m).map_err(fault)?;
            let queue_array_ptr = a.get(7, m).map_err(fault)?;
            let count = (a.rdx as u32) as usize;
            let expected_queue = {
                let o = objects.lock().unwrap();
                let Some(DxgiObject::SwapChain(sc)) = o.0.get(&a.rcx).and_then(|x| x.dxgi.as_ref())
                else {
                    return Err(FAULT);
                };
                sc.queue_ptr
            };
            if node_mask_ptr != 0 {
                if count == 0 || !m.can_read(node_mask_ptr, count * 4) {
                    return Ok(INVALID);
                }
                for i in 0..count {
                    let mask = m.read_u32(node_mask_ptr + i as u64 * 4).map_err(fault)?;
                    if mask > 1 {
                        return Ok(DXGI_ERROR_UNSUPPORTED);
                    }
                }
            }
            if queue_array_ptr != 0 {
                if count == 0 || !m.can_read(queue_array_ptr, count * 8) {
                    return Ok(INVALID);
                }
                for i in 0..count {
                    let q = m.read_u64(queue_array_ptr + i as u64 * 8).map_err(fault)?;
                    if q != expected_queue {
                        return Ok(DXGI_ERROR_INVALID_CALL);
                    }
                }
            }
            return swapchain_resize_impl(
                state,
                objects,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                a.r9 as u32,
                new_format,
                flags,
                m,
            );
        }
        _ => {}
    }

    let mut o = objects.lock().unwrap();
    let (sc_id, parent_ptr, device_ptr, hwnd, buffer_usage, scaling, alpha_mode, buffer_ptrs) = {
        let Some(obj) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::DxgiSwapChain) else {
            return Err(FAULT);
        };
        let Some(DxgiObject::SwapChain(sc)) = &obj.dxgi else {
            return Err(FAULT);
        };
        (
            sc.id,
            obj.parent,
            sc.device_ptr,
            sc.hwnd,
            sc.buffer_usage,
            sc.scaling,
            sc.alpha_mode,
            sc.buffer_ptrs.clone(),
        )
    };

    match name {
        "SwapGetParent" => {
            if a.r8 == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 8).map_err(fault)?;
            m.write_u64(a.r8, 0).map_err(fault)?;
            let Some(iid) = read_iid(m, a.rdx)? else {
                return Ok(INVALID);
            };
            let Some(fp) = parent_ptr else {
                return Ok(NO_INTERFACE);
            };
            if iid != UNKNOWN && !is_factory_iid(&iid) {
                return Ok(NO_INTERFACE);
            }
            let f = o.0.get_mut(&fp).ok_or(FAULT)?;
            f.references = f.references.saturating_add(1);
            m.write_u64(a.r8, fp).map_err(fault)?;
            Ok(0)
        }
        "SwapGetDevice" => {
            if a.r8 == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 8).map_err(fault)?;
            m.write_u64(a.r8, 0).map_err(fault)?;
            let Some(iid) = read_iid(m, a.rdx)? else {
                return Ok(INVALID);
            };
            if iid != UNKNOWN && !super::d3d12_device::is_device_iid(&iid) {
                return Ok(NO_INTERFACE);
            }
            let dev = o.0.get_mut(&device_ptr).ok_or(FAULT)?;
            dev.references = dev.references.saturating_add(1);
            m.write_u64(a.r8, device_ptr).map_err(fault)?;
            Ok(0)
        }
        "SwapGetBuffer" => {
            if a.r9 == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.r9, 8).map_err(fault)?;
            m.write_u64(a.r9, 0).map_err(fault)?;
            let Some(iid) = read_iid(m, a.r8)? else {
                return Ok(INVALID);
            };
            if iid != UNKNOWN && iid != RESOURCE {
                return Ok(NO_INTERFACE);
            }
            let idx = a.rdx as u32 as usize;
            let Some(&buf_ptr) = buffer_ptrs.get(idx) else {
                return Ok(DXGI_ERROR_INVALID_CALL);
            };
            let buf = o.0.get_mut(&buf_ptr).ok_or(FAULT)?;
            let Some(next) = buf.references.checked_add(1) else {
                return Ok(OUT_OF_MEMORY);
            };
            buf.references = next;
            m.write_u64(a.r9, buf_ptr).map_err(fault)?;
            Ok(0)
        }
        "SwapGetDesc" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.rdx, 72).map_err(fault)?;
            let desc = state
                .graphics
                .lock()
                .unwrap()
                .swapchain_desc(sc_id)
                .map_err(|_| FAULT)?;
            let mut buf = [0u8; 72];
            write_u32_le(&mut buf, 0, desc.width);
            write_u32_le(&mut buf, 4, desc.height);
            write_u32_le(&mut buf, 8, 60);
            write_u32_le(&mut buf, 12, 1);
            write_u32_le(&mut buf, 16, desc.format);
            write_u32_le(&mut buf, 24, scaling);
            write_u32_le(&mut buf, 28, 1);
            write_u32_le(&mut buf, 36, buffer_usage);
            write_u32_le(&mut buf, 40, desc.buffer_count);
            write_u64_le(&mut buf, 48, hwnd);
            write_u32_le(&mut buf, 56, 1);
            write_u32_le(&mut buf, 60, desc.swap_effect);
            write_u32_le(&mut buf, 64, desc.flags);
            m.write_bytes(a.rdx, &buf).map_err(fault)?;
            Ok(0)
        }
        "SwapGetDesc1" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.rdx, 48).map_err(fault)?;
            let desc = state
                .graphics
                .lock()
                .unwrap()
                .swapchain_desc(sc_id)
                .map_err(|_| FAULT)?;
            let mut buf = [0u8; 48];
            write_u32_le(&mut buf, 0, desc.width);
            write_u32_le(&mut buf, 4, desc.height);
            write_u32_le(&mut buf, 8, desc.format);
            write_u32_le(&mut buf, 16, 1);
            write_u32_le(&mut buf, 24, buffer_usage);
            write_u32_le(&mut buf, 28, desc.buffer_count);
            write_u32_le(&mut buf, 32, scaling);
            write_u32_le(&mut buf, 36, desc.swap_effect);
            write_u32_le(&mut buf, 40, alpha_mode);
            write_u32_le(&mut buf, 44, desc.flags);
            m.write_bytes(a.rdx, &buf).map_err(fault)?;
            Ok(0)
        }
        "SwapGetHwnd" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.rdx, 8).map_err(fault)?;
            m.write_u64(a.rdx, hwnd).map_err(fault)?;
            Ok(0)
        }
        "SwapGetCurrentIndex" => {
            let idx = state
                .graphics
                .lock()
                .unwrap()
                .swapchain_current_index(sc_id)
                .map_err(|_| FAULT)?;
            Ok(u64::from(idx))
        }
        "SwapGetLastPresentCount" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.rdx, 4).map_err(fault)?;
            let count = state
                .graphics
                .lock()
                .unwrap()
                .swapchain_present_count(sc_id)
                .map_err(|_| FAULT)?;
            m.write_u32(a.rdx, count).map_err(fault)?;
            Ok(0)
        }
        "SwapGetFrameStats" => {
            if a.rdx == 0 {
                return Ok(INVALID);
            }
            m.check_write(a.rdx, 32).map_err(fault)?;
            let g = state.graphics.lock().unwrap();
            let count = g.swapchain_present_count(sc_id).map_err(|_| FAULT)?;
            let latest_ns = g
                .last_swapchain_presentation
                .lock()
                .unwrap()
                .as_ref()
                .map(|f| f.presented_ns)
                .unwrap_or(0);
            let mut buf = [0u8; 32];
            write_u32_le(&mut buf, 0, count);
            write_u32_le(&mut buf, 4, count);
            write_u32_le(&mut buf, 8, count);
            write_u64_le(&mut buf, 16, latest_ns);
            write_u64_le(&mut buf, 24, latest_ns);
            m.write_bytes(a.rdx, &buf).map_err(fault)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
) {
    let tr_d3d = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(D3D_PRIV, name).unwrap())
    };
    let base = [
        tr_d3d(registry, "QueryInterface"),
        tr_d3d(registry, "AddRef"),
        tr_d3d(registry, "Release"),
    ];
    let unsupported = tr_d3d(registry, "Unsupported");

    for name in [
        "FactoryMakeWindowAssoc",
        "FactoryIsCurrent",
        "FactoryFalse",
        "FactoryGetFlags",
        "AdapterGetParent",
        "AdapterEnumOutputs",
        "AdapterCheckInterface",
        "AdapterGetDesc",
        "AdapterGetDesc1",
        "AdapterGetDesc2",
        "AdapterQueryVideoMemory",
        "SwapGetParent",
        "SwapGetDevice",
        "SwapPresent",
        "SwapGetBuffer",
        "SwapGetDesc",
        "SwapResizeBuffersWithFormat",
        "SwapGetFrameStats",
        "SwapGetLastPresentCount",
        "SwapGetDesc1",
        "SwapGetHwnd",
        "SwapPresent1",
        "SwapGetCurrentIndex",
        "SwapResizeBuffers1",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            match name {
                "FactoryMakeWindowAssoc" => Ok(0),
                "FactoryIsCurrent" => Ok(1),
                "FactoryFalse" => Ok(0),
                "FactoryGetFlags" => {
                    let guard = o.lock().unwrap();
                    let Some(DxgiObject::Factory { flags }) =
                        guard.0.get(&a.rcx).and_then(|x| x.dxgi.as_ref())
                    else {
                        return Err(FAULT);
                    };
                    Ok(u64::from(*flags))
                }
                s if s.starts_with("Adapter") => adapter_method(s, &st, &o, a, m),
                s => swapchain_method(s, &st, &o, a, m),
            }
        });
    }

    let tr = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };

    let mut factory_vt = vec![unsupported; 28];
    factory_vt[..3].copy_from_slice(&base);
    factory_vt[8] = tr(registry, "FactoryMakeWindowAssoc");
    factory_vt[13] = tr(registry, "FactoryIsCurrent");
    factory_vt[14] = tr(registry, "FactoryFalse");
    factory_vt[25] = tr(registry, "FactoryGetFlags");

    let mut adapter_vt = vec![unsupported; 18];
    adapter_vt[..3].copy_from_slice(&base);
    adapter_vt[6] = tr(registry, "AdapterGetParent");
    adapter_vt[7] = tr(registry, "AdapterEnumOutputs");
    adapter_vt[8] = tr(registry, "AdapterGetDesc");
    adapter_vt[9] = tr(registry, "AdapterCheckInterface");
    adapter_vt[10] = tr(registry, "AdapterGetDesc1");
    adapter_vt[11] = tr(registry, "AdapterGetDesc2");
    adapter_vt[14] = tr(registry, "AdapterQueryVideoMemory");

    let mut swapchain_vt = vec![unsupported; 40];
    swapchain_vt[..3].copy_from_slice(&base);
    swapchain_vt[6] = tr(registry, "SwapGetParent");
    swapchain_vt[7] = tr(registry, "SwapGetDevice");
    swapchain_vt[8] = tr(registry, "SwapPresent");
    swapchain_vt[9] = tr(registry, "SwapGetBuffer");
    swapchain_vt[12] = tr(registry, "SwapGetDesc");
    swapchain_vt[13] = tr(registry, "SwapResizeBuffersWithFormat");
    swapchain_vt[16] = tr(registry, "SwapGetFrameStats");
    swapchain_vt[17] = tr(registry, "SwapGetLastPresentCount");
    swapchain_vt[18] = tr(registry, "SwapGetDesc1");
    swapchain_vt[20] = tr(registry, "SwapGetHwnd");
    swapchain_vt[22] = tr(registry, "SwapPresent1");
    swapchain_vt[23] = tr(registry, "FactoryFalse");
    swapchain_vt[36] = tr(registry, "SwapGetCurrentIndex");
    swapchain_vt[39] = tr(registry, "SwapResizeBuffers1");

    let shared_vts = Arc::new(Vtables {
        factory: factory_vt,
        adapter: adapter_vt,
        swapchain: swapchain_vt,
    });

    for name in [
        "FactoryEnumAdapters",
        "FactoryEnumAdapters1",
        "FactoryCreateSwapChainForHwnd",
        "FactoryEnumAdapterByLuid",
    ] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        let vts = Arc::clone(&shared_vts);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            match name {
                "FactoryEnumAdapters" | "FactoryEnumAdapters1" => enum_adapters(&o, &vts, a, m),
                "FactoryEnumAdapterByLuid" => enum_adapter_by_luid(&o, &vts, a, m),
                _ => create_swapchain_for_hwnd(&st, &o, &vts, a, m),
            }
        });
    }

    // Build final factory vtable with all factory-method trampolines installed.
    let mut factory_vt_final = shared_vts.factory.clone();
    factory_vt_final[7] = tr(registry, "FactoryEnumAdapters");
    factory_vt_final[12] = tr(registry, "FactoryEnumAdapters1");
    factory_vt_final[15] = tr(registry, "FactoryCreateSwapChainForHwnd");
    factory_vt_final[26] = tr(registry, "FactoryEnumAdapterByLuid");
    let final_vts = Arc::new(Vtables {
        factory: factory_vt_final,
        adapter: shared_vts.adapter.clone(),
        swapchain: shared_vts.swapchain.clone(),
    });

    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    let vts = Arc::clone(&final_vts);
    registry.register_callback_task(
        DLL,
        "CreateDXGIFactory2",
        ServiceStatus::Partial,
        move |a, _, m, _| create_factory_impl(&st, &o, &vts, a.rcx as u32, a.rdx, a.r8, m, true),
    );

    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    let vts = Arc::clone(&final_vts);
    registry.register_callback_task(
        DLL,
        "CreateDXGIFactory1",
        ServiceStatus::Partial,
        move |a, _, m, _| create_factory_impl(&st, &o, &vts, 0, a.rcx, a.rdx, m, false),
    );

    // D3D11 object-model layer: assemble and install the synthetic COM
    // vtables. The ported method implementations below are dormant without
    // this wiring; object creation validates against empty vtables otherwise.
    let common = [
        expose(registry, "QueryInterface", state, query_interface),
        expose(registry, "AddRef", state, add_ref),
        expose(registry, "Release", state, release),
        expose(registry, "SetPrivateData", state, self::unsupported),
        expose(
            registry,
            "SetPrivateDataInterface",
            state,
            self::unsupported,
        ),
        expose(registry, "GetPrivateData", state, self::unsupported),
        expose(registry, "GetParent", state, get_parent),
    ];
    let mut factory = common.to_vec();
    // IDXGIFactory, IDXGIFactory1, IDXGIFactory2, IDXGIFactory3, IDXGIFactory4.
    for (name, method) in [
        ("EnumAdapters", d11_enum_adapters as Method),
        ("MakeWindowAssociation", make_window_association),
        ("GetWindowAssociation", get_window_association),
        ("CreateSwapChain", swapchain::create_swapchain),
        ("CreateSoftwareAdapter", self::unsupported),
        ("EnumAdapters1", d11_enum_adapters),
        ("IsCurrent", is_current),
        ("IsWindowedStereoEnabled", stereo_disabled),
    ] {
        factory.push(expose(registry, name, state, method));
    }
    factory.push(swapchain::expose_create_swapchain_for_hwnd(registry, state));
    for (name, method) in [
        ("CreateSwapChainForCoreWindow", self::unsupported as Method),
        ("GetSharedResourceAdapterLuid", self::unsupported),
        ("RegisterStereoStatusWindow", self::unsupported),
        ("RegisterStereoStatusEvent", self::unsupported),
        ("UnregisterStereoStatus", self::unsupported),
        ("RegisterOcclusionStatusWindow", self::unsupported),
        ("RegisterOcclusionStatusEvent", self::unsupported),
        ("UnregisterOcclusionStatus", self::unsupported),
        ("CreateSwapChainForComposition", self::unsupported),
        ("GetCreationFlags", creation_flags),
        ("EnumAdapterByLuid", d11_enum_adapter_by_luid),
        ("EnumWarpAdapter", self::unsupported),
    ] {
        factory.push(expose(registry, name, state, method));
    }
    let mut adapter = common.to_vec();
    for (name, method) in [
        ("EnumOutputs", enum_outputs as Method),
        ("AdapterGetDesc", get_adapter_desc),
        ("CheckInterfaceSupport", self::unsupported),
        ("GetDesc1", get_adapter_desc1),
        ("GetDesc2", get_adapter_desc2),
    ] {
        adapter.push(expose(registry, name, state, method));
    }
    let mut output = common.to_vec();
    output.extend([
        expose(registry, "OutputGetDesc", state, output_desc),
        expose(registry, "GetDisplayModeList", state, display_modes),
        expose(
            registry,
            "FindClosestMatchingMode",
            state,
            self::unsupported,
        ),
        expose_wait_for_vblank(registry, state),
    ]);
    for (name, method) in [
        ("TakeOwnership", self::unsupported as Method),
        ("ReleaseOwnership", self::unsupported),
        ("GetGammaControlCapabilities", self::unsupported),
        ("SetGammaControl", self::unsupported),
        ("GetGammaControl", self::unsupported),
        ("SetDisplaySurface", self::unsupported),
        ("GetDisplaySurfaceData", self::unsupported),
        ("GetFrameStatistics", self::unsupported),
    ] {
        output.push(expose(registry, name, state, method));
    }
    let (swapchain, surface) = swapchain::register(registry, state, common);
    state.dxgi.lock().expect("DXGI state").vtables = D11Vtables {
        factory,
        adapter,
        output,
        swapchain,
        surface,
    };
}

#[cfg(test)]
mod tests {
    use super::super::d3d12_device::DEVICE;
    use super::*;
    use crate::cpu::CpuState;
    use crate::graphics::GraphicsBackendId;
    use crate::memory::MemoryPermissions;

    fn call_cb(
        registry: &ImportRegistry,
        name: &str,
        memory: &mut GuestMemory,
        args: [u64; 4],
    ) -> u64 {
        match registry
            .start_callback_task(
                DLL,
                &crate::import_table::ImportName::Name(name.to_owned()),
                &Win64Args {
                    rcx: args[0],
                    rdx: args[1],
                    r8: args[2],
                    r9: args[3],
                    rsp: 0x8000,
                },
                0,
                memory,
                0x9000,
            )
            .unwrap()
        {
            CallbackStart::Return(val) => val,
            _ => panic!("unexpected guest callback step in test"),
        }
    }

    fn call_priv(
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

    fn call_vtable(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        obj_ptr: u64,
        slot: usize,
        args: [u64; 3],
    ) -> u64 {
        let vt_ptr = memory.read_u64(obj_ptr).unwrap();
        let trampoline_addr = memory.read_u64(vt_ptr + slot as u64 * 8).unwrap();
        let entry = registry
            .descriptor_at_trampoline(trampoline_addr)
            .expect("valid COM slot trampoline");
        let mut cpu = CpuState::new(0x1000, 0x8000);
        (entry.handler)(
            &Win64Args {
                rcx: obj_ptr,
                rdx: args[0],
                r8: args[1],
                r9: args[2],
                rsp: 0x8000,
            },
            &mut cpu,
            memory,
        )
        .unwrap()
    }

    fn setup() -> (
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
        Arc<Mutex<Objects>>,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        super::super::user32::register(&mut registry, &state);
        let objects = super::super::d3d12_device::register_objects(&mut registry, &state);
        register(&mut registry, &state, &objects);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x8000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x10000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        (state, registry, memory, objects)
    }

    #[test]
    fn dxgi_factory_adapter_enumeration_and_com_identity() {
        let (_st, r, mut m, objects) = setup();
        m.write_bytes(0x10000, &IID_DXGI_FACTORY4).unwrap();
        m.write_bytes(0x10020, &IID_DXGI_FACTORY2).unwrap();
        m.write_bytes(0x10040, &IID_DXGI_ADAPTER3).unwrap();
        m.write_bytes(0x10060, &IID_DXGI_ADAPTER1).unwrap();
        m.write_bytes(0x10080, &DEVICE).unwrap();
        m.write_bytes(0x100a0, &UNKNOWN).unwrap();

        // Debug flags rejected cleanly.
        assert_eq!(
            call_cb(&r, "CreateDXGIFactory2", &mut m, [1, 0x10000, 0x10100, 0]),
            DXGI_ERROR_UNSUPPORTED
        );
        // Zero IID rejected cleanly for phoenix_provider_services parity.
        assert_eq!(
            call_cb(&r, "CreateDXGIFactory2", &mut m, [0, 0x100e0, 0x10100, 0]),
            DXGI_ERROR_UNSUPPORTED
        );
        assert_eq!(
            call_cb(&r, "CreateDXGIFactory2", &mut m, [0, 0x10000, 0x10100, 0]),
            0
        );
        let factory = m.read_u64(0x10100).unwrap();
        assert_ne!(factory, 0);

        // QueryInterface across IDXGIFactory2 and IUnknown preserves pointer identity.
        assert_eq!(
            call_vtable(&r, &mut m, factory, 0, [0x10020, 0x10108, 0]),
            0
        );
        assert_eq!(m.read_u64(0x10108).unwrap(), factory);
        assert_eq!(call_vtable(&r, &mut m, factory, 2, [0, 0, 0]), 1);

        // EnumAdapters(0) succeeds, EnumAdapters(1) returns DXGI_ERROR_NOT_FOUND.
        assert_eq!(call_vtable(&r, &mut m, factory, 7, [0, 0x10110, 0]), 0);
        assert_eq!(
            call_vtable(&r, &mut m, factory, 7, [1, 0x10118, 0]),
            DXGI_ERROR_NOT_FOUND
        );
        let adapter0 = m.read_u64(0x10110).unwrap();

        // Adapter GetDesc1 / QueryVideoMemoryInfo / EnumAdapterByLuid match Apple Silicon LUID.
        assert_eq!(call_vtable(&r, &mut m, adapter0, 10, [0x10200, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10200 + 256).unwrap(), APPLE_VENDOR_ID);
        assert_eq!(m.read_u64(0x10200 + 296).unwrap(), ADAPTER_LUID);
        assert_eq!(call_vtable(&r, &mut m, adapter0, 14, [0, 0, 0x10400]), 0);
        assert_eq!(m.read_u64(0x10400).unwrap(), DEDICATED_VRAM_BYTES);
        assert_eq!(
            call_vtable(&r, &mut m, factory, 26, [ADAPTER_LUID, 0x10040, 0x10120]),
            0
        );
        let adapter_luid = m.read_u64(0x10120).unwrap();
        assert_eq!(
            call_vtable(&r, &mut m, adapter_luid, 0, [0x10060, 0x10128, 0]),
            0
        );
        assert_eq!(m.read_u64(0x10128).unwrap(), adapter_luid);
        assert_eq!(call_vtable(&r, &mut m, adapter_luid, 2, [0, 0, 0]), 1);

        // D3D12CreateDevice accepts adapter pointer and feature level 12.0.
        assert_eq!(
            call_priv(
                &r,
                super::super::d3d12_device::DLL,
                "D3D12CreateDevice",
                &mut m,
                [adapter0, 0xc000, 0x10080, 0x10130]
            ),
            0
        );
        let dev = m.read_u64(0x10130).unwrap();
        assert_eq!(call_vtable(&r, &mut m, dev, 43, [0x10480, 0, 0]), 0x10480);
        assert_eq!(m.read_u64(0x10480).unwrap(), ADAPTER_LUID);

        for ptr in [dev, adapter_luid, adapter0, factory] {
            assert_eq!(call_vtable(&r, &mut m, ptr, 2, [0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }

    #[test]
    fn dxgi_swapchain_resize_present_and_lifetime_enforcement() {
        let (st, r, mut m, objects) = setup();
        m.write_bytes(0x10000, &IID_DXGI_FACTORY4).unwrap();
        m.write_bytes(0x10020, &DEVICE).unwrap();
        m.write_bytes(0x10040, &super::super::d3d12_device::RESOURCE)
            .unwrap();
        m.write_bytes(0x10060, &IID_DXGI_SWAP_CHAIN3).unwrap();

        assert_eq!(
            call_cb(&r, "CreateDXGIFactory2", &mut m, [0, 0x10000, 0x10100, 0]),
            0
        );
        let factory = m.read_u64(0x10100).unwrap();
        assert_eq!(
            call_priv(
                &r,
                super::super::d3d12_device::DLL,
                "D3D12CreateDevice",
                &mut m,
                [0, 0xb000, 0x10020, 0x10108]
            ),
            0
        );
        let dev = m.read_u64(0x10108).unwrap();

        let mut q_iid = [0u8; 16];
        // Read QUEUE IID directly via Allocate/CreateCommandQueue pattern? No, use raw bytes:
        q_iid.copy_from_slice(&[
            0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76,
            0x16, 0xed,
        ]);
        m.write_bytes(0x10080, &q_iid).unwrap();
        m.write_bytes(0x10200, &[0; 16]).unwrap();
        assert_eq!(
            call_priv(
                &r,
                D3D_PRIV,
                "CreateCommandQueue",
                &mut m,
                [dev, 0x10200, 0x10080, 0x10110]
            ),
            0
        );
        let queue = m.read_u64(0x10110).unwrap();

        // Install a test window directly via WindowState helper.
        let hwnd = st.windows.lock().unwrap().insert_test_window(4, 3);

        let mut sc_desc = [0u8; 48];
        write_u32_le(&mut sc_desc, 0, 4);
        write_u32_le(&mut sc_desc, 4, 3);
        write_u32_le(&mut sc_desc, 8, 28); // R8G8B8A8_UNORM
        write_u32_le(&mut sc_desc, 16, 1);
        write_u32_le(&mut sc_desc, 24, 0x20); // RENDER_TARGET_OUTPUT
        write_u32_le(&mut sc_desc, 28, 2); // BufferCount = 2
        write_u32_le(&mut sc_desc, 36, 4); // FLIP_DISCARD
        m.write_bytes(0x10300, &sc_desc).unwrap();

        // Bogus HWND must fail.
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        m.write_u64(0x8038, 0x10120).unwrap();
        assert_eq!(
            call_vtable(&r, &mut m, factory, 15, [queue, 0xdead, 0x10300]),
            DXGI_ERROR_INVALID_CALL
        );

        // Valid HWND + Queue succeeds.
        assert_eq!(
            call_vtable(&r, &mut m, factory, 15, [queue, hwnd, 0x10300]),
            0
        );
        let sc = m.read_u64(0x10120).unwrap();
        assert_ne!(sc, 0);
        assert_eq!(call_vtable(&r, &mut m, sc, 0, [0x10060, 0x10128, 0]), 0);
        assert_eq!(m.read_u64(0x10128).unwrap(), sc);
        assert_eq!(call_vtable(&r, &mut m, sc, 2, [0, 0, 0]), 1);
        assert_eq!(call_vtable(&r, &mut m, sc, 36, [0, 0, 0]), 0);

        // Window creation alone must NOT permit Present.
        assert_eq!(
            call_vtable(&r, &mut m, sc, 8, [0, 0, 0]),
            DXGI_ERROR_INVALID_CALL
        );
        assert!(
            st.graphics
                .lock()
                .unwrap()
                .presented_frames_snapshot()
                .is_empty()
        );

        // Canonical GetBuffer(0) identity + refcount blocking ResizeBuffers.
        assert_eq!(call_vtable(&r, &mut m, sc, 9, [0, 0x10040, 0x10130]), 0);
        assert_eq!(call_vtable(&r, &mut m, sc, 9, [0, 0x10040, 0x10138]), 0);
        let b0_a = m.read_u64(0x10130).unwrap();
        let b0_b = m.read_u64(0x10138).unwrap();
        assert_eq!(b0_a, b0_b);
        assert_eq!(call_vtable(&r, &mut m, b0_a, 2, [0, 0, 0]), 2);

        // ResizeBuffers MUST fail while b0_a has external ref held!
        m.write_u64(0x8028, 28).unwrap();
        m.write_u64(0x8030, 0).unwrap();
        assert_eq!(
            call_vtable(&r, &mut m, sc, 13, [2, 8, 6]),
            DXGI_ERROR_INVALID_CALL
        );

        // Release remaining external ref on b0_a -> ResizeBuffers now succeeds!
        assert_eq!(call_vtable(&r, &mut m, b0_a, 2, [0, 0, 0]), 1);
        assert_eq!(call_vtable(&r, &mut m, sc, 13, [2, 8, 6]), 0);
        assert_eq!(call_vtable(&r, &mut m, sc, 18, [0x10400, 0, 0]), 0);
        assert_eq!(m.read_u32(0x10400).unwrap(), 8);
        assert_eq!(m.read_u32(0x10404).unwrap(), 6);

        // Render genuine triangle frame into buffer 0 -> barrier PRESENT -> Present1!
        assert_eq!(call_vtable(&r, &mut m, sc, 9, [0, 0x10040, 0x10140]), 0);
        let b0 = m.read_u64(0x10140).unwrap();
        let mut list_alloc = [0u8; 16];
        list_alloc.copy_from_slice(&[
            0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0,
            0x9b, 0x24,
        ]);
        let mut list_iid = [0u8; 16];
        list_iid.copy_from_slice(&[
            0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5,
            0xa4, 0x55,
        ]);
        m.write_bytes(0x100c0, &list_alloc).unwrap();
        m.write_bytes(0x100e0, &list_iid).unwrap();
        assert_eq!(
            call_priv(
                &r,
                D3D_PRIV,
                "CreateCommandAllocator",
                &mut m,
                [dev, 0, 0x100c0, 0x10148]
            ),
            0
        );
        let alloc = m.read_u64(0x10148).unwrap();
        m.write_u64(0x8028, 0).unwrap();
        m.write_u64(0x8030, 0x100e0).unwrap();
        m.write_u64(0x8038, 0x10150).unwrap();
        assert_eq!(
            call_priv(
                &r,
                D3D_PRIV,
                "CreateCommandList",
                &mut m,
                [dev, 0, 0, alloc]
            ),
            0
        );
        let list = m.read_u64(0x10150).unwrap();
        let vb_h = {
            let b0_h = objects.lock().unwrap().0.get(&b0).unwrap().handle;
            let list_h = objects.lock().unwrap().0.get(&list).unwrap().handle;
            let dev_h = objects.lock().unwrap().0.get(&dev).unwrap().handle;
            let verts: [[f32; 4]; 3] = [
                [-0.5, -0.5, 0.0, 1.0],
                [0.5, -0.5, 0.0, 1.0],
                [0.0, 0.5, 0.0, 1.0],
            ];
            let vb_bytes: Vec<u8> = verts
                .into_iter()
                .flatten()
                .flat_map(f32::to_le_bytes)
                .collect();
            m.write_bytes(0x11000, &vb_bytes).unwrap();
            let mut g = st.graphics.lock().unwrap();
            let vb_h = g
                .create_committed_resource(
                    dev_h,
                    crate::graphics::ResourceDesc {
                        dimension: ResourceDimension::Buffer,
                        width: 48,
                        height: 1,
                        depth_or_array_size: 1,
                        mip_levels: 1,
                        format_rgba8: false,
                    },
                    crate::graphics::ResourceStates(0xac3),
                    Some(0x11000),
                )
                .unwrap();
            g.cmd_resource_barrier(
                list_h,
                b0_h,
                crate::graphics::ResourceStates::PRESENT,
                crate::graphics::ResourceStates::RENDER_TARGET,
            )
            .unwrap();
            g.cmd_set_render_targets(list_h, Some(b0_h), [10, 20, 30, 255])
                .unwrap();
            g.cmd_set_viewport(list_h, 8, 6).unwrap();
            g.cmd_set_vertex_buffer(list_h, vb_h, 0, 16).unwrap();
            g.cmd_draw_instanced(list_h, 3, 1, 0, 0).unwrap();
            g.cmd_resource_barrier(
                list_h,
                b0_h,
                crate::graphics::ResourceStates::RENDER_TARGET,
                crate::graphics::ResourceStates::PRESENT,
            )
            .unwrap();
            vb_h
        };
        assert_eq!(
            call_priv(&r, D3D_PRIV, "ListClose", &mut m, [list, 0, 0, 0]),
            0
        );
        m.write_u64(0x10500, list).unwrap();
        assert_eq!(
            call_priv(&r, D3D_PRIV, "QueueExecute", &mut m, [queue, 1, 0x10500, 0]),
            0
        );

        // Before Present: last_swapchain_presentation is None and frames list is empty!
        assert!(
            st.graphics
                .lock()
                .unwrap()
                .presented_frames_snapshot()
                .is_empty()
        );

        // Present1 succeeds, captures authentic frame with timing + hash, rotates index 0 -> 1!
        m.write_bytes(0x10580, &[0u8; 32]).unwrap();
        assert_eq!(call_vtable(&r, &mut m, sc, 22, [0, 0, 0x10580]), 0);
        assert_eq!(call_vtable(&r, &mut m, sc, 36, [0, 0, 0]), 1);
        {
            let frames = st.graphics.lock().unwrap().presented_frames_snapshot();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].present_sequence, 1);
            assert_eq!(frames[0].buffer_index, 0);
            assert_eq!((frames[0].width, frames[0].height), (8, 6));
            assert_eq!(frames[0].draw_count, 1);
            assert_eq!(frames[0].backend, GraphicsBackendId::SoftwareReference);
            assert!(frames[0].presented_ns >= frames[0].gpu_completed_ns);
            assert!(frames[0].gpu_completed_ns >= frames[0].submitted_ns);
        }

        // Presenting buffer 1 without rendering it rejects cleanly without advancing present count.
        assert_eq!(
            call_vtable(&r, &mut m, sc, 8, [0, 0, 0]),
            DXGI_ERROR_INVALID_CALL
        );
        assert_eq!(
            st.graphics
                .lock()
                .unwrap()
                .presented_frames_snapshot()
                .len(),
            1
        );

        assert_eq!(call_vtable(&r, &mut m, b0, 2, [0, 0, 0]), 1);
        assert_eq!(call_vtable(&r, &mut m, list, 2, [0, 0, 0]), 0);
        st.graphics.lock().unwrap().destroy_resource(vb_h).unwrap();
        for ptr in [alloc, sc, queue, dev, factory] {
            assert_eq!(call_vtable(&r, &mut m, ptr, 2, [0, 0, 0]), 0);
        }
        assert!(objects.lock().unwrap().0.is_empty());
    }
}

// ---------------------------------------------------------------------------
// D3D11 object-model layer ported from main's dxgi lineage. This is a
// self-contained synthetic COM object system (factory/adapter/swapchain
// identities with refcounts and vtables) used ONLY by the d3d11 device and
// swapchain creation path. It is deliberately additive alongside the wave101
// DXGI core above; cross-registration interop between the two object
// universes is unresolved architectural debt (see artifacts/v72/MERGE-STATE.md).
// ---------------------------------------------------------------------------

mod swapchain;

const INTERNAL: &str = "xenora_dxgi_internal.dll";
const MAX_OBJECTS: usize = 1024;
const SYNTHETIC_REFRESH_MS: u32 = 17;

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000e;
const DXGI_ERROR_NOT_FOUND: u64 = 0x887a_0002;
const DXGI_ERROR_MORE_DATA: u64 = 0x887a_0003;

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

const IID_UNKNOWN: [u8; 16] = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_OBJECT: [u8; 16] = guid(
    0xaec22fb8,
    0x76f3,
    0x4639,
    [0x9b, 0xe0, 0x28, 0xeb, 0x43, 0xa6, 0x7a, 0x2e],
);
const IID_FACTORY: [u8; 16] = guid(
    0x7b7166ec,
    0x21c7,
    0x44ae,
    [0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69],
);
const IID_FACTORY1: [u8; 16] = guid(
    0x770aae78,
    0xf26f,
    0x4dba,
    [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
);
const IID_FACTORY2: [u8; 16] = guid(
    0x50c83a1c,
    0xe072,
    0x4c48,
    [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0],
);
const IID_FACTORY3: [u8; 16] = guid(
    0x25483823,
    0xcd46,
    0x4c7d,
    [0x86, 0xca, 0x47, 0xaa, 0x95, 0xb8, 0x37, 0xbd],
);
const IID_FACTORY4: [u8; 16] = guid(
    0x1bc6ea02,
    0xef36,
    0x464f,
    [0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a],
);
const IID_FACTORY5: [u8; 16] = guid(
    0x7632e1f5,
    0xee65,
    0x4dca,
    [0x87, 0xfd, 0x84, 0xcd, 0x75, 0xf8, 0x83, 0x8d],
);
const IID_ADAPTER: [u8; 16] = guid(
    0x2411e7e1,
    0x12ac,
    0x4ccf,
    [0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0],
);
const IID_ADAPTER1: [u8; 16] = guid(
    0x29038f61,
    0x3839,
    0x4626,
    [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05],
);
const IID_ADAPTER2: [u8; 16] = guid(
    0x0aa1ae0a,
    0xfa0e,
    0x4b84,
    [0x86, 0x44, 0xe0, 0x5f, 0xf8, 0xe5, 0xac, 0xb5],
);
const IID_OUTPUT: [u8; 16] = guid(
    0xae02eedb,
    0xc735,
    0x4690,
    [0x8d, 0x52, 0x5a, 0x8d, 0xc2, 0x02, 0x13, 0xaa],
);

enum ObjectKind {
    Factory { flags: u32, hwnd: u64 },
    Adapter,
    Output,
    SwapChain(swapchain::SwapChain),
    Surface(swapchain::Surface),
}

struct Object {
    kind: ObjectKind,
    parent: Option<u64>,
    refs: u32,
}

#[derive(Default)]
struct D11Vtables {
    factory: Vec<u64>,
    adapter: Vec<u64>,
    output: Vec<u64>,
    swapchain: Vec<u64>,
    surface: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct DxgiState {
    heap: Option<u64>,
    // Retain each guest allocation until teardown. None marks an address
    // whose last reference was released; no new object may take its place.
    objects: BTreeMap<u64, Option<Object>>,
    vtables: D11Vtables,
    released_d3d11_devices: Vec<u64>,
}

impl DxgiState {
    fn live(&self, address: u64) -> Option<&Object> {
        self.objects.get(&address)?.as_ref()
    }

    fn live_mut(&mut self, address: u64) -> Option<&mut Object> {
        self.objects.get_mut(&address)?.as_mut()
    }

    fn has_swapchain_for_hwnd(&self, hwnd: u64) -> bool {
        self.objects.values().flatten().any(
            |object| matches!(&object.kind, ObjectKind::SwapChain(chain) if chain.hwnd == hwnd),
        )
    }

    fn add_ref(&mut self, address: u64) -> Option<u32> {
        let object = self.live_mut(address)?;
        object.refs = object.refs.checked_add(1)?;
        Some(object.refs)
    }

    fn release(&mut self, state: &ServicesState, address: u64) -> Option<u32> {
        let object = self.live_mut(address)?;
        object.refs -= 1;
        if object.refs != 0 {
            return Some(object.refs);
        }
        let object = self.objects.get_mut(&address)?.take()?;
        if let Some(device) = swapchain::release(state, address, object.kind) {
            self.released_d3d11_devices.push(device);
        }
        if let Some(parent) = object.parent {
            self.release(state, parent);
        }
        Some(0)
    }

    // The swapchain owns the identity of each current back-buffer even
    // while it has no external COM references. Only GetBuffer can revive
    // its dormant view; stale addresses from a resized chain stay tombstones.
    fn revive_surface(
        &mut self,
        address: u64,
        surface: swapchain::Surface,
        parent: u64,
    ) -> Result<u64, u64> {
        if !matches!(self.objects.get(&address), Some(None)) {
            return Err(DXGI_ERROR_INVALID_CALL);
        }
        self.add_ref(parent).ok_or(E_OUTOFMEMORY)?;
        self.objects.insert(
            address,
            Some(Object {
                kind: ObjectKind::Surface(surface),
                parent: Some(parent),
                refs: 1,
            }),
        );
        Ok(address)
    }

    fn create(
        &mut self,
        memory: &mut GuestMemory,
        kind: ObjectKind,
        parent: Option<u64>,
    ) -> Result<u64, u64> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(E_OUTOFMEMORY);
        }
        if let Some(parent) = parent {
            let object = self.live(parent).ok_or(DXGI_ERROR_INVALID_CALL)?;
            if object.refs == u32::MAX {
                return Err(E_OUTOFMEMORY);
            }
        }
        let vtable = match &kind {
            ObjectKind::Factory { .. } => &self.vtables.factory,
            ObjectKind::Adapter => &self.vtables.adapter,
            ObjectKind::Output => &self.vtables.output,
            ObjectKind::SwapChain(_) => &self.vtables.swapchain,
            ObjectKind::Surface(_) => &self.vtables.surface,
        };
        if vtable.is_empty() {
            return Err(E_NOTIMPL);
        }
        let heap = match self.heap {
            Some(heap) if memory.has_heap(heap) => heap,
            Some(_) => return Err(E_OUTOFMEMORY),
            None => {
                let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
                self.heap = Some(heap);
                heap
            }
        };
        let size = 8 + vtable.len() * 8;
        let address = memory
            .map_heap_allocation(heap, size)
            .map_err(|_| E_OUTOFMEMORY)?;
        if self.objects.contains_key(&address) {
            return Err(E_OUTOFMEMORY);
        }
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(&(address + 8).to_le_bytes());
        for entry in vtable {
            bytes.extend_from_slice(&entry.to_le_bytes());
        }
        memory
            .write_bytes(address, &bytes)
            .map_err(|_| E_OUTOFMEMORY)?;
        if let Some(parent) = parent {
            self.add_ref(parent).ok_or(E_OUTOFMEMORY)?;
        }
        self.objects.insert(
            address,
            Some(Object {
                kind,
                parent,
                refs: 1,
            }),
        );
        Ok(address)
    }
}

fn read_guid(memory: &GuestMemory, address: u64) -> Option<[u8; 16]> {
    let mut bytes = [0; 16];
    memory.read_bytes(address, &mut bytes).ok()?;
    Some(bytes)
}

fn write_output(memory: &mut GuestMemory, address: u64, value: u64) -> bool {
    address != 0 && memory.write_u64(address, value).is_ok()
}

fn supported(kind: &ObjectKind, iid: &[u8; 16]) -> bool {
    if matches!(*iid, IID_UNKNOWN | IID_OBJECT) {
        return true;
    }
    match kind {
        ObjectKind::Factory { .. } => matches!(
            *iid,
            IID_FACTORY | IID_FACTORY1 | IID_FACTORY2 | IID_FACTORY3 | IID_FACTORY4 | IID_FACTORY5
        ),
        ObjectKind::Adapter => matches!(*iid, IID_ADAPTER | IID_ADAPTER1 | IID_ADAPTER2),
        ObjectKind::Output => *iid == IID_OUTPUT,
        _ => swapchain::supported(kind, iid),
    }
}

fn return_interface(
    d: &mut DxgiState,
    memory: &mut GuestMemory,
    address: u64,
    iid_address: u64,
    output: u64,
) -> u64 {
    if !write_output(memory, output, 0) {
        return E_POINTER;
    }
    let Some(iid) = read_guid(memory, iid_address) else {
        return E_POINTER;
    };
    let Some(object) = d.live(address) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if !supported(&object.kind, &iid) {
        return E_NOINTERFACE;
    }
    if d.add_ref(address).is_none() {
        return E_OUTOFMEMORY;
    }
    // The null store validated this exact pointer, under the same guest
    // memory boundary; no guest can change its mapping during this call.
    if !write_output(memory, output, address) {
        d.live_mut(address).expect("live reference").refs -= 1;
        return E_POINTER;
    }
    S_OK
}

type Method =
    fn(&mut DxgiState, &ServicesState, &Win64Args, &mut CpuState, &mut GuestMemory) -> u64;

fn query_interface(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    return_interface(d, memory, args.rcx, args.rdx, args.r8)
}

fn add_ref(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    d.add_ref(args.rcx).map(u64::from).unwrap_or(0)
}

fn release(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    d.release(state, args.rcx).map(u64::from).unwrap_or(0)
}

fn get_parent(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !write_output(memory, args.r8, 0) {
        return E_POINTER;
    }
    let Some(object) = d.live(args.rcx) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let Some(parent) = object.parent else {
        return E_NOINTERFACE;
    };
    return_interface(d, memory, parent, args.rdx, args.r8)
}

fn unsupported(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    if d.live(args.rcx).is_some() {
        E_NOTIMPL
    } else {
        DXGI_ERROR_INVALID_CALL
    }
}

fn create_factory(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    flags: u32,
    iid_address: u64,
    output: u64,
) -> u64 {
    if !write_output(memory, output, 0) {
        return E_POINTER;
    }
    if flags != 0 {
        return DXGI_ERROR_UNSUPPORTED;
    }
    let Some(iid) = read_guid(memory, iid_address) else {
        return E_POINTER;
    };
    let kind = ObjectKind::Factory { flags, hwnd: 0 };
    if !supported(&kind, &iid) {
        return E_NOINTERFACE;
    }
    new_interface(d, state, memory, kind, None, output)
}

fn new_interface(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    kind: ObjectKind,
    parent: Option<u64>,
    output: u64,
) -> u64 {
    let address = match d.create(memory, kind, parent) {
        Ok(address) => address,
        Err(error) => return error,
    };
    if !write_output(memory, output, address) {
        d.release(state, address);
        return E_POINTER;
    }
    S_OK
}

fn enumerate(
    d: &mut DxgiState,
    state: &ServicesState,
    memory: &mut GuestMemory,
    parent: u64,
    index: u32,
    output: u64,
    adapter: bool,
) -> u64 {
    if !write_output(memory, output, 0) {
        return E_POINTER;
    }
    let expected_parent = match d.live(parent) {
        Some(object) if adapter => matches!(object.kind, ObjectKind::Factory { .. }),
        Some(object) => matches!(object.kind, ObjectKind::Adapter),
        None => false,
    };
    if !expected_parent {
        return DXGI_ERROR_INVALID_CALL;
    }
    if index != 0 {
        return DXGI_ERROR_NOT_FOUND;
    }
    let kind = if adapter {
        ObjectKind::Adapter
    } else {
        ObjectKind::Output
    };
    let existing = d.objects.iter().find_map(|(&address, object)| {
        let object = object.as_ref()?;
        (object.parent == Some(parent)
            && std::mem::discriminant(&object.kind) == std::mem::discriminant(&kind))
        .then_some(address)
    });
    if let Some(address) = existing {
        if d.add_ref(address).is_none() {
            return E_OUTOFMEMORY;
        }
        if !write_output(memory, output, address) {
            d.release(state, address);
            return E_POINTER;
        }
        return S_OK;
    }
    new_interface(d, state, memory, kind, Some(parent), output)
}

fn d11_enum_adapters(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    enumerate(d, state, memory, args.rcx, args.rdx as u32, args.r8, true)
}

fn d11_enum_adapter_by_luid(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !write_output(memory, args.r9, 0) {
        return E_POINTER;
    }
    if !matches!(
        d.live(args.rcx).map(|o| &o.kind),
        Some(ObjectKind::Factory { .. })
    ) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let Some(iid) = read_guid(memory, args.r8) else {
        return E_POINTER;
    };
    if args.rdx != ADAPTER_LUID {
        return DXGI_ERROR_NOT_FOUND;
    }
    if !supported(&ObjectKind::Adapter, &iid) {
        return E_NOINTERFACE;
    }
    enumerate(d, state, memory, args.rcx, 0, args.r9, true)
}

fn enum_outputs(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    enumerate(d, state, memory, args.rcx, args.rdx as u32, args.r8, false)
}

fn make_window_association(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    let Some(ObjectKind::Factory { hwnd, .. }) = d.live_mut(args.rcx).map(|o| &mut o.kind) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if args.r8 as u32 & !7 != 0
        || (args.rdx == 0 && args.r8 as u32 != 0)
        || (args.rdx != 0 && user32::dxgi_client_extent(state, args.rdx).is_none())
    {
        return DXGI_ERROR_INVALID_CALL;
    }
    *hwnd = args.rdx;
    S_OK
}

fn get_window_association(
    d: &mut DxgiState,
    state: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    let Some(ObjectKind::Factory { hwnd, .. }) = d.live(args.rcx).map(|o| &o.kind) else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let hwnd = if user32::dxgi_client_extent(state, *hwnd).is_some() {
        *hwnd
    } else {
        0
    };
    if write_output(memory, args.rdx, hwnd) {
        S_OK
    } else {
        E_POINTER
    }
}

fn is_current(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    u64::from(matches!(
        d.live(args.rcx).map(|o| &o.kind),
        Some(ObjectKind::Factory { .. })
    ))
}

fn creation_flags(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    match d.live(args.rcx).map(|o| &o.kind) {
        Some(ObjectKind::Factory { flags, .. }) => u64::from(*flags),
        _ => 0,
    }
}

fn stereo_disabled(
    _: &mut DxgiState,
    _: &ServicesState,
    _: &Win64Args,
    _: &mut CpuState,
    _: &mut GuestMemory,
) -> u64 {
    0
}

fn wide_name(bytes: &mut [u8], name: &str) {
    for (slot, unit) in bytes
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(name.encode_utf16())
    {
        slot.copy_from_slice(&unit.to_le_bytes());
    }
}

fn write_descriptor(memory: &mut GuestMemory, output: u64, bytes: &[u8]) -> u64 {
    if output == 0 || memory.write_bytes(output, bytes).is_err() {
        E_POINTER
    } else {
        S_OK
    }
}

fn adapter_desc(d: &DxgiState, args: &Win64Args, memory: &mut GuestMemory, version: u8) -> u64 {
    if !matches!(d.live(args.rcx).map(|o| &o.kind), Some(ObjectKind::Adapter)) {
        return DXGI_ERROR_INVALID_CALL;
    }
    // Win64 layout: WCHAR[128], four UINTs, three SIZE_Ts, LUID,
    // then Flags (v1) and preemption granularities (v2).
    let mut bytes = [0u8; 320];
    wide_name(&mut bytes[..256], "Apple Silicon (Xenora)");
    // No physical PCI identity, dedicated or shared memory budget is claimed.
    bytes[296..304].copy_from_slice(&ADAPTER_LUID.to_le_bytes());
    bytes[304..308].copy_from_slice(&2u32.to_le_bytes()); // synthetic/software adapter
    let length = match version {
        0 => 304,
        1 => 312,
        _ => 320,
    };
    write_descriptor(memory, args.rdx, &bytes[..length])
}

fn get_adapter_desc(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    adapter_desc(d, args, memory, 0)
}

fn get_adapter_desc1(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    adapter_desc(d, args, memory, 1)
}

fn get_adapter_desc2(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    adapter_desc(d, args, memory, 2)
}

fn output_desc(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !matches!(d.live(args.rcx).map(|o| &o.kind), Some(ObjectKind::Output)) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let mut bytes = [0u8; 96];
    wide_name(&mut bytes[..64], r"\\.\DISPLAY1");
    bytes[72..76].copy_from_slice(&1920u32.to_le_bytes());
    bytes[76..80].copy_from_slice(&1080u32.to_le_bytes());
    bytes[80..84].copy_from_slice(&1u32.to_le_bytes()); // AttachedToDesktop
    bytes[84..88].copy_from_slice(&1u32.to_le_bytes()); // IDENTITY rotation
    bytes[88..96].copy_from_slice(&user32::dxgi_primary_monitor().to_le_bytes());
    write_descriptor(memory, args.rdx, &bytes)
}

// Synthetic progressive modes, independent of the physical host display.
const DISPLAY_EXTENTS: [[u32; 2]; 6] = [
    [640, 480],
    [800, 600],
    [1024, 768],
    [1280, 720],
    [1600, 900],
    [1920, 1080],
];

fn display_mode(extent: [u32; 2], format: u32) -> [u8; 28] {
    let mut bytes = [0; 28];
    for (slot, value) in bytes
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([extent[0], extent[1], 60, 1, format, 1, 1])
    {
        slot.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn display_modes(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !matches!(d.live(args.rcx).map(|o| &o.kind), Some(ObjectKind::Output)) {
        return DXGI_ERROR_INVALID_CALL;
    }
    if args.r8 as u32 & !3 != 0 {
        return DXGI_ERROR_UNSUPPORTED;
    }
    let format = args.rdx as u32;
    let count = if matches!(format, 28 | 87) {
        DISPLAY_EXTENTS.len() as u32
    } else {
        0
    };
    if args.r9 == 0 {
        return E_POINTER;
    }
    let Ok(desc) = args.get(4, memory) else {
        return E_POINTER;
    };
    if memory.check_write(args.r9, 4).is_err() {
        return E_POINTER;
    }
    if desc != 0 && count != 0 {
        let Ok(capacity) = memory.read_u32(args.r9) else {
            return E_POINTER;
        };
        if capacity < count {
            return if memory.write_u32(args.r9, count).is_ok() {
                DXGI_ERROR_MORE_DATA
            } else {
                E_POINTER
            };
        }
        let bytes: Vec<u8> = DISPLAY_EXTENTS
            .iter()
            .flat_map(|&extent| display_mode(extent, format))
            .collect();
        if memory.write_bytes(desc, &bytes).is_err() {
            return E_POINTER;
        }
    }
    if memory.write_u32(args.r9, count).is_ok() {
        S_OK
    } else {
        E_POINTER
    }
}

fn closest_matching_mode(
    d: &DxgiState,
    args: &Win64Args,
    memory: &mut GuestMemory,
    device_present: bool,
) -> u64 {
    if !matches!(d.live(args.rcx).map(|o| &o.kind), Some(ObjectKind::Output)) {
        return DXGI_ERROR_INVALID_CALL;
    }
    let mut bytes = [0; 28];
    if args.rdx == 0 || args.r8 == 0 || memory.read_bytes(args.rdx, &mut bytes).is_err() {
        return E_POINTER;
    }
    let [
        width,
        height,
        numerator,
        denominator,
        format,
        scanline,
        scaling,
    ] = std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()));
    if (width == 0) != (height == 0)
        || (numerator != 0 && denominator == 0)
        || scanline > 3
        || scaling > 2
    {
        return DXGI_ERROR_INVALID_CALL;
    }
    // The virtual Direct3D device supports both synthetic display formats.
    // For unspecified format, choose RGBA8 only with a live concerned device.
    let format = match format {
        28 | 87 => format,
        0 if device_present => 28,
        0 => return DXGI_ERROR_INVALID_CALL,
        _ => return DXGI_ERROR_UNSUPPORTED,
    };
    let extent = if width == 0 {
        [1920, 1080]
    } else {
        *DISPLAY_EXTENTS
            .iter()
            .min_by_key(|extent| {
                u64::from(extent[0].abs_diff(width)) + u64::from(extent[1].abs_diff(height))
            })
            .expect("synthetic mode list is nonempty")
    };
    write_descriptor(memory, args.r8, &display_mode(extent, format))
}

fn expose_closest_matching_mode(registry: &mut ImportRegistry, state: &Arc<ServicesState>) -> u64 {
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        "FindClosestMatchingMode",
        ServiceStatus::Partial,
        move |args: &Win64Args, _: &mut CpuState, memory: &mut GuestMemory| {
            let device = if args.r9 == 0 {
                None
            } else {
                match super::d3d11::retain_swapchain_device(&shared, args.r9) {
                    Ok((device, _, _)) => Some(device),
                    Err(_) => return Ok(DXGI_ERROR_INVALID_CALL),
                }
            };
            let result = {
                let d = shared.dxgi.lock().expect("DXGI state");
                closest_matching_mode(&d, args, memory, device.is_some())
            };
            if let Some(device) = device {
                super::d3d11::release_swapchain_device(&shared, device);
            }
            Ok(result)
        },
    );
    let index = registry
        .service_index(INTERNAL, "FindClosestMatchingMode")
        .unwrap();
    registry.dynamic_trampolines().expose(index)
}

fn check_feature_support(
    d: &mut DxgiState,
    _: &ServicesState,
    args: &Win64Args,
    _: &mut CpuState,
    memory: &mut GuestMemory,
) -> u64 {
    if !matches!(
        d.live(args.rcx).map(|o| &o.kind),
        Some(ObjectKind::Factory { .. })
    ) {
        return DXGI_ERROR_INVALID_CALL;
    }
    // DXGI_FEATURE_PRESENT_ALLOW_TEARING is the only feature in this profile.
    // The headless presenter does not implement tearing.
    if args.rdx as u32 != 0 || args.r9 as u32 != 4 {
        return E_INVALIDARG;
    }
    write_descriptor(memory, args.r8, &0u32.to_le_bytes())
}

// Model one synthetic refresh as 17 ms on the cooperative guest clock.
fn expose_wait_for_vblank(registry: &mut ImportRegistry, state: &Arc<ServicesState>) -> u64 {
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        "WaitForVBlank",
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, _: &mut GuestMemory| {
            // Complete any pending guest sleep before sampling live state.
            super::sysinfo::sleep_typed(&shared, cpu.gs_base, SYNTHETIC_REFRESH_MS)?;
            let valid = matches!(
                shared
                    .dxgi
                    .lock()
                    .expect("DXGI state")
                    .live(args.rcx)
                    .map(|object| &object.kind),
                Some(ObjectKind::Output)
            );
            Ok(if valid { S_OK } else { DXGI_ERROR_INVALID_CALL })
        },
    );
    let index = registry
        .service_index(INTERNAL, "WaitForVBlank")
        .expect("DXGI vblank");
    registry.dynamic_trampolines().expose(index)
}

fn expose(
    registry: &mut ImportRegistry,
    name: &str,
    state: &Arc<ServicesState>,
    method: Method,
) -> u64 {
    let shared = Arc::clone(state);
    registry.register_with_status(
        INTERNAL,
        name,
        ServiceStatus::Partial,
        move |args: &Win64Args, cpu: &mut CpuState, memory: &mut GuestMemory| {
            let (result, released) = {
                let mut d = shared.dxgi.lock().expect("DXGI state");
                let result = method(&mut d, &shared, args, cpu, memory);
                (result, std::mem::take(&mut d.released_d3d11_devices))
            };
            finish_device_releases(&shared, released);
            Ok::<u64, ExitReason>(result)
        },
    );
    let index = registry
        .service_index(INTERNAL, name)
        .expect("registered DXGI method");
    registry.dynamic_trampolines().expose(index)
}

/// The chain owns a D3D11 device reference transferred by its creator upon
/// success. DXGI returns any final device references after dropping its lock.
fn finish_device_releases(state: &ServicesState, released: Vec<u64>) {
    for device in released {
        super::d3d11::release_swapchain_device(state, device);
    }
}

/// A D3D11 device owns one synthetic adapter reference, and the adapter in
/// turn retains its factory. The combined device/swapchain path uses that
/// very factory, so GetParent returns the same live identity.
pub(super) fn create_d3d11_adapter(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, u64> {
    let mut d = state.dxgi.lock().expect("DXGI state");
    let factory = d.create(memory, ObjectKind::Factory { flags: 0, hwnd: 0 }, None)?;
    let adapter = d.create(memory, ObjectKind::Adapter, Some(factory));
    d.release(state, factory);
    adapter
}

pub(super) fn retain_d3d11_adapter(state: &ServicesState, adapter: u64) -> Result<u64, u64> {
    let mut d = state.dxgi.lock().expect("DXGI state");
    if !matches!(
        d.live(adapter).map(|object| &object.kind),
        Some(ObjectKind::Adapter)
    ) {
        return Err(DXGI_ERROR_INVALID_CALL);
    }
    d.add_ref(adapter).ok_or(E_OUTOFMEMORY)?;
    Ok(adapter)
}

pub(super) fn return_d3d11_adapter(
    state: &ServicesState,
    memory: &mut GuestMemory,
    adapter: u64,
    iid: Option<u64>,
    output: u64,
) -> Result<u64, u64> {
    let mut d = state.dxgi.lock().expect("DXGI state");
    let status = if let Some(iid) = iid {
        return_interface(&mut d, memory, adapter, iid, output)
    } else {
        if !write_output(memory, output, 0) {
            return Err(E_POINTER);
        }
        d.add_ref(adapter).ok_or(E_OUTOFMEMORY)?;
        if !write_output(memory, output, adapter) {
            d.release(state, adapter);
            return Err(E_POINTER);
        }
        S_OK
    };
    if status == S_OK {
        Ok(status)
    } else {
        Err(status)
    }
}

pub(super) fn release_d3d11_adapter(state: &ServicesState, adapter: u64) {
    let mut d = state.dxgi.lock().expect("DXGI state");
    if matches!(
        d.live(adapter).map(|object| &object.kind),
        Some(ObjectKind::Adapter)
    ) {
        d.release(state, adapter);
    }
}

pub(super) fn create_d3d11_swapchain(
    state: &ServicesState,
    memory: &mut GuestMemory,
    queue: crate::graphics::GraphicsHandle,
    desc_addr: u64,
    device: u64,
    adapter: u64,
) -> Result<u64, u64> {
    let mut d = state.dxgi.lock().expect("DXGI state");
    let factory = d
        .live(adapter)
        .filter(|obj| matches!(obj.kind, ObjectKind::Adapter))
        .and_then(|obj| obj.parent)
        .ok_or(DXGI_ERROR_INVALID_CALL)?;
    swapchain::create_d3d11_swapchain(&mut d, state, memory, queue, desc_addr, device, factory)
}

pub(super) fn release_d3d11_surface(state: &ServicesState, surface: u64) {
    let released = {
        let mut d = state.dxgi.lock().expect("DXGI state");
        if matches!(
            d.live(surface).map(|object| &object.kind),
            Some(ObjectKind::Surface(_))
        ) {
            d.release(state, surface);
        }
        std::mem::take(&mut d.released_d3d11_devices)
    };
    finish_device_releases(state, released);
}

pub(super) fn release_d3d11_swapchain(state: &ServicesState, swapchain: u64) {
    let released = {
        let mut d = state.dxgi.lock().expect("DXGI state");
        if matches!(
            d.live(swapchain).map(|object| &object.kind),
            Some(ObjectKind::SwapChain(_))
        ) {
            d.release(state, swapchain);
        }
        std::mem::take(&mut d.released_d3d11_devices)
    };
    finish_device_releases(state, released);
}
