// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicitly registered synthetic COM classes and experimental activation
//! services. Each class has its own interface set and a guest-backed vtable.

mod automation;
mod winrt;

use super::ServicesState;
use super::com::{ApartmentIdentity, CO_E_NOTINITIALIZED};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;
use std::sync::Arc;

const MODULE: &str = "xenora_com_fixture.dll";
/// Private, synthetic fixture class ID in Windows GUID memory order.
pub const CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0x00, 0x00, 0x01,
];
/// An original synthetic class whose additional interface returns a value.
pub const VALUE_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0x00, 0x00, 0x02,
];
/// IValue inherits IUnknown and appends `GetValue(UINT32 *)`.
pub const IID_VALUE: [u8; 16] = [
    0x52, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0x00, 0x00, 0x02,
];
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_FACTORY: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const RPC_E_WRONG_THREAD: u64 = 0x8001_010e;
const E_UNEXPECTED: u64 = 0x8000_ffff;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110u32 as i32;
const UNSUPPORTED: ExitReason = ExitReason::IllegalInstruction(0xfe);
const LIMIT: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Factory,
    Object,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Unknown,
    Value,
}
struct Object {
    kind: Kind,
    class: Class,
    references: u32,
    apartment: ApartmentIdentity,
}
#[derive(Default)]
pub(super) struct Fixture {
    methods: Option<[u64; 6]>,
    classes: BTreeMap<[u8; 16], Class>,
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    server_locks: u32,
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
fn read_guid(memory: &GuestMemory, address: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(address, &mut guid).map_err(fault)?;
    Ok(guid)
}
fn supports(kind: Kind, class: Class, iid: &[u8; 16]) -> bool {
    *iid == IID_UNKNOWN
        || (kind == Kind::Factory && *iid == IID_FACTORY)
        || (kind == Kind::Object && class == Class::Value && *iid == IID_VALUE)
}
impl Fixture {
    fn allocate(
        &mut self,
        memory: &mut GuestMemory,
        kind: Kind,
        class: Class,
        apartment: ApartmentIdentity,
    ) -> Result<u64, ExitReason> {
        let methods = self.methods.ok_or(UNSUPPORTED)?;
        if self.objects.len() == LIMIT {
            return Ok(0);
        }
        let heap = match self.heap.filter(|h| memory.has_heap(*h)) {
            Some(heap) => heap,
            None => match memory.create_private_heap(0) {
                Some(heap) => {
                    self.heap = Some(heap);
                    heap
                }
                None => return Ok(0),
            },
        };
        // Object pointer followed by an immutable-by-contract guest vtable.
        let address = match memory.map_heap_allocation(heap, 48) {
            Ok(address) => address,
            Err(_) => return Ok(0),
        };
        let mut data = [0u8; 48];
        data[..8].copy_from_slice(&(address + 8).to_le_bytes());
        for (i, method) in methods[..3].iter().enumerate() {
            data[8 + i * 8..16 + i * 8].copy_from_slice(&method.to_le_bytes());
        }
        match (kind, class) {
            (Kind::Factory, _) => {
                data[32..40].copy_from_slice(&methods[3].to_le_bytes());
                data[40..48].copy_from_slice(&methods[4].to_le_bytes());
            }
            (Kind::Object, Class::Value) => {
                data[32..40].copy_from_slice(&methods[5].to_le_bytes());
            }
            (Kind::Object, Class::Unknown) => {}
        }
        if let Err(error) = memory.write_bytes(address, &data) {
            memory.release_heap_allocation(heap, address);
            return Err(fault(error));
        }
        self.objects.insert(
            address,
            Object {
                kind,
                class,
                references: 1,
                apartment,
            },
        );
        Ok(address)
    }

    fn destroy(&mut self, memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
        let heap = self.heap.ok_or(UNSUPPORTED)?;
        if !memory.release_heap_allocation(heap, address) {
            return Err(UNSUPPORTED);
        }
        self.objects.remove(&address);
        Ok(())
    }

    fn caller_error(
        &self,
        address: u64,
        apartment: Option<ApartmentIdentity>,
    ) -> Result<Option<u64>, ExitReason> {
        let Some(apartment) = apartment else {
            return Ok(Some(CO_E_NOTINITIALIZED as u32 as u64));
        };
        let object = self.objects.get(&address).ok_or(UNSUPPORTED)?;
        Ok((object.apartment != apartment).then_some(RPC_E_WRONG_THREAD))
    }

    fn create(
        &mut self,
        memory: &mut GuestMemory,
        kind: Kind,
        class: Class,
        apartment: ApartmentIdentity,
        output: u64,
    ) -> Result<i32, ExitReason> {
        memory.check_write(output, 8).map_err(fault)?;
        let address = self.allocate(memory, kind, class, apartment)?;
        if address == 0 {
            return Ok(E_OUTOFMEMORY);
        }
        if let Err(error) = memory.write_u64(output, address) {
            self.destroy(memory, address)?;
            return Err(fault(error));
        }
        Ok(0)
    }
}

/// Retire synthetic objects when their apartment has ended. The snapshot
/// releases the COM lock before taking the fixture lock. The guest scheduler
/// serializes service calls and memory operations.
pub(super) fn retire_inactive(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let active = state.com().active_identities();
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    let retired: Vec<u64> = fixture
        .objects
        .iter()
        .filter(|(_, object)| !active.contains(&object.apartment))
        .map(|(&address, _)| address)
        .collect();
    for address in retired {
        fixture.destroy(memory, address)?;
    }
    Ok(())
}

fn caller_identity(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<Option<ApartmentIdentity>, ExitReason> {
    retire_inactive(state, memory)?;
    Ok(state.com().identity(teb))
}

/// Returns `None` when the opt-in fixture does not own this class ID.
pub(super) struct Activation<'a> {
    pub clsid: &'a [u8; 16],
    pub iid: &'a [u8; 16],
    pub outer: u64,
    pub output: u64,
    pub factory: bool,
    pub class_context: u32,
    pub apartment: ApartmentIdentity,
}

pub(super) fn activate(
    state: &ServicesState,
    memory: &mut GuestMemory,
    request: Activation<'_>,
) -> Result<Option<i32>, ExitReason> {
    retire_inactive(state, memory)?;
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    let Some(&class) = fixture.classes.get(request.clsid) else {
        return Ok(None);
    };
    if request.class_context & 1 == 0 {
        return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
    }
    let kind = if request.factory {
        Kind::Factory
    } else {
        Kind::Object
    };
    if request.outer != 0 {
        return Ok(Some(CLASS_E_NOAGGREGATION));
    }
    if !supports(kind, class, request.iid) {
        return Ok(Some(E_NOINTERFACE));
    }
    fixture
        .create(memory, kind, class, request.apartment, request.output)
        .map(Some)
}

pub(super) struct MultiActivation<'a> {
    pub clsid: &'a [u8; 16],
    pub outer: u64,
    pub class_context: u32,
    pub output: u64,
    pub records: Vec<u8>,
    pub iids: Vec<[u8; 16]>,
    pub apartment: ApartmentIdentity,
}

pub(super) fn activate_multiple(
    state: &ServicesState,
    memory: &mut GuestMemory,
    mut request: MultiActivation<'_>,
) -> Result<Option<i32>, ExitReason> {
    retire_inactive(state, memory)?;
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    let Some(&class) = fixture.classes.get(request.clsid) else {
        return Ok(None);
    };
    if request.class_context & 1 == 0 {
        return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
    }
    if request.outer != 0 {
        return Ok(Some(CLASS_E_NOAGGREGATION));
    }
    memory
        .check_write(request.output, request.records.len())
        .map_err(fault)?;
    let supported = request
        .iids
        .iter()
        .filter(|iid| supports(Kind::Object, class, iid))
        .count();
    let address = if supported == 0 {
        0
    } else {
        fixture.allocate(memory, Kind::Object, class, request.apartment)?
    };
    if supported != 0 && address == 0 {
        return Ok(Some(E_OUTOFMEMORY));
    }
    if address != 0 {
        fixture
            .objects
            .get_mut(&address)
            .expect("new fixture object")
            .references = supported as u32;
    }
    for (index, iid) in request.iids.iter().enumerate() {
        let offset = index * 24;
        let found = supports(Kind::Object, class, iid);
        request.records[offset + 8..offset + 16]
            .copy_from_slice(&(if found { address } else { 0 }).to_le_bytes());
        let hr = if found { 0 } else { E_NOINTERFACE as u32 };
        request.records[offset + 16..offset + 20].copy_from_slice(&hr.to_le_bytes());
    }
    if let Err(error) = memory.write_bytes(request.output, &request.records) {
        if address != 0 {
            fixture.destroy(memory, address)?;
        }
        return Err(fault(error));
    }
    Ok(Some(if supported == 0 {
        E_NOINTERFACE
    } else if supported == request.iids.len() {
        0
    } else {
        0x0008_0012
    }))
}

/// Installs a synthetic class for original fixture programs only. Standard
/// runtime registration does not enable this class.
pub fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let state_query = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "QueryInterface",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_query, memory, cpu.gs_base)?;
            if args.r8 == 0 {
                return Ok(E_POINTER as u32 as u64);
            }
            memory.write_u64(args.r8, 0).map_err(fault)?;
            let iid = read_guid(memory, args.rdx)?;
            let mut fixture = state_query.com_fixture.lock().expect("COM fixture");
            if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                return Ok(error);
            }
            let object = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
            if !supports(object.kind, object.class, &iid) {
                return Ok(E_NOINTERFACE as u32 as u64);
            }
            let references = object.references.checked_add(1).ok_or(UNSUPPORTED)?;
            memory.write_u64(args.r8, args.rcx).map_err(fault)?;
            object.references = references;
            Ok(0)
        },
    );
    let state_add = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "AddRef",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_add, memory, cpu.gs_base)?;
            let mut fixture = state_add.com_fixture.lock().expect("COM fixture");
            if fixture.caller_error(args.rcx, apartment)?.is_some() {
                return Err(UNSUPPORTED);
            }
            let object = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
            object.references = object.references.checked_add(1).ok_or(UNSUPPORTED)?;
            Ok(u64::from(object.references))
        },
    );
    let state_release = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "Release",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_release, memory, cpu.gs_base)?;
            let mut fixture = state_release.com_fixture.lock().expect("COM fixture");
            if fixture.caller_error(args.rcx, apartment)?.is_some() {
                return Err(UNSUPPORTED);
            }
            let object = fixture.objects.get_mut(&args.rcx).ok_or(UNSUPPORTED)?;
            let remaining = object.references.checked_sub(1).ok_or(UNSUPPORTED)?;
            if remaining == 0 {
                fixture.destroy(memory, args.rcx)?;
            } else {
                object.references = remaining;
            }
            Ok(u64::from(remaining))
        },
    );
    let state_create = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "CreateInstance",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_create, memory, cpu.gs_base)?;
            if args.r9 == 0 {
                return Ok(E_POINTER as u32 as u64);
            }
            memory.write_u64(args.r9, 0).map_err(fault)?;
            let iid = read_guid(memory, args.r8)?;
            let mut fixture = state_create.com_fixture.lock().expect("COM fixture");
            if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                return Ok(error);
            }
            let Some(Object {
                kind: Kind::Factory,
                class,
                apartment,
                ..
            }) = fixture.objects.get(&args.rcx)
            else {
                return Err(UNSUPPORTED);
            };
            let class = *class;
            let apartment = *apartment;
            if args.rdx != 0 {
                return Ok(CLASS_E_NOAGGREGATION as u32 as u64);
            }
            if !supports(Kind::Object, class, &iid) {
                return Ok(E_NOINTERFACE as u32 as u64);
            }
            fixture
                .create(memory, Kind::Object, class, apartment, args.r9)
                .map(|hr| hr as u32 as u64)
        },
    );
    let state_value = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "GetValue",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_value, memory, cpu.gs_base)?;
            if args.rdx == 0 {
                return Ok(E_POINTER as u32 as u64);
            }
            memory.check_write(args.rdx, 4).map_err(fault)?;
            let fixture = state_value.com_fixture.lock().expect("COM fixture");
            if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                return Ok(error);
            }
            if !fixture
                .objects
                .get(&args.rcx)
                .is_some_and(|object| object.kind == Kind::Object && object.class == Class::Value)
            {
                return Err(UNSUPPORTED);
            }
            memory.write_u32(args.rdx, 42).map_err(fault)?;
            Ok(0)
        },
    );
    let state_lock = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "LockServer",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let apartment = caller_identity(&state_lock, memory, cpu.gs_base)?;
            let mut fixture = state_lock.com_fixture.lock().expect("COM fixture");
            if let Some(error) = fixture.caller_error(args.rcx, apartment)? {
                return Ok(error);
            }
            if !fixture
                .objects
                .get(&args.rcx)
                .is_some_and(|object| object.kind == Kind::Factory)
            {
                return Err(UNSUPPORTED);
            }
            // BOOL is a signed 32-bit value and any nonzero value means TRUE.
            let next = if args.rdx as u32 == 0 {
                fixture.server_locks.checked_sub(1)
            } else {
                fixture.server_locks.checked_add(1)
            };
            let Some(next) = next else {
                return Ok(E_UNEXPECTED);
            };
            fixture.server_locks = next;
            Ok(0)
        },
    );
    let state_unload = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "DllCanUnloadNow",
        ServiceStatus::Partial,
        move |_, _, memory| {
            retire_inactive(&state_unload, memory)?;
            let fixture = state_unload.com_fixture.lock().expect("COM fixture");
            Ok(u64::from(
                fixture.server_locks != 0 || !fixture.objects.is_empty(),
            ))
        },
    );
    let trampolines = registry.dynamic_trampolines();
    let names = [
        "QueryInterface",
        "AddRef",
        "Release",
        "CreateInstance",
        "LockServer",
        "GetValue",
    ];
    let methods = names.map(|name| {
        trampolines.expose(
            registry
                .service_index(MODULE, name)
                .expect("COM fixture method"),
        )
    });
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    fixture.methods = Some(methods);
    fixture.classes.insert(CLASS_ID, Class::Unknown);
}

/// Explicitly register additional synthetic COM/WinRT classes and bounded
/// Automation services in a caller-owned guest session. This opt-in seam
/// allows native guest tests while the standard runtime catalog is coordinated.
pub(super) fn register_standard_arrays(registry: &mut ImportRegistry) {
    automation::register_arrays(registry);
}

pub fn register_extensions(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    if !registry.has_binding(MODULE, "QueryInterface") {
        register(registry, state);
    }
    state
        .com_fixture
        .lock()
        .expect("COM fixture")
        .classes
        .insert(VALUE_CLASS_ID, Class::Value);
    automation::register(registry);
    winrt::register(registry, state);
}


// Only the original, explicitly enabled COM fixture is used for the runtime
// provider acceptance test. No commercial class is mapped to this object.
#[cfg(test)]
pub(super) fn runtime_test_acquire(
    state: &ServicesState, memory: &mut GuestMemory, teb: u64,
    clsid: [u8;16], iid: [u8;16],
) -> Result<Option<u64>, ExitReason> {
    retire_inactive(state, memory)?;
    let Some(apartment) = state.com().identity(teb) else { return Ok(None); };
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    let Some(&class) = fixture.classes.get(&clsid) else { return Ok(None); };
    if !supports(Kind::Object, class, &iid) { return Ok(None); }
    let address = fixture.allocate(memory, Kind::Object, class, apartment)?;
    Ok((address != 0).then_some(address))
}
#[cfg(test)]
pub(super) fn runtime_test_live(state: &ServicesState) -> usize {
    state.com_fixture.lock().expect("COM fixture").objects.len()
}
