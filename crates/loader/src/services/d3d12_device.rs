// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded public D3D12 COM ownership. Unsupported vtable calls trap.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::graphics::{
    CommandListType, GraphicsHandle, ResourceDesc, ResourceDimension, ResourceStates,
};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "d3d12.dll";
const PRIVATE: &str = "xenora_d3d12_com.dll";
const INVALID: u64 = 0x8007_0057;
const NO_INTERFACE: u64 = 0x8000_4002;
const OUT_OF_MEMORY: u64 = 0x8007_000e;
const UNSUPPORTED: u64 = 0x887a_0004;
const FAULT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const DEVICE: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
];
const QUEUE: [u8; 16] = [
    0xa6, 0x70, 0xc8, 0x0e, 0x7e, 0x5d, 0x22, 0x4c, 0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed,
];
const ALLOCATOR: [u8; 16] = [
    0xe4, 0xde, 0x02, 0x61, 0x59, 0xaf, 0x09, 0x4b, 0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24,
];
const LIST: [u8; 16] = [
    0x0f, 0x0d, 0x16, 0x5b, 0x1b, 0xac, 0x85, 0x41, 0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55,
];
const FENCE: [u8; 16] = [
    0xcf, 0x3d, 0x75, 0x0a, 0xd8, 0xc4, 0x91, 0x4b, 0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76,
];
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Device,
    Queue,
    Allocator,
    List,
    Fence,
    Resource,
    RtvHeap,
    EmptyRoot,
    DxilPipeline,
}
impl Kind {
    fn iid(self) -> [u8; 16] {
        match self {
            Self::Device => DEVICE,
            Self::Queue => QUEUE,
            Self::Allocator => ALLOCATOR,
            Self::List => LIST,
            Self::Fence => FENCE,
            Self::Resource => RESOURCE,
            Self::RtvHeap => RTV_HEAP,
            Self::EmptyRoot => EMPTY_ROOT,
            Self::DxilPipeline => DXIL_PIPELINE,
        }
    }
}
const RESOURCE: [u8; 16] = [
    0xbe, 0x42, 0x64, 0x69, 0x2e, 0xa7, 0x59, 0x40, 0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad,
];
const GENERIC_READ: u32 = 0xac3;
const MAX_RESOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
struct ResourceInfo {
    bytes: usize,
    upload: Option<u64>,
    dimension: ResourceDimension,
    initial_state: u32,
    maps: u32,
}
const RTV_HEAP: [u8; 16] = [
    0x1d, 0x47, 0xfb, 0x8e, 0x6c, 0x61, 0x49, 0x4f, 0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51,
];
const RTV_INCREMENT: u64 = 32;
struct RtvInfo {
    base: u64,
    slots: Vec<Option<(u64, GraphicsHandle)>>,
}
const EMPTY_ROOT: [u8; 16] = [
    0x66, 0x6b, 0x4a, 0xc5, 0xdf, 0x72, 0xe8, 0x4e, 0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14,
];
const DXIL_PIPELINE: [u8; 16] = [
    0xf3, 0x30, 0x5a, 0x76, 0x24, 0xf6, 0x6f, 0x4c, 0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45,
];
struct Object {
    kind: Kind,
    references: u32,
    handle: GraphicsHandle,
    parent: Option<u64>,
    resource: Option<ResourceInfo>,
    rtv: Option<RtvInfo>,
    dxil_pipeline: Option<u32>,
}
#[derive(Default)]
struct Objects(BTreeMap<u64, Object>, u64);
fn read_iid(memory: &GuestMemory, at: u64) -> Result<Option<[u8; 16]>, ExitReason> {
    if at == 0 {
        return Ok(None);
    }
    let mut iid = [0; 16];
    memory
        .read_bytes(at, &mut iid)
        .map_err(ExitReason::MemoryFault)?;
    Ok(Some(iid))
}
fn allocate(
    memory: &mut GuestMemory,
    objects: &mut Objects,
    kind: Kind,
    handle: GraphicsHandle,
    parent: Option<u64>,
    vtable: &[u64],
) -> Result<Option<u64>, ExitReason> {
    if objects.0.len() >= 128 {
        return Ok(None);
    }
    let Ok(at) = memory.map_heap_allocation(PROCESS_HEAP, 8 + vtable.len() * 8) else {
        return Ok(None);
    };
    let write = (|| {
        memory
            .write_u64(at, at + 8)
            .map_err(ExitReason::MemoryFault)?;
        for (i, entry) in vtable.iter().enumerate() {
            memory
                .write_u64(at + 8 + i as u64 * 8, *entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok::<_, ExitReason>(())
    })();
    if let Err(error) = write {
        memory.release_heap_allocation(PROCESS_HEAP, at);
        return Err(error);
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
            dxil_pipeline: None,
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
    if iid != UNKNOWN && iid != object.kind.iid() {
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
fn add_ref(objects: &Mutex<Objects>, at: u64) -> u64 {
    let mut objects = objects.lock().unwrap();
    let Some(object) = objects.0.get_mut(&at) else {
        return 0;
    };
    if let Some(next) = object.references.checked_add(1) {
        object.references = next;
    }
    u64::from(object.references)
}
fn release(
    objects: &Mutex<Objects>,
    state: &ServicesState,
    memory: &mut GuestMemory,
    mut at: u64,
) -> Result<u64, ExitReason> {
    let mut objects = objects.lock().unwrap();
    let mut graphics = state.graphics.lock().unwrap();
    let mut first = true;
    loop {
        let Some(object) = objects.0.get_mut(&at) else {
            return if first { Ok(0) } else { Err(FAULT) };
        };
        if object.references > 1 {
            object.references -= 1;
            return Ok(if first {
                u64::from(object.references)
            } else {
                0
            });
        }
        match object.kind {
            Kind::Device => graphics.destroy_device(object.handle),
            Kind::Queue => graphics.destroy_command_queue(object.handle),
            Kind::Allocator => graphics.destroy_command_allocator(object.handle),
            Kind::List => graphics.destroy_command_list(object.handle),
            Kind::Fence => graphics.destroy_fence(object.handle),
            Kind::Resource => graphics.destroy_resource(object.handle),
            Kind::RtvHeap | Kind::EmptyRoot | Kind::DxilPipeline => Ok(()),
        }
        .map_err(|_| FAULT)?;
        let parent = object.parent;
        let backing = object.resource.as_ref().and_then(|r| r.upload);
        objects.0.remove(&at);
        if let Some(backing) = backing {
            if !memory.release_heap_allocation(PROCESS_HEAP, backing) {
                return Err(FAULT);
            }
        }
        if !memory.release_heap_allocation(PROCESS_HEAP, at) {
            return Err(FAULT);
        }
        match parent {
            Some(p) => {
                at = p;
                first = false;
            }
            None => return Ok(0),
        }
    }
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
    if args.rcx != 0 || args.rdx as u32 != 0xb000 {
        return Ok(UNSUPPORTED);
    }
    if iid != DEVICE {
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
    let ty = if kind == Kind::Queue {
        if args.rdx == 0 {
            return Ok(INVALID);
        }
        let ty = memory.read_u32(args.rdx).map_err(ExitReason::MemoryFault)?;
        for offset in [4, 8, 12] {
            if memory
                .read_u32(args.rdx + offset)
                .map_err(ExitReason::MemoryFault)?
                != 0
            {
                return Ok(UNSUPPORTED);
            }
        }
        ty
    } else {
        args.rdx as u32
    };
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
    memory
        .write_u64(args.r9, at)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

// This slice admits only default flags, null PSO, and one-list submissions.
// It does not claim shader, resource, draw, or DXGI support.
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
    if a.r8 as u32 != 0 || a.rdx == u64::MAX {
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
fn command_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().unwrap();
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
            let Some(alloc) = o.0.get(&a.rdx) else {
                return Ok(INVALID);
            };
            Ok(if g.reset_command_list(obj.handle, alloc.handle).is_ok() {
                0
            } else {
                INVALID
            })
        }
        ("QueueExecute", Kind::Queue) => {
            // PHOENIX XII: bounded ExecuteCommandLists; no work before all
            // guest object references and the complete array are validated.
            let count = a.rdx as u32 as usize;
            if count == 0 { return Ok(0); }
            let trace = std::env::var_os("XENORA_GRAPHICS_TRACE").is_some();
            if count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 8) {
                if trace { eprintln!("[graphics-submit] rejected invalid list array count={count}"); }
                return Err(FAULT);
            }
            let mut lists = Vec::with_capacity(count);
            for index in 0..count {
                let at = a.r8.checked_add(index as u64 * 8).ok_or(FAULT)?;
                let ptr = m.read_u64(at).map_err(ExitReason::MemoryFault)?;
                let Some(list) = o.0.get(&ptr) else {
                    if trace { eprintln!("[graphics-submit] invalid list at index={index}"); }
                    return Err(FAULT);
                };
                if list.kind != Kind::List {
                    if trace { eprintln!("[graphics-submit] wrong object type at index={index}"); }
                    return Err(FAULT);
                }
                lists.push(list.handle);
            }
            if trace { eprintln!("[graphics-submit] queue={:#x} lists={count}", obj.handle.to_u64()); }
            if let Err(error) = g.execute_command_lists(obj.handle, &lists, m) {
                if trace { eprintln!("[graphics-submit] failed: {error:?}"); }
                return Err(FAULT);
            }
            if trace { eprintln!("[graphics-submit] completed lists={count}"); }
            Ok(0)
        }
        ("QueueSignal", Kind::Queue) => {
            let Some(f) = o.0.get(&a.rdx) else {
                return Ok(INVALID);
            };
            if f.kind != Kind::Fence {
                return Ok(INVALID);
            }
            Ok(if g.queue_signal(obj.handle, f.handle, a.r8).is_ok() {
                0
            } else {
                INVALID
            })
        }
        ("FenceCompleted", Kind::Fence) => g.fence_completed_value(obj.handle).map_err(|_| FAULT),
        _ => Err(FAULT),
    }
}

fn read32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}
fn read64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
fn read16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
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
    if !matches!(heap_type, 1 | 2)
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
    let format = read32(&raw, 32);
    let layout = read32(&raw, 44);
    let flags = read32(&raw, 48);
    if !matches!(read64(&raw, 8), 0 | 65536)
        || depth != 1
        || mips != 1
        || read32(&raw, 36) != 1
        || read32(&raw, 40) != 0
    {
        return Ok(UNSUPPORTED);
    }
    let (dimension, bytes, rgba8) = match read32(&raw, 0) {
        1 if width > 0 && height == 1 && format == 0 && layout == 1 && flags == 0 => {
            if (heap_type == 2 && initial != GENERIC_READ)
                || (heap_type == 1 && !matches!(initial, 0 | 1 | 2 | 0x400 | 0x800))
            {
                return Ok(UNSUPPORTED);
            }
            (ResourceDimension::Buffer, width, false)
        }
        3 if heap_type == 1
            && (1..=4096).contains(&width)
            && (1..=4096).contains(&height)
            && format == 28
            && layout == 0
            && flags == 1
            && initial == 4 =>
        {
            (
                ResourceDimension::Texture2D,
                width * u64::from(height) * 4,
                true,
            )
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
            .filter_map(|x| x.resource.as_ref().map(|r| r.bytes))
            .sum();
    if total.saturating_add(bytes) > MAX_TOTAL_RESOURCE_BYTES || o.0.len() >= 128 {
        return Ok(OUT_OF_MEMORY);
    }
    let backing = if heap_type == 2 {
        let Ok(at) = m.map_heap_allocation(PROCESS_HEAP, bytes) else {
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
        mip_levels: mips,
        format_rgba8: rgba8,
    };
    let mut g = state.graphics.lock().unwrap();
    let h = match g.create_committed_resource(dev, desc, ResourceStates(initial), backing) {
        Ok(h) => h,
        Err(_) => {
            if let Some(at) = backing {
                m.release_heap_allocation(PROCESS_HEAP, at);
            }
            return Ok(UNSUPPORTED);
        }
    };
    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), vt) {
        Ok(Some(ptr)) => {
            o.0.get_mut(&ptr).unwrap().resource = Some(ResourceInfo {
                bytes,
                upload: backing,
                dimension,
                initial_state: initial,
                maps: 0,
            });
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            if let Some(at) = backing {
                if !m.release_heap_allocation(PROCESS_HEAP, at) {
                    return Err(FAULT);
                }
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
        || di.initial_state != 0x400
        || !matches!(si.initial_state, 0x800 | GENERIC_READ)
        || count == 0
    {
        return Err(FAULT);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .cmd_copy_buffer_region(list.handle, dst.handle, a.r8, src.handle, src_offset, count)
        .map_err(|_| FAULT)?;
    Ok(0)
}

fn new_rtv_heap(
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 == 0 {
        return Ok(INVALID);
    }
    m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    if read_iid(m, a.r8)? != Some(RTV_HEAP) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 {
        return Ok(INVALID);
    }
    let mut d = [0u8; 16];
    m.read_bytes(a.rdx, &mut d)
        .map_err(ExitReason::MemoryFault)?;
    let count = read32(&d, 4);
    // D3D12_DESCRIPTOR_HEAP_TYPE_RTV; CPU-only, single node.
    if read32(&d, 0) != 2 || !(1..=64).contains(&count) || read32(&d, 8) != 0 || read32(&d, 12) > 1
    {
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(dev) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if dev.kind != Kind::Device {
        return Ok(INVALID);
    }
    if dev.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    // Opaque, monotonically assigned CPU descriptor tokens, not guest pointers.
    let Some(base) =
        o.1.checked_mul(4096)
            .and_then(|x| x.checked_add(0x6000_0000_0000))
    else {
        return Ok(OUT_OF_MEMORY);
    };
    let Some(next) = o.1.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    let Some(ptr) = allocate(
        m,
        &mut o,
        Kind::RtvHeap,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    o.1 = next;
    o.0.get_mut(&ptr).unwrap().rtv = Some(RtvInfo {
        base,
        slots: vec![None; count as usize],
    });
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
            Ok(if a.rdx as u32 == 2 { RTV_INCREMENT } else { 0 })
        }
        "RtvCpuStart" => {
            let heap = o.0.get(&a.rcx).and_then(|x| x.rtv.as_ref()).ok_or(FAULT)?;
            // MS x64 C++ virtual member returning a struct: hidden result in RDX.
            if a.rdx == 0 {
                return Err(FAULT);
            }
            m.write_u64(a.rdx, heap.base)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rdx)
        }
        "CreateRtv" => {
            // Only default RTV description for a single-level RGBA8 texture.
            if a.r8 != 0 {
                return Err(FAULT);
            }
            let (hp, i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            let res = o.0.get(&a.rdx).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if heap.parent != Some(a.rcx)
                || res.parent != Some(a.rcx)
                || info.dimension != ResourceDimension::Texture2D
                || info.initial_state != 4
            {
                return Err(FAULT);
            }
            let handle = res.handle;
            o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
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
            let res = o.0.get(&ptr).ok_or(FAULT)?;
            if res.handle != handle || res.parent != Some(device) {
                return Err(FAULT);
            }
            let mut raw = [0u8; 16];
            m.read_bytes(a.r8, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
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
                        (res.parent == Some(device) && off.checked_add(size) == Some(info.bytes))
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
    if a.rdx > 1 || a.r8 == 0 || !(44..=4096).contains(&a.r9) {
        return Ok(UNSUPPORTED);
    }
    let mut raw = vec![0u8; a.r9 as usize];
    m.read_bytes(a.r8, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    if &raw[..4] != b"DXBC"
        || read32(&raw, 20) != 1
        || read32(&raw, 24) as usize != raw.len()
        || read32(&raw, 28) != 1
        || read32(&raw, 32) != 36
        || &raw[36..40] != b"RTS0"
        || read32(&raw, 40) as usize != raw.len() - 44
    {
        return Ok(UNSUPPORTED);
    }
    let Ok(model) = crate::root_signature_codec::RootSignature::decode_rts0(&raw[44..]) else {
        return Ok(INVALID);
    };
    if model.flags != 0 || !model.parameters.is_empty() {
        return Ok(UNSUPPORTED);
    }
    // The existing serializer emits the canonical container and its digest.
    if super::d3d_root_blob::container(&model).ok().as_deref() != Some(raw.as_slice()) {
        return Ok(INVALID);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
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
    Ok(0)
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
        return Ok(UNSUPPORTED);
    }
    let mut shaders = Vec::new();
    for offset in [8usize, 24] {
        let ptr = read64(&raw, offset);
        let n = read64(&raw, offset + 8);
        if ptr == 0 || !(32..=1024 * 1024).contains(&n) {
            return Ok(INVALID);
        }
        let mut bytes = vec![0u8; n as usize];
        m.read_bytes(ptr, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push(bytes);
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
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
    let cmd = match name {
        "ListDxilPipeline" => {
            let p =
                o.0.get(&a.rdx)
                    .filter(|x| x.kind == Kind::DxilPipeline && x.parent == Some(device))
                    .ok_or(FAULT)?;
            C::SetProvisionedDxilPipeline {
                id: p.dxil_pipeline.ok_or(FAULT)?,
            }
        }
        "ListDxilRoot" => {
            if !o
                .0
                .get(&a.rdx)
                .is_some_and(|x| x.kind == Kind::EmptyRoot && x.parent == Some(device))
            {
                return Err(FAULT);
            }
            C::SetProvisionedDxilRoot
        }
        "ListDxilTopology" => {
            if a.rdx != 4 {
                return Err(FAULT);
            }
            C::SetProvisionedDxilTopology
        }
        "ListDxilTarget" => {
            if a.rdx != 1
                || a.r8 == 0
                || a.r9 > 1
                || a.get(4, m).map_err(ExitReason::MemoryFault)? != 0
            {
                return Err(FAULT);
            }
            let token = m.read_u64(a.r8).map_err(ExitReason::MemoryFault)?;
            let (hp, i) = rtv_slot(&o, token).ok_or(FAULT)?;
            let heap =
                o.0.get(&hp)
                    .filter(|x| x.parent == Some(device))
                    .ok_or(FAULT)?;
            let (ptr, handle) = heap.rtv.as_ref().ok_or(FAULT)?.slots[i].ok_or(FAULT)?;
            if !o
                .0
                .get(&ptr)
                .is_some_and(|x| x.handle == handle && x.parent == Some(device))
            {
                return Err(FAULT);
            }
            C::SetProvisionedDxilTarget { target: handle }
        }
        "ListDxilDraw" => {
            if a.rdx != 3
                || a.r8 != 1
                || a.r9 != 0
                || a.get(4, m).map_err(ExitReason::MemoryFault)? != 0
            {
                return Err(FAULT);
            }
            C::DrawProvisionedDxilTriangle
        }
        _ => return Err(FAULT),
    };
    state
        .graphics
        .lock()
        .unwrap()
        .record_provisioned_dxil(list.handle, cmd)
        .map_err(|_| FAULT)?;
    Ok(0)
}
fn register_dxil_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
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
    let mut root = vec![unsupported; 8];
    root[..3].copy_from_slice(base);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateEmptyRootSignature",
        ServiceStatus::Partial,
        move |a, _, m| new_empty_root(&o, &root, a, m),
    );
    let mut pipeline = vec![unsupported; 9];
    pipeline[..3].copy_from_slice(base);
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
    unsupported: u64,
) {
    for name in [
        "RtvIncrement",
        "RtvCpuStart",
        "CreateRtv",
        "ListClearRtv",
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
    vt[9] = tr(registry, "RtvCpuStart");
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateRtvHeap",
        ServiceStatus::Partial,
        move |a, _, m| new_rtv_heap(&o, &vt, a, m),
    );
}

fn register_resource_services(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    objects: &Arc<Mutex<Objects>>,
    base: &[u64],
    unsupported: u64,
) {
    for name in ["ResourceMap", "ResourceUnmap", "ListCopyBuffer"] {
        let st = Arc::clone(state);
        let o = Arc::clone(objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            match name {
                "ResourceMap" => resource_map(&o, a, m),
                "ResourceUnmap" => resource_unmap(&o, a, m),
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
    vt[8] = tr(registry, "ResourceMap");
    vt[9] = tr(registry, "ResourceUnmap");
    vt[11] = tr(registry, "ResourceGpuVa");
    let st = Arc::clone(state);
    let o = Arc::clone(objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource",
        ServiceStatus::Partial,
        move |a, _, m| new_resource(&st, &o, &vt, a, m),
    );
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = register_objects(registry, state);
}

fn register_objects(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Arc<Mutex<Objects>> {
    let objects = Arc::new(Mutex::new(Objects::default()));
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "GetNodeCount",
        "Unsupported",
        "AllocatorReset",
        "ListClose",
        "ListReset",
        "QueueExecute",
        "QueueSignal",
        "FenceCompleted",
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
                "GetNodeCount" => {
                    let o = objects.lock().unwrap();
                    if o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        Ok(1)
                    } else {
                        Err(FAULT)
                    }
                }
                "Unsupported" => Err(FAULT),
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
    let unsupported = trampoline(registry, "Unsupported");
    register_rtv_services(registry, state, &objects, &base, unsupported);
    register_dxil_services(registry, state, &objects, &base, unsupported);
    register_resource_services(registry, state, &objects, &base, unsupported);
    let mut device = vec![unsupported; 44];
    device[..3].copy_from_slice(&base);
    device[7] = trampoline(registry, "GetNodeCount");
    let mut queue = vec![unsupported; 20];
    queue[..3].copy_from_slice(&base);
    queue[10] = trampoline(registry, "QueueExecute");
    queue[14] = trampoline(registry, "QueueSignal");
    let mut allocator = vec![unsupported; 9];
    allocator[..3].copy_from_slice(&base);
    allocator[8] = trampoline(registry, "AllocatorReset");
    let mut list = vec![unsupported; 60];
    list[..3].copy_from_slice(&base);
    list[9] = trampoline(registry, "ListClose");
    list[10] = trampoline(registry, "ListReset");
    list[15] = trampoline(registry, "ListCopyBuffer");
    list[21] = trampoline(registry, "ListViewport");
    list[22] = trampoline(registry, "ListScissor");
    list[44] = trampoline(registry, "ListVertexBuffers");
    list[48] = trampoline(registry, "ListClearRtv");
    list[12] = trampoline(registry, "ListDxilDraw");
    list[20] = trampoline(registry, "ListDxilTopology");
    list[25] = trampoline(registry, "ListDxilPipeline");
    list[30] = trampoline(registry, "ListDxilRoot");
    list[46] = trampoline(registry, "ListDxilTarget");
    let mut fence = vec![unsupported; 11];
    fence[..3].copy_from_slice(&base);
    fence[8] = trampoline(registry, "FenceCompleted");
    for (name, kind, methods) in [
        ("CreateCommandQueue", Kind::Queue, queue),
        ("CreateCommandAllocator", Kind::Allocator, allocator),
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| create_child(&state, &objects, &methods, kind, args, memory),
        );
    }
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
    ] {
        device[slot] = trampoline(registry, name);
    }
    let state = Arc::clone(state);
    let result = Arc::clone(&objects);
    device[27] = trampoline(registry, "CreateCommittedResource");
    device[14] = trampoline(registry, "CreateRtvHeap");
    device[15] = trampoline(registry, "RtvIncrement");
    device[20] = trampoline(registry, "CreateRtv");
    device[10] = trampoline(registry, "CreateDxilGraphicsPipeline");
    device[16] = trampoline(registry, "CreateEmptyRootSignature");
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        move |args, _, memory| create_device(&state, &objects, &device, args, memory),
    );
    result
}

#[cfg(test)]
mod phoenix_iv_tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::memory::MemoryPermissions;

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
}
