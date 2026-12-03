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
}
impl Kind {
    fn iid(self) -> [u8; 16] {
        match self {
            Self::Device => DEVICE,
            Self::Queue => QUEUE,
            Self::Allocator => ALLOCATOR,
            Self::List => LIST,
            Self::Fence => FENCE,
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
        }
        .map_err(|_| FAULT)?;
        let parent = object.parent;
        objects.0.remove(&at);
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
            // Void API: do not report success for unsupported or failed work.
            if a.rdx as u32 == 0 {
                return Ok(0);
            }
            if a.rdx as u32 != 1 || a.r8 == 0 {
                return Err(FAULT);
            }
            let ptr = m.read_u64(a.r8).map_err(ExitReason::MemoryFault)?;
            let Some(list) = o.0.get(&ptr) else {
                return Err(FAULT);
            };
            if list.kind != Kind::List {
                return Err(FAULT);
            }
            g.execute_command_list(obj.handle, list.handle, m)
                .map_err(|_| FAULT)?;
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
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
}
