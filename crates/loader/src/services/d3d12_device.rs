// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded public D3D12 COM ownership. Unsupported vtable calls trap.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::graphics::{CommandListType, GraphicsHandle};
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Device,
    Queue,
    Allocator,
}
impl Kind {
    fn iid(self) -> [u8; 16] {
        match self {
            Self::Device => DEVICE,
            Self::Queue => QUEUE,
            Self::Allocator => ALLOCATOR,
        }
    }
}
struct Object {
    kind: Kind,
    references: u32,
    handle: GraphicsHandle,
    parent: Option<u64>,
}
#[derive(Default)]
struct Objects(BTreeMap<u64, Object>);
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
    at: u64,
) -> Result<u64, ExitReason> {
    let mut objects = objects.lock().unwrap();
    let Some(object) = objects.0.get_mut(&at) else {
        return Ok(0);
    };
    if object.references > 1 {
        object.references -= 1;
        return Ok(u64::from(object.references));
    }
    let mut graphics = state.graphics.lock().unwrap();
    match object.kind {
        Kind::Device => graphics.destroy_device(object.handle),
        Kind::Queue => graphics.destroy_command_queue(object.handle),
        Kind::Allocator => graphics.destroy_command_allocator(object.handle),
    }
    .map_err(|_| FAULT)?;
    let parent = object.parent;
    objects.0.remove(&at);
    if !memory.release_heap_allocation(PROCESS_HEAP, at) {
        return Err(FAULT);
    }
    if let Some(parent) = parent {
        let owner = objects.0.get_mut(&parent).ok_or(FAULT)?;
        owner.references -= 1;
        if owner.references == 0 {
            graphics.destroy_device(owner.handle).map_err(|_| FAULT)?;
            objects.0.remove(&parent);
            if !memory.release_heap_allocation(PROCESS_HEAP, parent) {
                return Err(FAULT);
            }
        }
    }
    Ok(0)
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let objects = Arc::new(Mutex::new(Objects::default()));
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "GetNodeCount",
        "Unsupported",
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
                "GetNodeCount" => Ok(1),
                _ => Err(FAULT),
            },
        );
    }
    let trampoline = |registry: &ImportRegistry, name: &str| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIVATE, name).unwrap())
    };
    let base = [
        trampoline(registry, "QueryInterface"),
        trampoline(registry, "AddRef"),
        trampoline(registry, "Release"),
    ];
    let unsupported = trampoline(registry, "Unsupported");
    let mut device = vec![unsupported; 44];
    device[..3].copy_from_slice(&base);
    device[7] = trampoline(registry, "GetNodeCount");
    let mut queue = vec![unsupported; 20];
    queue[..3].copy_from_slice(&base);
    let mut allocator = vec![unsupported; 9];
    allocator[..3].copy_from_slice(&base);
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
    device[8] = trampoline(registry, "CreateCommandQueue");
    device[9] = trampoline(registry, "CreateCommandAllocator");
    let state = Arc::clone(state);
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        move |args, _, memory| create_device(&state, &objects, &device, args, memory),
    );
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
}
