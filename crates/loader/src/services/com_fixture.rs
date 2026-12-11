// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicitly registered synthetic COM classes and experimental activation
//! services. Each class has its own interface set and a guest-backed vtable.

mod automation;
#[cfg(feature = "native-xsd")]
mod document_fixture;
#[cfg(feature = "native-xsd")]
mod public_msxml;
#[cfg(feature = "native-xsd")]
mod schema_dispatch;
#[cfg(feature = "native-xsd")]
mod schema_fixture;
mod winrt;
#[cfg(feature = "native-xsd")]
pub use document_fixture::{DOCUMENT_CLASS_ID, IID_DOCUMENT_FIXTURE, register_document_fixture};
#[cfg(feature = "native-xsd")]
pub(super) use public_msxml::register_public as register_public_msxml;
#[cfg(feature = "native-xsd")]
pub use schema_dispatch::{
    IID_DISPATCH, SCHEMA_DISPATCH_CLASS_ID, register_schema_dispatch_fixture,
};
#[cfg(feature = "native-xsd")]
pub use schema_fixture::{IID_SCHEMA_FIXTURE, SCHEMA_CLASS_ID, register_schema_fixture};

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
    #[cfg(feature = "native-xsd")]
    Schema,
    #[cfg(feature = "native-xsd")]
    SchemaDispatch,
    #[cfg(feature = "native-xsd")]
    Document,
    #[cfg(feature = "native-xsd")]
    PublicSchema,
    #[cfg(feature = "native-xsd")]
    PublicDocument,
    #[cfg(feature = "native-xsd")]
    PublicLxElement,
    #[cfg(feature = "native-xsd")]
    PublicLxAttribute,
    #[cfg(feature = "native-xsd")]
    PublicLxText,
    #[cfg(feature = "native-xsd")]
    PublicLxList,
    #[cfg(feature = "native-xsd")]
    PublicLxMap,
}
struct Object {
    kind: Kind,
    class: Class,
    references: u32,
    apartment: ApartmentIdentity,
    #[cfg(feature = "native-xsd")]
    schema: Option<crate::xml_schema::SchemaCache>,
    #[cfg(feature = "native-xsd")]
    document: Option<crate::xml_schema::XmlDocument>,
    #[cfg(feature = "native-xsd")]
    public_document: Option<public_msxml::DocumentOptions>,
    #[cfg(feature = "native-xsd")]
    lx_view: Option<public_msxml::LxView>,
}
#[derive(Default)]
pub(super) struct Fixture {
    methods: Option<[u64; 6]>,
    #[cfg(feature = "native-xsd")]
    schema_methods: Option<[u64; 4]>,
    #[cfg(feature = "native-xsd")]
    schema_dispatch_methods: Option<[u64; 4]>,
    #[cfg(feature = "native-xsd")]
    document_methods: Option<[u64; 4]>,
    #[cfg(feature = "native-xsd")]
    public_schema_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    public_document_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    lx_element_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    lx_attribute_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    lx_text_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    lx_list_methods: Option<Vec<u64>>,
    #[cfg(feature = "native-xsd")]
    lx_map_methods: Option<Vec<u64>>,
    classes: BTreeMap<[u8; 16], Class>,
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    server_locks: u32,
    registrations: BTreeMap<u32, ClassRegistration>,
    next_registration: u32,
}

// Public COM class lifecycle, explicitly restricted to original fixture
// factories. No SCM or arbitrary guest vtable invocation is provided.
const E_INVALIDARG: i32 = super::com::E_INVALIDARG;
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
const CO_E_OBJISREG: i32 = 0x8004_01fcu32 as i32;
const CO_E_OBJNOTREG: i32 = 0x8004_01fbu32 as i32;
const REGCLS_MULTIPLEUSE: u32 = 1;
const REGCLS_SUSPENDED: u32 = 4;
const CLASS_CONTEXTS: u32 = 5;
// Separate original identities: lookup cannot fall through to an always-on
// fixture class when a guest registration is suspended or revoked.
pub const REGISTERED_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 3,
];
pub const REGISTERED_VALUE_CLASS_ID: [u8; 16] = [
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41, 0xa0, 0x58, 0x63, 0x6f, 0x6d, 0, 0, 4,
];

#[derive(Clone, Copy)]
struct ClassRegistration {
    clsid: [u8; 16],
    factory: u64,
    class: Class,
    apartment: ApartmentIdentity,
    contexts: u32,
    enabled: bool,
}

fn registered_kind(clsid: &[u8; 16]) -> Option<Class> {
    if *clsid == REGISTERED_CLASS_ID {
        Some(Class::Unknown)
    } else if *clsid == REGISTERED_VALUE_CLASS_ID {
        Some(Class::Value)
    } else {
        None
    }
}

impl Fixture {
    fn registered_class(
        &self,
        clsid: &[u8; 16],
        apartment: ApartmentIdentity,
        contexts: u32,
    ) -> Option<ClassRegistration> {
        if contexts & 0x10 != 0 {
            return None;
        }
        self.registrations
            .values()
            .find(|r| {
                r.clsid == *clsid
                    && r.enabled
                    && r.apartment == apartment
                    && r.contexts & contexts != 0
            })
            .copied()
    }
}

fn register_class(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    clsid: u64,
    factory: u64,
    contexts: u32,
    flags: u32,
    cookie: u64,
) -> Result<i32, ExitReason> {
    if cookie == 0 {
        return Ok(E_POINTER);
    }
    memory.check_write(cookie, 4).map_err(fault)?;
    memory.write_u32(cookie, 0).map_err(fault)?;
    if clsid == 0 || factory == 0 {
        return Ok(E_INVALIDARG);
    }
    let Some(apartment) = caller_identity(state, memory, teb)? else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    let id = read_guid(memory, clsid)?;
    let Some(class) = registered_kind(&id) else {
        return Ok(E_NOTIMPL);
    };
    if contexts == 0
        || contexts & !CLASS_CONTEXTS != 0
        || (flags != REGCLS_MULTIPLEUSE && flags != REGCLS_MULTIPLEUSE | REGCLS_SUSPENDED)
    {
        return Ok(E_NOTIMPL);
    }
    let mut f = state.com_fixture.lock().expect("COM fixture");
    if f.registrations.values().any(|r| r.clsid == id) {
        return Ok(CO_E_OBJISREG);
    }
    if f.registrations.len() >= LIMIT {
        return Ok(E_OUTOFMEMORY);
    }
    let Some(obj) = f.objects.get(&factory) else {
        return Ok(E_NOTIMPL);
    };
    if obj.kind != Kind::Factory || obj.class != class {
        return Ok(E_INVALIDARG);
    }
    if obj.apartment != apartment {
        return Ok(RPC_E_WRONG_THREAD as u32 as i32);
    }
    let Some(refs) = obj.references.checked_add(1) else {
        return Ok(E_OUTOFMEMORY);
    };
    let Some(next) = f.next_registration.checked_add(1) else {
        return Ok(E_OUTOFMEMORY);
    };
    // REGCLS_MULTIPLEUSE + LOCAL_SERVER also exposes INPROC_SERVER.
    let contexts = if contexts & 4 != 0 {
        contexts | 1
    } else {
        contexts
    };
    memory.write_u32(cookie, next).map_err(fault)?;
    f.objects
        .get_mut(&factory)
        .expect("validated factory")
        .references = refs;
    f.next_registration = next;
    f.registrations.insert(
        next,
        ClassRegistration {
            clsid: id,
            factory,
            class,
            apartment,
            contexts,
            enabled: flags & REGCLS_SUSPENDED == 0,
        },
    );
    Ok(0)
}

fn revoke_class(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    cookie: u32,
) -> Result<i32, ExitReason> {
    let Some(apartment) = caller_identity(state, memory, teb)? else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    let mut f = state.com_fixture.lock().expect("COM fixture");
    let Some(r) = f.registrations.get(&cookie).copied() else {
        return Ok(CO_E_OBJNOTREG);
    };
    if r.apartment != apartment {
        return Ok(RPC_E_WRONG_THREAD as u32 as i32);
    }
    let remaining = f
        .objects
        .get(&r.factory)
        .ok_or(UNSUPPORTED)?
        .references
        .checked_sub(1)
        .ok_or(UNSUPPORTED)?;
    if remaining == 0 {
        f.destroy(memory, r.factory)?;
    } else {
        f.objects
            .get_mut(&r.factory)
            .expect("registered factory")
            .references = remaining;
    }
    f.registrations.remove(&cookie);
    Ok(0)
}

fn set_class_visibility(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    enabled: bool,
) -> Result<i32, ExitReason> {
    if caller_identity(state, memory, teb)?.is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    let mut f = state.com_fixture.lock().expect("COM fixture");
    for registration in f.registrations.values_mut() {
        registration.enabled = enabled;
    }
    Ok(0)
}

fn register_class_lifecycle(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // Only register these APIs in the explicitly enabled original fixture runtime.
    for module in ["ole32.dll", "combase.dll"] {
        for name in [
            "CoRegisterClassObject",
            "CoRevokeClassObject",
            "CoSuspendClassObjects",
            "CoResumeClassObjects",
        ] {
            if registry.has_binding(module, name) {
                continue;
            }
            let state = Arc::clone(state);
            registry.register_with_status(
                module,
                name,
                ServiceStatus::Partial,
                move |args, cpu, memory| {
                    let hr = match name {
                        "CoRegisterClassObject" => {
                            let cookie = args.get(4, memory).map_err(fault)?;
                            register_class(
                                &state,
                                memory,
                                cpu.gs_base,
                                args.rcx,
                                args.rdx,
                                args.r8 as u32,
                                args.r9 as u32,
                                cookie,
                            )
                        }
                        "CoRevokeClassObject" => {
                            revoke_class(&state, memory, cpu.gs_base, args.rcx as u32)
                        }
                        "CoSuspendClassObjects" => {
                            set_class_visibility(&state, memory, cpu.gs_base, false)
                        }
                        "CoResumeClassObjects" => {
                            set_class_visibility(&state, memory, cpu.gs_base, true)
                        }
                        _ => unreachable!(),
                    }?;
                    Ok(hr as u32 as u64)
                },
            );
        }
    }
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
        || {
            #[cfg(feature = "native-xsd")]
            {
                kind == Kind::Object
                    && ((class == Class::Schema && *iid == IID_SCHEMA_FIXTURE)
                        || (class == Class::SchemaDispatch && *iid == IID_DISPATCH)
                        || (class == Class::Document && *iid == IID_DOCUMENT_FIXTURE)
                        || public_msxml::supports_public(class, iid))
            }
            #[cfg(not(feature = "native-xsd"))]
            {
                false
            }
        }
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
        #[cfg(feature = "native-xsd")]
        let schema_methods: Option<Vec<u64>> = match (kind, class) {
            (Kind::Object, Class::Schema) => Some(self.schema_methods.ok_or(UNSUPPORTED)?.to_vec()),
            (Kind::Object, Class::SchemaDispatch) => {
                Some(self.schema_dispatch_methods.ok_or(UNSUPPORTED)?.to_vec())
            }
            (Kind::Object, Class::Document) => {
                Some(self.document_methods.ok_or(UNSUPPORTED)?.to_vec())
            }
            (Kind::Object, Class::PublicSchema) => {
                Some(self.public_schema_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicDocument) => {
                Some(self.public_document_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicLxElement) => {
                Some(self.lx_element_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicLxAttribute) => {
                Some(self.lx_attribute_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicLxText) => {
                Some(self.lx_text_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicLxList) => {
                Some(self.lx_list_methods.clone().ok_or(UNSUPPORTED)?)
            }
            (Kind::Object, Class::PublicLxMap) => {
                Some(self.lx_map_methods.clone().ok_or(UNSUPPORTED)?)
            }
            _ => None,
        };
        #[cfg(feature = "native-xsd")]
        let allocation_size = schema_methods
            .as_ref()
            .map_or(48, |methods| 32 + 8 * methods.len() as u64);
        #[cfg(not(feature = "native-xsd"))]
        let allocation_size = 48;
        let address = match memory.map_heap_allocation(heap, allocation_size as usize) {
            Ok(address) => address,
            Err(_) => return Ok(0),
        };
        let mut data = vec![0u8; allocation_size as usize];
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
            #[cfg(feature = "native-xsd")]
            (
                Kind::Object,
                Class::Schema
                | Class::SchemaDispatch
                | Class::Document
                | Class::PublicSchema
                | Class::PublicDocument
                | Class::PublicLxElement
                | Class::PublicLxAttribute
                | Class::PublicLxText
                | Class::PublicLxList
                | Class::PublicLxMap,
            ) => {
                for (i, method) in schema_methods
                    .expect("schema methods preflighted")
                    .iter()
                    .enumerate()
                {
                    data[32 + i * 8..40 + i * 8].copy_from_slice(&method.to_le_bytes());
                }
            }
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
                #[cfg(feature = "native-xsd")]
                schema: if kind == Kind::Object
                    && matches!(
                        class,
                        Class::Schema | Class::SchemaDispatch | Class::PublicSchema
                    ) {
                    Some(crate::xml_schema::SchemaCache::default())
                } else {
                    None
                },
                #[cfg(feature = "native-xsd")]
                document: None,
                #[cfg(feature = "native-xsd")]
                public_document: (kind == Kind::Object && class == Class::PublicDocument)
                    .then(public_msxml::DocumentOptions::default),
                #[cfg(feature = "native-xsd")]
                lx_view: None,
            },
        );
        Ok(address)
    }

    fn destroy(&mut self, memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
        let heap = self.heap.ok_or(UNSUPPORTED)?;
        if !memory.release_heap_allocation(heap, address) {
            return Err(UNSUPPORTED);
        }
        let removed = self.objects.remove(&address);
        #[cfg(feature = "native-xsd")]
        if let Some(owner) = removed
            .as_ref()
            .and_then(|o| o.lx_view.as_ref())
            .map(|v| v.owner())
        {
            public_msxml::lx_release_owner(self, memory, owner)?;
        }
        #[cfg(feature = "native-xsd")]
        if let Some(cache) = removed
            .and_then(|o| o.public_document)
            .and_then(|d| d.cache)
        {
            public_msxml::drop_cache_ref(self, memory, cache)?;
        }
        #[cfg(not(feature = "native-xsd"))]
        let _ = removed;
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
    fixture
        .registrations
        .retain(|_, r| active.contains(&r.apartment));
    let retired: Vec<u64> = fixture
        .objects
        .iter()
        .filter(|(_, object)| !active.contains(&object.apartment))
        .map(|(&address, _)| address)
        .collect();
    for address in retired {
        if fixture.objects.contains_key(&address) {
            fixture.destroy(memory, address)?;
        }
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
    let registered = registered_kind(request.clsid).is_some();
    let class = if registered {
        let Some(r) =
            fixture.registered_class(request.clsid, request.apartment, request.class_context)
        else {
            return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
        };
        r.class
    } else {
        let Some(&class) = fixture.classes.get(request.clsid) else {
            return Ok(None);
        };
        if request.class_context & 1 == 0 {
            return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
        }
        class
    };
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
    if registered && request.factory {
        let r = fixture
            .registered_class(request.clsid, request.apartment, request.class_context)
            .ok_or(UNSUPPORTED)?;
        memory.check_write(request.output, 8).map_err(fault)?;
        let obj = fixture.objects.get_mut(&r.factory).ok_or(UNSUPPORTED)?;
        let refs = obj.references.checked_add(1).ok_or(UNSUPPORTED)?;
        memory.write_u64(request.output, r.factory).map_err(fault)?;
        obj.references = refs;
        return Ok(Some(0));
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
    let registered = registered_kind(request.clsid).is_some();
    let class = if registered {
        let Some(r) =
            fixture.registered_class(request.clsid, request.apartment, request.class_context)
        else {
            return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
        };
        r.class
    } else {
        let Some(&class) = fixture.classes.get(request.clsid) else {
            return Ok(None);
        };
        if request.class_context & 1 == 0 {
            return Ok(Some(super::com::REGDB_E_CLASSNOTREG));
        }
        class
    };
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
            retire_inactive(&state_query, memory)?;
            // This fixture's QueryInterface contract requires an explicit
            // apartment membership on the calling worker. Other fixture
            // methods continue to use the process's implicit MTA identity.
            let apartment = state_query
                .com()
                .membership(cpu.gs_base)
                .map(|(identity, _)| identity);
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
    register_class_lifecycle(registry, state);
}

// Only the original, explicitly enabled COM fixture is used for the runtime
// provider acceptance test. No commercial class is mapped to this object.
#[cfg(test)]
pub(super) fn runtime_test_acquire(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    clsid: [u8; 16],
    iid: [u8; 16],
) -> Result<Option<u64>, ExitReason> {
    retire_inactive(state, memory)?;
    let Some(apartment) = state.com().identity(teb) else {
        return Ok(None);
    };
    let mut fixture = state.com_fixture.lock().expect("COM fixture");
    let Some(&class) = fixture.classes.get(&clsid) else {
        return Ok(None);
    };
    if !supports(Kind::Object, class, &iid) {
        return Ok(None);
    }
    let address = fixture.allocate(memory, Kind::Object, class, apartment)?;
    Ok((address != 0).then_some(address))
}
#[cfg(test)]
pub(super) fn runtime_test_live(state: &ServicesState) -> usize {
    state.com_fixture.lock().expect("COM fixture").objects.len()
}

#[cfg(test)]
mod phoenix_xviii_guest_class_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::runtime::ServiceContext;
    use crate::services::MockClock;

    fn setup() -> (Arc<ServicesState>, GuestMemory, ImportRegistry, u64) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        register_class_lifecycle(&mut registry, &state);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_initialize_ex(&mut ctx, 0, 2), Ok(0));
        let apartment = state.com().identity(1).unwrap();
        let factory = state
            .com_fixture
            .lock()
            .unwrap()
            .allocate(ctx.memory, Kind::Factory, Class::Unknown, apartment)
            .unwrap();
        assert_ne!(factory, 0);
        ctx.memory
            .write_bytes(0x10000, &REGISTERED_CLASS_ID)
            .unwrap();
        ctx.memory.write_bytes(0x10020, &IID_FACTORY).unwrap();
        (state, memory, registry, factory)
    }

    fn lookup(state: &Arc<ServicesState>, memory: &mut GuestMemory, teb: u64) -> i32 {
        let mut ctx = ServiceContext { state, teb, memory };
        super::super::com::co_get_class_object(&mut ctx, 0x10000, 4, 0, 0x10020, 0x10040).unwrap()
    }

    #[test]
    fn registration_owns_reference_and_visibility() {
        let (state, mut memory, registry, factory) = setup();
        for module in ["ole32.dll", "combase.dll"] {
            for name in [
                "CoRegisterClassObject",
                "CoRevokeClassObject",
                "CoSuspendClassObjects",
                "CoResumeClassObjects",
            ] {
                assert!(registry.has_binding(module, name));
            }
        }
        assert_eq!(
            lookup(&state, &mut memory, 1),
            super::super::com::REGDB_E_CLASSNOTREG
        );
        assert_eq!(
            register_class(&state, &mut memory, 1, 0x10000, factory, 4, 5, 0x10060),
            Ok(0)
        );
        let cookie = memory.read_u32(0x10060).unwrap();
        assert_ne!(cookie, 0);
        assert_eq!(
            state.com_fixture.lock().unwrap().objects[&factory].references,
            2
        );
        assert_eq!(
            lookup(&state, &mut memory, 1),
            super::super::com::REGDB_E_CLASSNOTREG
        );
        assert_eq!(set_class_visibility(&state, &mut memory, 1, true), Ok(0));
        assert_eq!(lookup(&state, &mut memory, 1), 0);
        assert_eq!(memory.read_u64(0x10040), Ok(factory));
        assert_eq!(
            state.com_fixture.lock().unwrap().objects[&factory].references,
            3
        );
        assert_eq!(set_class_visibility(&state, &mut memory, 1, false), Ok(0));
        assert_eq!(
            lookup(&state, &mut memory, 1),
            super::super::com::REGDB_E_CLASSNOTREG
        );
        assert_eq!(revoke_class(&state, &mut memory, 1, cookie), Ok(0));
        assert_eq!(
            state.com_fixture.lock().unwrap().objects[&factory].references,
            2
        );
        assert_eq!(
            revoke_class(&state, &mut memory, 1, cookie),
            Ok(CO_E_OBJNOTREG)
        );
    }

    #[test]
    fn registered_factory_creates_real_owned_guest_object() {
        let (state, mut memory, _registry, factory) = setup();
        assert_eq!(
            register_class(&state, &mut memory, 1, 0x10000, factory, 4, 1, 0x10060),
            Ok(0)
        );
        memory.write_bytes(0x10020, &IID_UNKNOWN).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 1,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_create_instance(&mut ctx, 0x10000, 0, 1, 0x10020, 0x10040),
            Ok(0)
        );
        let object = ctx.memory.read_u64(0x10040).unwrap();
        assert_ne!(object, factory);
        assert_ne!(object, 0);
        let table = ctx.memory.read_u64(object).unwrap();
        for i in 0..3 {
            let method = ctx.memory.read_u64(table + i * 8).unwrap();
            assert_ne!(method, 0);
        }
        assert_eq!(
            state.com_fixture.lock().unwrap().objects[&object].references,
            1
        );
        super::super::com::co_uninitialize(&mut ctx).unwrap();
        let f = state.com_fixture.lock().unwrap();
        assert!(f.registrations.is_empty());
        assert!(f.objects.is_empty());
    }

    #[test]
    fn unknown_class_and_wrong_apartment_remain_unavailable() {
        let (state, mut memory, _registry, factory) = setup();
        memory.write_bytes(0x10000, &[0x83; 16]).unwrap();
        assert_eq!(
            register_class(&state, &mut memory, 1, 0x10000, factory, 4, 1, 0x10060),
            Ok(E_NOTIMPL)
        );
        assert_eq!(memory.read_u32(0x10060), Ok(0));
        memory.write_bytes(0x10000, &REGISTERED_CLASS_ID).unwrap();
        assert!(register_class(&state, &mut memory, 1, 0x10000, factory, 4, 1, 0x11000).is_err());
        assert_eq!(
            state.com_fixture.lock().unwrap().objects[&factory].references,
            1
        );
        assert_eq!(
            register_class(&state, &mut memory, 1, 0x10000, factory, 4, 1, 0x10060),
            Ok(0)
        );
        let cookie = memory.read_u32(0x10060).unwrap();
        let mut ctx = ServiceContext {
            state: &state,
            teb: 2,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_initialize_ex(&mut ctx, 0, 2), Ok(0));
        assert_eq!(
            lookup(&state, &mut memory, 2),
            super::super::com::REGDB_E_CLASSNOTREG
        );
        assert_eq!(
            revoke_class(&state, &mut memory, 2, cookie),
            Ok(RPC_E_WRONG_THREAD as u32 as i32)
        );
        assert_eq!(lookup(&state, &mut memory, 1), 0);
    }
}
