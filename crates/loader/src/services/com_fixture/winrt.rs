// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in original runtime class. Public WinRT ABI subset from Microsoft Learn
//! (RoInitialize, RoActivateInstance, RoGetActivationFactory, HSTRING,
//! IInspectable and IActivationFactory). No metadata discovery, marshaling,
//! string references, activation of system classes or native WinRT is modeled.
//! The fixture requires balanced RoInitialize/RoUninitialize; mixing COM and
//! WinRT uninitialization calls is outside this bounded apartment contract.
//! Release interfaces before the last apartment member uninitializes. Abandoned
//! interfaces are retired when their owning apartment ends.

use super::super::{ServicesState, com};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "combase.dll";
const VTABLE_DLL: &str = "xenora_winrt_fixture.dll";
const CLASS: &str = "Xenora.Runtime.Object";
const LIMIT: usize = 256;
const MAX_STRING_UNITS: usize = 4096;
const E_POINTER: u64 = 0x8000_4003;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_OUTOFMEMORY: u64 = 0x8007_000e;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_CLASSNOTREG: u64 = 0x8004_0154;
const E_NOTINITIALIZED: u64 = 0x8004_01f0;
const INVALID: ExitReason = ExitReason::IllegalInstruction(0xfe);
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_INSPECTABLE: [u8; 16] = [
    0xe0, 0xe2, 0x86, 0xaf, 0x2d, 0xb1, 0x6a, 0x4c, 0x9c, 0x5a, 0xd7, 0xaa, 0x65, 0x10, 0x1e, 0x90,
];
const IID_FACTORY: [u8; 16] = [0x35, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];

type ResultValue = Result<u64, ExitReason>;
type Handler = fn(&mut Runtime, &mut ServiceContext<'_>, &Win64Args) -> ResultValue;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Factory,
    Instance,
}

impl Kind {
    fn supports(self, iid: [u8; 16]) -> bool {
        iid == IID_UNKNOWN
            || iid == IID_INSPECTABLE
            || (self == Self::Factory && iid == IID_FACTORY)
    }
}

struct Object {
    kind: Kind,
    owner: u64,
    references: u32,
}

#[derive(Clone, Copy)]
struct Apartment {
    generation: u64,
    multi_threaded: bool,
    references: u32,
}

struct StringEntry {
    units: Vec<u16>,
    buffer: u64,
    references: u32,
}

#[derive(Default)]
struct Runtime {
    heap: Option<u64>,
    empty_buffer: Option<u64>,
    strings: BTreeMap<u64, StringEntry>,
    next_string: u64,
    objects: BTreeMap<u64, Object>,
    methods: [u64; 7],
    apartments: BTreeMap<(u64, u32), Apartment>,
    next_generation: u64,
}

impl Runtime {
    fn allocate(&mut self, memory: &mut GuestMemory, bytes: &[u8]) -> ResultValue {
        let heap = match self.heap.filter(|heap| memory.has_heap(*heap)) {
            Some(heap) => heap,
            None => {
                let Some(heap) = memory.create_private_heap(0) else {
                    return Ok(0);
                };
                self.heap = Some(heap);
                heap
            }
        };
        let Ok(address) = memory.map_heap_allocation(heap, bytes.len()) else {
            return Ok(0);
        };
        if let Err(error) = memory.write_bytes(address, bytes) {
            memory.release_heap_allocation(heap, address);
            return Err(ExitReason::MemoryFault(error));
        }
        Ok(address)
    }

    fn free(&self, memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
        if !memory.release_heap_allocation(self.heap.ok_or(INVALID)?, address) {
            return Err(INVALID);
        }
        Ok(())
    }

    fn create_string(&mut self, memory: &mut GuestMemory, units: Vec<u16>) -> ResultValue {
        if units.is_empty() {
            return Ok(0);
        }
        if self.strings.len() >= LIMIT {
            return Ok(0);
        }
        let serial = self
            .next_string
            .checked_add(1)
            .filter(|serial| *serial < (1 << 48))
            .ok_or(INVALID)?;
        let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
        for unit in &units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
        let buffer = self.allocate(memory, &bytes)?;
        if buffer == 0 {
            return Ok(0);
        }
        // An opaque token, distinct from the guest buffer address, prevents a
        // released HSTRING from aliasing a subsequently allocated one.
        let handle = 0x6000_0000_0000_0000 | serial;
        self.next_string = serial;
        self.strings.insert(
            handle,
            StringEntry {
                units,
                buffer,
                references: 1,
            },
        );
        Ok(handle)
    }

    fn units(&self, handle: u64) -> Result<&[u16], ExitReason> {
        if handle == 0 {
            return Ok(&[]);
        }
        self.strings
            .get(&handle)
            .map(|entry| entry.units.as_slice())
            .ok_or(INVALID)
    }

    fn raw_buffer(&mut self, memory: &mut GuestMemory, handle: u64) -> ResultValue {
        if handle != 0 {
            return Ok(self.strings.get(&handle).ok_or(INVALID)?.buffer);
        }
        if let Some(buffer) = self.empty_buffer {
            return Ok(buffer);
        }
        let address = self.allocate(memory, &[0, 0])?;
        if address == 0 {
            return Err(INVALID);
        }
        self.empty_buffer = Some(address);
        Ok(address)
    }

    fn new_object(
        &mut self,
        context: &mut ServiceContext<'_>,
        kind: Kind,
        output: u64,
    ) -> ResultValue {
        if self.objects.len() >= LIMIT {
            return Ok(E_OUTOFMEMORY);
        }
        let owner = self.apartment(context).ok_or(INVALID)?.generation;
        let memory = &mut *context.memory;
        let count = if kind == Kind::Factory { 7 } else { 6 };
        let mut bytes = vec![0; (count + 1) * 8];
        for (index, method) in self.methods[..count].iter().enumerate() {
            bytes[(index + 1) * 8..(index + 2) * 8].copy_from_slice(&method.to_le_bytes());
        }
        let object = self.allocate(memory, &bytes)?;
        if object == 0 {
            return Ok(E_OUTOFMEMORY);
        }
        // Output was checked before allocation by the caller.
        if let Err(error) = memory
            .write_u64(object, object + 8)
            .and_then(|()| memory.write_u64(output, object))
        {
            self.free(memory, object)?;
            return Err(ExitReason::MemoryFault(error));
        }
        self.objects.insert(
            object,
            Object {
                kind,
                owner,
                references: 1,
            },
        );
        Ok(0)
    }

    fn thread_key(context: &ServiceContext<'_>) -> (u64, u32) {
        (context.teb, context.state.thread_id_of(context.teb))
    }

    fn object(
        &mut self,
        context: &ServiceContext<'_>,
        address: u64,
    ) -> Result<&mut Object, ExitReason> {
        let owner = self.apartment(context).ok_or(INVALID)?.generation;
        self.objects
            .get_mut(&address)
            .filter(|object| object.owner == owner)
            .ok_or(INVALID)
    }

    fn apartment(&self, context: &ServiceContext<'_>) -> Option<&Apartment> {
        self.apartments.get(&Self::thread_key(context))
    }

    fn prune_apartments(&mut self, context: &mut ServiceContext<'_>) -> Result<(), ExitReason> {
        self.apartments.retain(|&(_, id), _| {
            if id == context.state.thread_id {
                context.state.main_thread_alive()
            } else {
                context.state.worker_object(id).is_some()
            }
        });
        self.retire_objects(context.memory)
    }

    fn retire_objects(&mut self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        let abandoned: Vec<_> = self
            .objects
            .iter()
            .filter_map(|(&address, object)| {
                (!self
                    .apartments
                    .values()
                    .any(|apartment| apartment.generation == object.owner))
                .then_some(address)
            })
            .collect();
        for address in abandoned {
            self.free(memory, address)?;
            self.objects.remove(&address);
        }
        Ok(())
    }

    fn activation(
        &mut self,
        context: &mut ServiceContext<'_>,
        class: u64,
        kind: Kind,
        iid: Option<u64>,
        output: u64,
    ) -> ResultValue {
        if !clear_pointer(context.memory, output)? {
            return Ok(E_POINTER);
        }
        if !self.apartments.contains_key(&Self::thread_key(context)) {
            return Ok(E_NOTINITIALIZED);
        }
        if !self.units(class)?.iter().copied().eq(CLASS.encode_utf16()) {
            return Ok(E_CLASSNOTREG);
        }
        if let Some(iid) = iid {
            if iid == 0 {
                return Ok(E_POINTER);
            }
            if !kind.supports(read_guid(context.memory, iid)?) {
                return Ok(E_NOINTERFACE);
            }
        }
        self.new_object(context, kind, output)
    }
}

fn clear_pointer(memory: &mut GuestMemory, pointer: u64) -> Result<bool, ExitReason> {
    if pointer == 0 {
        return Ok(false);
    }
    memory
        .write_u64(pointer, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

fn read_guid(memory: &GuestMemory, pointer: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory
        .read_bytes(pointer, &mut guid)
        .map_err(ExitReason::MemoryFault)?;
    Ok(guid)
}

fn register_handler(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<Mutex<Runtime>>,
    module: &str,
    name: &str,
    handler: Handler,
) {
    let state = Arc::clone(state);
    let runtime = Arc::clone(runtime);
    registry.register_with_status(
        module,
        name,
        ServiceStatus::Partial,
        move |args, cpu: &mut CpuState, memory| {
            let mut context = ServiceContext {
                state: &state,
                teb: cpu.gs_base,
                memory,
            };
            let mut runtime = runtime.lock().expect("WinRT fixture");
            runtime.prune_apartments(&mut context)?;
            handler(&mut runtime, &mut context, args)
        },
    );
}

/// Explicit opt-in fixture services. Strings are length-delimited UTF-16,
/// including embedded NULs, with guest-readable buffers immutable by contract.
/// Objects belong to a tracked single-threaded apartment or the process's
/// tracked multithreaded apartment. Cross-apartment use and marshaling are unsupported.
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let runtime = Arc::new(Mutex::new(Runtime::default()));
    let api = [
        ("RoInitialize", ro_initialize as Handler),
        ("RoUninitialize", ro_uninitialize),
        ("RoGetActivationFactory", ro_get_factory),
        ("RoActivateInstance", ro_activate),
        ("WindowsCreateString", create_string),
        ("WindowsDuplicateString", duplicate_string),
        ("WindowsDeleteString", delete_string),
        ("WindowsGetStringRawBuffer", string_buffer),
        ("WindowsGetStringLen", string_len),
        ("WindowsIsStringEmpty", string_empty),
        ("WindowsCompareStringOrdinal", compare_strings),
    ];
    for (name, handler) in api {
        register_handler(registry, state, &runtime, DLL, name, handler);
        let alias = if name.starts_with("Ro") {
            "api-ms-win-core-winrt-l1-1-0.dll"
        } else {
            "api-ms-win-core-winrt-string-l1-1-0.dll"
        };
        registry.alias(alias, DLL, name);
    }
    let methods = [
        ("QueryInterface", query_interface as Handler),
        ("AddRef", add_ref),
        ("Release", release),
        ("GetIids", get_iids),
        ("GetRuntimeClassName", get_class_name),
        ("GetTrustLevel", get_trust_level),
        ("ActivateInstance", activate_instance),
    ];
    for (name, handler) in methods {
        register_handler(registry, state, &runtime, VTABLE_DLL, name, handler);
    }
    let trampolines = registry.dynamic_trampolines();
    runtime.lock().expect("WinRT fixture").methods = methods.map(|(name, _)| {
        trampolines.expose(
            registry
                .service_index(VTABLE_DLL, name)
                .expect("WinRT method"),
        )
    });
}

fn ro_initialize(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let model = match args.rcx as u32 {
        0 => 2,
        1 => 0,
        _ => return Ok(E_INVALIDARG),
    };
    let key = Runtime::thread_key(context);
    if !runtime.apartments.contains_key(&key) && runtime.apartments.len() >= LIMIT {
        return Ok(E_OUTOFMEMORY);
    }
    let current = runtime.apartments.get(&key).copied();
    let multi_threaded = model == 0;
    let references = current
        .map_or(0, |apartment| apartment.references)
        .checked_add(1)
        .ok_or(INVALID)?;
    let existing_generation = current.map(|apartment| apartment.generation).or_else(|| {
        runtime
            .apartments
            .values()
            .find(|apartment| multi_threaded && apartment.multi_threaded)
            .map(|apartment| apartment.generation)
    });
    let generation = match existing_generation {
        Some(generation) => generation,
        None => runtime.next_generation.checked_add(1).ok_or(INVALID)?,
    };
    let hr = com::co_initialize_ex(context, 0, model)?;
    if hr >= 0 {
        // A successful initialization either joins the existing apartment or
        // opens a new identity which cannot revive earlier interfaces.
        runtime.next_generation = runtime.next_generation.max(generation);
        runtime.apartments.insert(
            key,
            Apartment {
                generation,
                multi_threaded,
                references,
            },
        );
    }
    Ok(hr as u32 as u64)
}

fn ro_uninitialize(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    _: &Win64Args,
) -> ResultValue {
    let key = Runtime::thread_key(context);
    if let Some(apartment) = runtime.apartments.get_mut(&key) {
        com::co_uninitialize(context)?;
        apartment.references -= 1;
        if apartment.references == 0 {
            runtime.apartments.remove(&key);
            runtime.retire_objects(context.memory)?;
        }
    }
    Ok(0)
}

fn ro_get_factory(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    runtime.activation(context, args.rcx, Kind::Factory, Some(args.rdx), args.r8)
}

fn ro_activate(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    runtime.activation(context, args.rcx, Kind::Instance, None, args.rdx)
}

fn create_string(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let count = args.rdx as u32 as usize;
    if args.r8 == 0 {
        return Ok(E_INVALIDARG);
    }
    context
        .memory
        .check_write(args.r8, 8)
        .map_err(ExitReason::MemoryFault)?;
    if count != 0 && args.rcx == 0 {
        clear_pointer(context.memory, args.r8)?;
        return Ok(E_POINTER);
    }
    if count > MAX_STRING_UNITS {
        clear_pointer(context.memory, args.r8)?;
        return Ok(E_OUTOFMEMORY);
    }
    let mut bytes = vec![0; count * 2];
    if count != 0 {
        context
            .memory
            .read_bytes(args.rcx, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    let handle = runtime.create_string(context.memory, units)?;
    context
        .memory
        .write_u64(args.r8, handle)
        .map_err(ExitReason::MemoryFault)?;
    Ok(if count != 0 && handle == 0 {
        E_OUTOFMEMORY
    } else {
        0
    })
}

fn duplicate_string(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    if !clear_pointer(context.memory, args.rdx)? {
        return Ok(E_INVALIDARG);
    }
    if args.rcx != 0 {
        let entry = runtime.strings.get_mut(&args.rcx).ok_or(INVALID)?;
        let references = entry.references.checked_add(1).ok_or(INVALID)?;
        context
            .memory
            .write_u64(args.rdx, args.rcx)
            .map_err(ExitReason::MemoryFault)?;
        entry.references = references;
    }
    Ok(0)
}

fn delete_string(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    if args.rcx != 0 {
        let entry = runtime.strings.get_mut(&args.rcx).ok_or(INVALID)?;
        if entry.references == 1 {
            let buffer = entry.buffer;
            runtime.free(context.memory, buffer)?;
            runtime.strings.remove(&args.rcx);
        } else {
            entry.references -= 1;
        }
    }
    Ok(0)
}

fn string_buffer(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let len = runtime.units(args.rcx)?.len() as u32;
    if args.rdx != 0 {
        context
            .memory
            .check_write(args.rdx, 4)
            .map_err(ExitReason::MemoryFault)?;
    }
    let buffer = runtime.raw_buffer(context.memory, args.rcx)?;
    if args.rdx != 0 {
        context
            .memory
            .write_u32(args.rdx, len)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(buffer)
}

fn string_len(runtime: &mut Runtime, _: &mut ServiceContext<'_>, args: &Win64Args) -> ResultValue {
    Ok(runtime.units(args.rcx)?.len() as u64)
}

fn string_empty(
    runtime: &mut Runtime,
    _: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    Ok(u64::from(runtime.units(args.rcx)?.is_empty()))
}

fn compare_strings(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    if args.r8 == 0 {
        return Ok(E_INVALIDARG);
    }
    let result = match runtime.units(args.rcx)?.cmp(runtime.units(args.rdx)?) {
        std::cmp::Ordering::Less => -1i32,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    context
        .memory
        .write_u32(args.r8, result as u32)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn query_interface(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    if !clear_pointer(context.memory, args.r8)? || args.rdx == 0 {
        return Ok(E_POINTER);
    }
    let iid = read_guid(context.memory, args.rdx)?;
    let object = runtime.object(context, args.rcx)?;
    if !object.kind.supports(iid) {
        return Ok(E_NOINTERFACE);
    }
    let references = object.references.checked_add(1).ok_or(INVALID)?;
    context
        .memory
        .write_u64(args.r8, args.rcx)
        .map_err(ExitReason::MemoryFault)?;
    object.references = references;
    Ok(0)
}

fn add_ref(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let object = runtime.object(context, args.rcx)?;
    object.references = object.references.checked_add(1).ok_or(INVALID)?;
    Ok(u64::from(object.references))
}

fn release(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let object = runtime.object(context, args.rcx)?;
    let remaining = object.references - 1;
    if remaining == 0 {
        runtime.free(context.memory, args.rcx)?;
        runtime.objects.remove(&args.rcx);
    } else {
        object.references = remaining;
    }
    Ok(u64::from(remaining))
}

fn get_iids(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    let kind = runtime.object(context, args.rcx)?.kind;
    if args.rdx == 0 || args.r8 == 0 {
        return Ok(E_POINTER);
    }
    context
        .memory
        .check_write(args.rdx, 4)
        .map_err(ExitReason::MemoryFault)?;
    context
        .memory
        .check_write(args.r8, 8)
        .map_err(ExitReason::MemoryFault)?;
    if args.rdx < args.r8 + 8 && args.r8 < args.rdx + 4 {
        return Ok(E_INVALIDARG);
    }
    context
        .memory
        .write_u32(args.rdx, 0)
        .map_err(ExitReason::MemoryFault)?;
    context
        .memory
        .write_u64(args.r8, 0)
        .map_err(ExitReason::MemoryFault)?;
    if kind == Kind::Factory {
        let pointer = com::co_task_mem_alloc(context, 16)?;
        if pointer == 0 {
            return Ok(E_OUTOFMEMORY);
        }
        context
            .memory
            .write_bytes(pointer, &IID_FACTORY)
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_u32(args.rdx, 1)
            .map_err(ExitReason::MemoryFault)?;
        context
            .memory
            .write_u64(args.r8, pointer)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

fn get_class_name(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    runtime.object(context, args.rcx)?;
    if !clear_pointer(context.memory, args.rdx)? {
        return Ok(E_POINTER);
    }
    let handle = runtime.create_string(context.memory, CLASS.encode_utf16().collect())?;
    if handle == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    context
        .memory
        .write_u64(args.rdx, handle)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn get_trust_level(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    runtime.object(context, args.rcx)?;
    if args.rdx == 0 {
        return Ok(E_POINTER);
    }
    context
        .memory
        .write_u32(args.rdx, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn activate_instance(
    runtime: &mut Runtime,
    context: &mut ServiceContext<'_>,
    args: &Win64Args,
) -> ResultValue {
    if !clear_pointer(context.memory, args.rdx)? {
        return Ok(E_POINTER);
    }
    if runtime.object(context, args.rcx)?.kind != Kind::Factory {
        return Err(INVALID);
    }
    runtime.new_object(context, Kind::Instance, args.rdx)
}
