// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local COM apartments, in-proc marshaling and host-backed COM objects.
//!
//! This is a bounded implementation of the documented in-process cases. It
//! does not implement COM/RPC wire marshaling, cross-process activation or
//! proxy/stub generation; those requests fail explicitly.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;
use std::sync::Arc;

const MODULE: &str = "xenora_com_objects.dll";
const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const CO_E_NOTINITIALIZED: i32 = 0x8004_01f0u32 as i32;
const CO_E_NOT_SUPPORTED: i32 = 0x8000_4021u32 as i32;
const STG_E_INVALIDFUNCTION: i32 = 0x8003_0001u32 as i32;
const STG_E_INVALIDPOINTER: i32 = 0x8003_0009u32 as i32;
const RPC_S_CALLPENDING: i32 = 0x8001_0115u32 as i32;
const RPC_E_NO_SYNC: i32 = 0x8001_0102u32 as i32;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = u32::MAX;
const MSHCTX_INPROC: u32 = 3;
const MSHLFLAGS_NORMAL: u32 = 0;
const MARSHAL_MAGIC: &[u8; 8] = b"XENOMAGI";
const MARSHAL_LEN: usize = 8 + 8 + 16;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let mut out = [0; 16];
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    out[0] = a[0];
    out[1] = a[1];
    out[2] = a[2];
    out[3] = a[3];
    out[4] = b[0];
    out[5] = b[1];
    out[6] = c[0];
    out[7] = c[1];
    let mut i = 0;
    while i < 8 {
        out[8 + i] = d4[i];
        i += 1;
    }
    out
}
const IID_UNKNOWN: [u8; 16] = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_STREAM: [u8; 16] = guid(0x0c, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_AGILE_OBJECT: [u8; 16] = guid(
    0x94ea2b94,
    0xe9cc,
    0x49e0,
    [0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90],
);
const IID_AGILE_REFERENCE: [u8; 16] = guid(
    0xc03f6a43,
    0x65a4,
    0x9818,
    [0x98, 0x7e, 0xe0, 0xb8, 0x10, 0xd2, 0xa6, 0xf2],
);
const IID_MARSHAL: [u8; 16] = guid(0x03, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub(super) const IID_ACTIVATION_FACTORY: [u8; 16] =
    guid(0x35, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub(super) const IID_RESTRICTED_ERROR_INFO: [u8; 16] = guid(
    0x82ba7092,
    0x4c88,
    0x427d,
    [0xa7, 0xbc, 0x16, 0xdd, 0x93, 0xfe, 0xb6, 0x7e],
);
pub(super) const IID_BUFFER: [u8; 16] = guid(
    0x905a0fe1,
    0xbc53,
    0x11df,
    [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
);
pub(super) const IID_BUFFER_FACTORY: [u8; 16] = guid(
    0x905a0fe0,
    0xbc53,
    0x11df,
    [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
);
pub(super) const IID_INSPECTABLE: [u8; 16] = guid(
    0xaf86e2e0,
    0xb12d,
    0x4c6a,
    [0x9c, 0x5a, 0xd7, 0xaa, 0x65, 0x10, 0x1e, 0x90],
);

#[derive(Clone)]
pub(super) enum Data {
    Stream {
        base: u64,
        capacity: usize,
        size: u64,
        position: u64,
        release_memory: bool,
    },
    FreeThreadedMarshaler {
        _outer: u64,
    },
    AgileReference {
        target: u64,
        iid: [u8; 16],
    },
    RestrictedError(RestrictedErrorData),
    ActivationFactory,
    Buffer {
        base: u64,
        length: u32,
        capacity: u32,
    },
    BufferFactory,
    BufferMarshaler,
}
#[derive(Clone)]
pub(super) struct RestrictedErrorData {
    pub error: i32,
    pub description: Vec<u16>,
    pub capability_sid: Vec<u16>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Stream,
    FreeThreadedMarshaler,
    AgileReference,
    RestrictedError,
    ActivationFactory,
    Buffer,
    BufferFactory,
    BufferMarshaler,
}
struct Object {
    kind: Kind,
    references: u32,
    data: Data,
}

#[derive(Default)]
pub(crate) struct ComExt {
    methods: Option<BTreeMap<&'static str, u64>>,
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    mta_cookies: BTreeMap<u64, u32>,
    next_cookie: u64,
    mta_users: u32,
}

fn ext(state: &ServicesState) -> std::sync::MutexGuard<'_, ComExt> {
    state.com_ext.lock().expect("COM extension state")
}

fn supported(kind: Kind, iid: &[u8; 16]) -> bool {
    *iid == IID_UNKNOWN
        || match kind {
            Kind::Stream => *iid == IID_STREAM,
            Kind::FreeThreadedMarshaler => *iid == IID_MARSHAL,
            Kind::AgileReference => *iid == IID_AGILE_REFERENCE || *iid == IID_AGILE_OBJECT,
            Kind::RestrictedError => *iid == IID_RESTRICTED_ERROR_INFO,
            Kind::ActivationFactory => {
                *iid == IID_ACTIVATION_FACTORY
                    || *iid == IID_INSPECTABLE
                    || *iid == IID_AGILE_OBJECT
            }
            Kind::Buffer => {
                *iid == IID_BUFFER || *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferFactory => {
                *iid == IID_BUFFER_FACTORY || *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferMarshaler => *iid == IID_MARSHAL,
        }
}

fn read_guid(memory: &GuestMemory, address: u64) -> Result<[u8; 16], ExitReason> {
    let mut guid = [0; 16];
    memory.read_bytes(address, &mut guid).map_err(fault)?;
    Ok(guid)
}

pub(super) fn allocate_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    kind: Kind,
    data: Data,
) -> Outcome<u64> {
    let mut ext = ext(state);
    let Some(methods) = ext.methods.clone() else {
        return Ok(0);
    };
    let heap = match ext.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let Some(heap) = memory.create_private_heap(0) else {
                return Ok(0);
            };
            ext.heap = Some(heap);
            heap
        }
    };
    let slots = match kind {
        Kind::Stream => 14,
        Kind::AgileReference | Kind::RestrictedError => 4,
        Kind::ActivationFactory | Kind::BufferFactory => 7,
        Kind::Buffer | Kind::BufferMarshaler => 9,
        Kind::FreeThreadedMarshaler => 3,
    };
    let bytes = 8 + slots * 8;
    let Ok(address) = memory.map_heap_allocation(heap, bytes) else {
        return Ok(0);
    };
    let mut image = vec![0u8; bytes];
    image[..8].copy_from_slice(&(address + 8).to_le_bytes());
    let method = |name: &str| *methods.get(name).unwrap_or(&0);
    let entries: Vec<u64> = match kind {
        Kind::Stream => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("StreamRead"),
            method("StreamWrite"),
            method("StreamSeek"),
            method("StreamSetSize"),
            method("Unsupported"),
            method("StreamCommit"),
            method("StreamRevert"),
            method("Unsupported"),
            method("Unsupported"),
            method("StreamStat"),
            method("Unsupported"),
        ],
        Kind::AgileReference => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("AgileResolve"),
        ],
        Kind::RestrictedError => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("RestrictedGetErrorDetails"),
        ],
        Kind::ActivationFactory => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("FactoryRuntimeClassName"),
            method("BufferTrustLevel"),
            method("FactoryActivateInstance"),
        ],
        Kind::BufferFactory => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("FactoryRuntimeClassName"),
            method("BufferTrustLevel"),
            method("BufferFactoryCreate"),
        ],
        Kind::Buffer => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("BufferRuntimeClassName"),
            method("BufferTrustLevel"),
            method("BufferGetCapacity"),
            method("BufferGetLength"),
            method("BufferPutLength"),
        ],
        Kind::BufferMarshaler => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
        ],
        Kind::FreeThreadedMarshaler => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
        ],
    };
    for (index, entry) in entries.iter().enumerate() {
        image[8 + index * 8..16 + index * 8].copy_from_slice(&entry.to_le_bytes());
    }
    if let Err(error) = memory.write_bytes(address, &image) {
        memory.release_heap_allocation(heap, address);
        return Err(fault(error));
    }
    ext.objects.insert(
        address,
        Object {
            kind,
            references: 1,
            data,
        },
    );
    Ok(address)
}

fn object_mut(ext: &mut ComExt, address: u64) -> Result<&mut Object, ExitReason> {
    ext.objects
        .get_mut(&address)
        .ok_or(ExitReason::IllegalInstruction(0xfe))
}

fn release_object(state: &ServicesState, memory: &mut GuestMemory, address: u64) -> Outcome<u32> {
    let mut ext = ext(state);
    let object = object_mut(&mut ext, address)?;
    object.references = object.references.saturating_sub(1);
    let remaining = object.references;
    if remaining == 0 {
        let object = ext.objects.remove(&address).expect("object still present");
        let agile_target = match &object.data {
            Data::AgileReference { target, .. } => Some(*target),
            _ => None,
        };
        if let Data::Stream {
            base,
            release_memory: true,
            ..
        } = &object.data
        {
            memory.release_heap_allocation(PROCESS_HEAP, *base);
        }
        if let Data::Buffer { base, .. } = object.data {
            if base != 0 {
                memory.release_heap_allocation(PROCESS_HEAP, base);
            }
        }
        let heap = ext.heap.ok_or(ExitReason::IllegalInstruction(0xfe))?;
        if !memory.release_heap_allocation(heap, address) {
            return Err(fault(MemoryError::UnmappedAddress(address)));
        }
        drop(ext);
        if let Some(target) = agile_target {
            let _ = release_object(state, memory, target)?;
        }
    }
    Ok(remaining)
}

fn stream_write_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    bytes: &[u8],
) -> i32 {
    let mut ext = ext(state);
    let Some(object) = ext.objects.get_mut(&stream) else {
        return E_INVALIDARG;
    };
    if object.kind != Kind::Stream {
        return E_INVALIDARG;
    }
    let Data::Stream {
        base,
        capacity,
        size,
        position,
        ..
    } = &mut object.data
    else {
        return E_INVALIDARG;
    };
    let end = match position.checked_add(bytes.len() as u64) {
        Some(end) => end,
        None => return E_INVALIDARG,
    };
    if end > *capacity as u64 {
        let grown = end.next_power_of_two().max(256) as usize;
        match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
            Ok(new_base) => {
                *base = new_base;
                *capacity = grown;
            }
            Err(_) => return E_OUTOFMEMORY,
        }
    }
    if memory.write_bytes(*base + *position, bytes).is_err() {
        return STG_E_INVALIDPOINTER;
    }
    *position = end;
    *size = (*size).max(end);
    0
}

fn stream_read_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    offset: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let ext = ext(state);
    let object = ext.objects.get(&stream)?;
    let Data::Stream { base, size, .. } = &object.data else {
        return None;
    };
    if offset.checked_add(len as u64)? > *size {
        return None;
    }
    let mut bytes = vec![0; len];
    memory.read_bytes(base + offset, &mut bytes).ok()?;
    Some(bytes)
}

pub(super) fn object_data(state: &ServicesState, address: u64) -> Option<(Kind, Data)> {
    ext(state)
        .objects
        .get(&address)
        .map(|object| (object.kind, object.data.clone()))
}

pub(super) fn create_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    kind: Kind,
    data: Data,
) -> Outcome<u64> {
    allocate_object(state, memory, kind, data)
}

fn marshal_record(object: u64, iid: &[u8; 16]) -> Vec<u8> {
    let mut record = Vec::with_capacity(MARSHAL_LEN);
    record.extend_from_slice(MARSHAL_MAGIC);
    record.extend_from_slice(&object.to_le_bytes());
    record.extend_from_slice(iid);
    record
}

fn unmarshal_record(bytes: &[u8]) -> Option<(u64, [u8; 16])> {
    if bytes.len() != MARSHAL_LEN || bytes[..8] != MARSHAL_MAGIC[..] {
        return None;
    }
    let object = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let iid: [u8; 16] = bytes[16..32].try_into().ok()?;
    Some((object, iid))
}

/// CoGetApartmentType reports the explicit apartment of the current thread.
pub(crate) fn co_get_apartment_type(
    context: &mut ServiceContext<'_>,
    apt_type: u64,
    qualifier: u64,
) -> Outcome<i32> {
    if apt_type == 0 || qualifier == 0 {
        return Ok(E_INVALIDARG);
    }
    let Some(apartment) = context.state.com().apartment_type(context.teb) else {
        return Ok(CO_E_NOTINITIALIZED);
    };
    context
        .memory
        .write_u32(apt_type, apartment as u32)
        .map_err(fault)?;
    context.memory.write_u32(qualifier, 0).map_err(fault)?;
    Ok(S_OK)
}

/// CoIncrementMTAUsage keeps Xenora's process-local MTA representation alive.
pub(crate) fn co_increment_mta_usage(
    context: &mut ServiceContext<'_>,
    cookie_out: u64,
) -> Outcome<i32> {
    if cookie_out == 0 {
        return Ok(E_POINTER);
    }
    let mut ext = ext(context.state);
    ext.next_cookie = ext.next_cookie.checked_add(4).unwrap_or(4);
    let cookie = 0xC0A0_0000_0000_0000 + ext.next_cookie;
    ext.mta_cookies.insert(cookie, 1);
    ext.mta_users = ext.mta_users.saturating_add(1);
    drop(ext);
    context
        .memory
        .write_u64(cookie_out, cookie)
        .map_err(fault)?;
    Ok(S_OK)
}

/// CoDecrementMTAUsage consumes exactly one live cookie.
pub(crate) fn co_decrement_mta_usage(
    context: &mut ServiceContext<'_>,
    cookie: u64,
) -> Outcome<i32> {
    let mut ext = ext(context.state);
    if ext.mta_cookies.remove(&cookie).is_none() {
        return Ok(E_INVALIDARG);
    }
    ext.mta_users = ext.mta_users.saturating_sub(1);
    Ok(S_OK)
}

/// CoWaitForMultipleHandles maps the documented COM wait onto kernel waitables.
pub(crate) fn co_wait_for_multiple_handles(
    context: &mut ServiceContext<'_>,
    flags: u32,
    timeout: u32,
    count: u32,
    handles: u64,
    index_out: u64,
) -> Outcome<i32> {
    if index_out == 0 || handles == 0 || flags & !1 != 0 {
        return Ok(E_INVALIDARG);
    }
    if count == 0 {
        return Ok(RPC_E_NO_SYNC);
    }
    let all = u32::from(flags & 1 != 0);
    let result = super::events::wait_for_multiple(
        context.state,
        context.memory,
        context.teb,
        count,
        handles,
        all,
        timeout,
        0,
        false,
    )?;
    if result == WAIT_FAILED {
        return Ok(E_INVALIDARG);
    }
    if result == WAIT_TIMEOUT {
        return Ok(RPC_S_CALLPENDING);
    }
    context.memory.write_u32(index_out, result).map_err(fault)?;
    Ok(S_OK)
}

/// CreateStreamOnHGlobal creates a guest-visible IStream over fixed process-heap memory.
pub(crate) fn create_stream_on_hglobal(
    context: &mut ServiceContext<'_>,
    global: u64,
    delete_on_release: bool,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let (base, capacity, release_memory) = if global == 0 {
        let Ok(base) = context.memory.map_heap_allocation(PROCESS_HEAP, 1) else {
            return Ok(E_OUTOFMEMORY);
        };
        (base, 1, true)
    } else {
        let Some(size) = context.memory.heap_allocation_size(PROCESS_HEAP, global) else {
            return Ok(E_INVALIDARG);
        };
        (global, size.max(1), delete_on_release)
    };
    let object = allocate_object(
        context.state,
        context.memory,
        Kind::Stream,
        Data::Stream {
            base,
            capacity,
            size: capacity as u64,
            position: 0,
            release_memory,
        },
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    context.memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

/// CoCreateFreeThreadedMarshaler returns a real host object for in-proc use.
pub(crate) fn co_create_free_threaded_marshaler(
    context: &mut ServiceContext<'_>,
    outer: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let object = allocate_object(
        context.state,
        context.memory,
        Kind::FreeThreadedMarshaler,
        Data::FreeThreadedMarshaler { _outer: outer },
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    context.memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

/// CoMarshalInterface serializes a bounded in-proc object reference into a host stream.
pub(crate) fn co_marshal_interface(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    object: u64,
    destination: u32,
    reserved: u64,
    flags: u32,
) -> Outcome<i32> {
    if stream == 0 || iid_address == 0 || object == 0 || reserved != 0 {
        return Ok(E_INVALIDARG);
    }
    if !context.state.com().apartment_type(context.teb).is_some() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if destination != MSHCTX_INPROC || flags != MSHLFLAGS_NORMAL {
        return Ok(CO_E_NOT_SUPPORTED);
    }
    let iid = read_guid(context.memory, iid_address)?;
    {
        let mut ext = ext(context.state);
        let Some(target) = ext.objects.get_mut(&object) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
    }
    let record = marshal_record(object, &iid);
    let result = stream_write_bytes(context.state, context.memory, stream, &record);
    if result != 0 {
        let _ = release_object(context.state, context.memory, object);
    }
    Ok(result)
}

/// CoGetInterfaceAndReleaseStream unmarshals an in-proc reference and always releases the stream.
pub(crate) fn co_get_interface_and_release_stream(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 || iid_address == 0 {
        if stream != 0 {
            let _ = release_object(context.state, context.memory, stream);
        }
        return Ok(E_INVALIDARG);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let mut result = E_INVALIDARG;
    if let Some(bytes) = stream_read_bytes(context.state, context.memory, stream, 0, MARSHAL_LEN)
        && let Some((object, marshaled_iid)) = unmarshal_record(&bytes)
    {
        let requested = read_guid(context.memory, iid_address)?;
        if requested == marshaled_iid {
            let ext = ext(context.state);
            if let Some(target) = ext.objects.get(&object) {
                if supported(target.kind, &requested) {
                    context.memory.write_u64(output, object).map_err(fault)?;
                    result = 0;
                } else {
                    result = E_NOINTERFACE
                }
            }
        }
    }
    let _ = release_object(context.state, context.memory, stream);
    Ok(result)
}

/// CoReleaseMarshalData releases the reference owned by one in-proc marshal record.
pub(crate) fn co_release_marshal_data(
    context: &mut ServiceContext<'_>,
    stream: u64,
) -> Outcome<i32> {
    let Some(bytes) = stream_read_bytes(context.state, context.memory, stream, 0, MARSHAL_LEN)
    else {
        return Ok(E_INVALIDARG);
    };
    let Some((object, _)) = unmarshal_record(&bytes) else {
        return Ok(E_INVALIDARG);
    };
    let _ = release_object(context.state, context.memory, object)?;
    Ok(S_OK)
}

/// RoGetAgileReference captures a host object in an agile-reference object.
pub(crate) fn ro_get_agile_reference(
    context: &mut ServiceContext<'_>,
    options: u32,
    iid_address: u64,
    object: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    if options > 1 || iid_address == 0 || object == 0 {
        return Ok(E_INVALIDARG);
    }
    let iid = read_guid(context.memory, iid_address)?;
    {
        let mut ext = ext(context.state);
        let Some(target) = ext.objects.get_mut(&object) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
    }
    let agile = allocate_object(
        context.state,
        context.memory,
        Kind::AgileReference,
        Data::AgileReference {
            target: object,
            iid,
        },
    )?;
    if agile == 0 {
        let _ = release_object(context.state, context.memory, object);
        return Ok(E_OUTOFMEMORY);
    }
    context.memory.write_u64(output, agile).map_err(fault)?;
    Ok(S_OK)
}

fn query_interface(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Outcome<u64> {
    if args.r8 == 0 {
        return Ok(E_POINTER as u32 as u64);
    }
    memory.write_u64(args.r8, 0).map_err(fault)?;
    let iid = read_guid(memory, args.rdx)?;
    let mut ext = ext(state);
    let object = object_mut(&mut ext, args.rcx)?;
    if !supported(object.kind, &iid) {
        return Ok(E_NOINTERFACE as u32 as u64);
    }
    object.references = object
        .references
        .checked_add(1)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    memory.write_u64(args.r8, args.rcx).map_err(fault)?;
    Ok(0)
}

fn stream_args(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    write: bool,
) -> Outcome<u64> {
    let (buffer, count, transferred) = (args.rdx, args.r8 as u32, args.r9);
    if count != 0 && buffer == 0 {
        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
    }
    let mut ext = ext(state);
    let object = object_mut(&mut ext, args.rcx)?;
    let Data::Stream {
        base,
        capacity,
        size,
        position,
        ..
    } = &mut object.data
    else {
        return Ok(E_INVALIDARG as u32 as u64);
    };
    let count = count as u64;
    let actual = if write {
        let end = match position.checked_add(count) {
            Some(end) => end,
            None => return Ok(E_INVALIDARG as u32 as u64),
        };
        if end > *capacity as u64 {
            let grown = end.next_power_of_two().max(256) as usize;
            match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
                Ok(new_base) => {
                    *base = new_base;
                    *capacity = grown;
                }
                Err(_) => return Ok(E_OUTOFMEMORY as u32 as u64),
            }
        }
        let mut bytes = vec![0; count as usize];
        if memory.read_bytes(buffer, &mut bytes).is_err()
            || memory.write_bytes(*base + *position, &bytes).is_err()
        {
            return Ok(STG_E_INVALIDPOINTER as u32 as u64);
        }
        *position = end;
        *size = (*size).max(end);
        count
    } else {
        let available = size.saturating_sub(*position).min(count);
        let mut bytes = vec![0; available as usize];
        if memory.read_bytes(*base + *position, &mut bytes).is_err()
            || memory.write_bytes(buffer, &bytes).is_err()
        {
            return Ok(STG_E_INVALIDPOINTER as u32 as u64);
        }
        *position += available;
        available
    };
    if transferred != 0 {
        memory
            .write_u32(transferred, actual as u32)
            .map_err(fault)?;
    }
    Ok(0)
}

/// Register the hidden vtable methods used only by objects Xenora itself creates.
pub(crate) fn register_object_methods(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let mut names = vec![
        "QueryInterface",
        "AddRef",
        "Release",
        "StreamRead",
        "StreamWrite",
        "StreamSeek",
        "StreamSetSize",
        "StreamCommit",
        "StreamRevert",
        "StreamStat",
        "Unsupported",
        "AgileResolve",
        "RestrictedGetErrorDetails",
        "InspectableGetIids",
        "FactoryRuntimeClassName",
        "FactoryActivateInstance",
        "BufferFactoryCreate",
        "BufferRuntimeClassName",
        "BufferTrustLevel",
        "BufferGetCapacity",
        "BufferGetLength",
        "BufferPutLength",
    ];
    names.dedup();
    for name in names {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| match name {
                "QueryInterface" => query_interface(&state, args, memory),
                "AddRef" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    object.references = object
                        .references
                        .checked_add(1)
                        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                    Ok(u64::from(object.references))
                }
                "Release" => release_object(&state, memory, args.rcx).map(u64::from),
                "StreamRead" => stream_args(&state, args, memory, false),
                "StreamWrite" => stream_args(&state, args, memory, true),
                "StreamSeek" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Stream { size, position, .. } = &mut object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let base = match args.r8 as u32 {
                        0 => 0i128,
                        1 => *position as i128,
                        2 => *size as i128,
                        _ => return Ok(E_INVALIDARG as u32 as u64),
                    };
                    let next = base + args.rdx as i64 as i128;
                    if !(0..=i64::MAX as i128).contains(&next) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    *position = next as u64;
                    if args.r9 != 0 {
                        memory.write_u64(args.r9, *position).map_err(fault)?;
                    }
                    Ok(0)
                }
                "StreamSetSize" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Stream {
                        base,
                        capacity,
                        size,
                        position,
                        ..
                    } = &mut object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let new_size = args.rdx;
                    if new_size > *capacity as u64 {
                        let grown = new_size.next_power_of_two().max(256) as usize;
                        match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
                            Ok(new_base) => {
                                *base = new_base;
                                *capacity = grown;
                            }
                            Err(_) => return Ok(E_OUTOFMEMORY as u32 as u64),
                        }
                    }
                    *size = new_size;
                    *position = (*position).min(new_size);
                    Ok(0)
                }
                "StreamCommit" | "StreamRevert" => Ok(0),
                "StreamStat" => {
                    if args.rdx == 0 {
                        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Stream { size, .. } = &object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let mut stat = [0u8; 80];
                    stat[8..12].copy_from_slice(&2u32.to_le_bytes());
                    stat[16..24].copy_from_slice(&size.to_le_bytes());
                    memory.write_bytes(args.rdx, &stat).map_err(fault)?;
                    Ok(0)
                }
                "AgileResolve" => {
                    if args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let iid = read_guid(memory, args.rdx)?;
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::AgileReference {
                        target,
                        iid: captured,
                    } = object.data.clone()
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    if iid != captured {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    }
                    let target_object = object_mut(&mut ext, target)?;
                    if !supported(target_object.kind, &iid) {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    }
                    target_object.references = target_object
                        .references
                        .checked_add(1)
                        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                    memory.write_u64(args.r8, target).map_err(fault)?;
                    Ok(0)
                }
                "RestrictedGetErrorDetails" => {
                    let capability_out = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
                    for out in [args.rdx, args.r8, args.r9, capability_out] {
                        if out == 0 {
                            return Ok(E_POINTER as u32 as u64);
                        }
                        memory.write_u64(out, 0).map_err(fault)?;
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::RestrictedError(data) = &object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let description =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.description)?;
                    let restricted =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.description)?;
                    let capability =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.capability_sid)?;
                    memory.write_u64(args.rdx, description).map_err(fault)?;
                    memory
                        .write_u32(args.r8, data.error as u32)
                        .map_err(fault)?;
                    memory.write_u64(args.r9, restricted).map_err(fault)?;
                    memory
                        .write_u64(capability_out, capability)
                        .map_err(fault)?;
                    Ok(0)
                }
                "InspectableGetIids" => {
                    if args.rdx == 0 || args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u32(args.rdx, 0).map_err(fault)?;
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let iid = match object.kind {
                        Kind::ActivationFactory => IID_ACTIVATION_FACTORY,
                        Kind::Buffer => IID_BUFFER,
                        Kind::BufferFactory => IID_BUFFER_FACTORY,
                        _ => return Ok(E_INVALIDARG as u32 as u64),
                    };
                    drop(ext);
                    let Some(heap) = super::com::task_heap(&state, memory) else {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    };
                    let allocation = memory.map_heap_allocation(heap, 16).unwrap_or(0);
                    if allocation == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_bytes(allocation, &iid).map_err(fault)?;
                    memory.write_u32(args.rdx, 1).map_err(fault)?;
                    memory.write_u64(args.r8, allocation).map_err(fault)?;
                    Ok(0)
                }
                "FactoryRuntimeClassName" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let units: Vec<u16> = "Windows.Storage.Streams.Buffer".encode_utf16().collect();
                    let string =
                        super::winrt::create_owned_hstring(&state, memory, &units).unwrap_or(0);
                    if string == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.rdx, string).map_err(fault)?;
                    Ok(0)
                }
                "FactoryActivateInstance" => {
                    if args.rdx == 0 {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    // Windows.Storage.Streams.Buffer is activatable only through
                    // IBufferFactory::Create(capacity); it has no zero-argument
                    // default constructor, so this is the documented factory result.
                    Ok(0x8000_4001u32 as u64) // E_NOTIMPL
                }
                "BufferFactoryCreate" => {
                    if args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let capacity = args.rdx as u32;
                    if capacity > 0x7fff_ffff {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    let bytes = capacity.max(1) as usize;
                    let Ok(base) = memory.map_heap_allocation(PROCESS_HEAP, bytes) else {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    };
                    let object = allocate_object(
                        &state,
                        memory,
                        Kind::Buffer,
                        Data::Buffer {
                            base,
                            length: 0,
                            capacity,
                        },
                    )?;
                    if object == 0 {
                        memory.release_heap_allocation(PROCESS_HEAP, base);
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.r8, object).map_err(fault)?;
                    Ok(0)
                }
                "BufferRuntimeClassName" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let units: Vec<u16> = "Windows.Storage.Streams.Buffer".encode_utf16().collect();
                    let string =
                        super::winrt::create_owned_hstring(&state, memory, &units).unwrap_or(0);
                    if string == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.rdx, string).map_err(fault)?;
                    Ok(0)
                }
                "BufferTrustLevel" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u32(args.rdx, 0).map_err(fault)?;
                    Ok(0)
                }
                "BufferGetCapacity" | "BufferGetLength" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Buffer {
                        length, capacity, ..
                    } = object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    memory
                        .write_u32(
                            args.rdx,
                            if name == "BufferGetCapacity" {
                                capacity
                            } else {
                                length
                            },
                        )
                        .map_err(fault)?;
                    Ok(0)
                }
                "BufferPutLength" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Buffer {
                        length, capacity, ..
                    } = &mut object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let requested = args.rdx as u32;
                    if requested > *capacity {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    *length = requested;
                    Ok(0)
                }
                _ => Ok(STG_E_INVALIDFUNCTION as u32 as u64),
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let mut methods = BTreeMap::new();
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "StreamRead",
        "StreamWrite",
        "StreamSeek",
        "StreamSetSize",
        "StreamCommit",
        "StreamRevert",
        "StreamStat",
        "Unsupported",
        "AgileResolve",
        "RestrictedGetErrorDetails",
        "InspectableGetIids",
        "FactoryRuntimeClassName",
        "FactoryActivateInstance",
        "BufferFactoryCreate",
        "BufferRuntimeClassName",
        "BufferTrustLevel",
        "BufferGetCapacity",
        "BufferGetLength",
        "BufferPutLength",
    ] {
        if let Some(index) = registry.service_index(MODULE, name) {
            methods.insert(name, trampolines.expose(index));
        }
    }
    ext(state).methods = Some(methods);
}
