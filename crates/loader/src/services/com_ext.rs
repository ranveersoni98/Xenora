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
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MODULE: &str = "xenora_com_objects.dll";
const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const E_UNEXPECTED: i32 = 0x8000_ffffu32 as i32;
const CO_E_NOTINITIALIZED: i32 = 0x8004_01f0u32 as i32;
const CO_E_NOT_SUPPORTED: i32 = 0x8000_4021u32 as i32;
const STG_E_INVALIDFUNCTION: i32 = 0x8003_0001u32 as i32;
const STG_E_INVALIDPOINTER: i32 = 0x8003_0009u32 as i32;
const RPC_S_CALLPENDING: i32 = 0x8001_0115u32 as i32;
const RPC_E_NO_SYNC: i32 = 0x8001_0102u32 as i32;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = u32::MAX;
const MSHCTX_INPROC: u32 = 3;
const MEMCTX_TASK: u32 = 1;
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
// Public ISequentialStream IID (objidl.h); IStream inherits its vtable prefix.
const IID_SEQUENTIAL_STREAM: [u8; 16] = guid(
    0x0c733a30, 0x2a1c, 0x11ce, [0xad, 0xe5, 0, 0xaa, 0, 0x44, 0x77, 0x3d],
);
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
const IID_MALLOC: [u8; 16] = guid(0x02, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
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
pub(super) const IID_BUFFER_BYTE_ACCESS: [u8; 16] = guid(
    0x905a0fef,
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
    BufferMarshaler,
    InterfaceView,
    Malloc,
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
    BufferByteAccess,
    BufferMarshaler,
    Malloc,
}
struct Object {
    kind: Kind,
    references: u32,
    data: Data,
    owner: Option<u64>,
}

#[derive(Default)]
pub(crate) struct ComExt {
    readonly202: std::collections::BTreeSet<u64>,
    methods: Option<BTreeMap<&'static str, u64>>,
    heap: Option<u64>,
    objects: BTreeMap<u64, Object>,
    aliases: BTreeMap<u64, BTreeSet<u64>>,
    malloc: Option<u64>,
}

fn ext(state: &ServicesState) -> std::sync::MutexGuard<'_, ComExt> {
    state.com_ext.lock().expect("COM extension state")
}

fn supported(kind: Kind, iid: &[u8; 16]) -> bool {
    *iid == IID_UNKNOWN
        || match kind {
            Kind::Stream => *iid == IID_STREAM || *iid == IID_SEQUENTIAL_STREAM,
            Kind::FreeThreadedMarshaler => *iid == IID_MARSHAL,
            Kind::AgileReference => *iid == IID_AGILE_REFERENCE || *iid == IID_AGILE_OBJECT,
            Kind::RestrictedError => *iid == IID_RESTRICTED_ERROR_INFO,
            Kind::ActivationFactory => {
                *iid == IID_ACTIVATION_FACTORY
                    || *iid == IID_INSPECTABLE
                    || *iid == IID_AGILE_OBJECT
            }
            Kind::Buffer | Kind::BufferByteAccess => {
                *iid == IID_BUFFER
                    || *iid == IID_BUFFER_BYTE_ACCESS
                    || *iid == IID_INSPECTABLE
                    || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferFactory => {
                *iid == IID_BUFFER_FACTORY || *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT
            }
            Kind::BufferMarshaler => *iid == IID_MARSHAL,
            Kind::Malloc => *iid == IID_MALLOC,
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
        Kind::BufferByteAccess => 4,
        Kind::Buffer | Kind::BufferMarshaler => 9,
        Kind::FreeThreadedMarshaler => 3,
        Kind::Malloc => 9,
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
            method("StreamCopyTo"),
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
        Kind::BufferByteAccess => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("BufferByteAccessBuffer"),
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
        Kind::Malloc => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("MallocAlloc"),
            method("MallocRealloc"),
            method("MallocFree"),
            method("MallocGetSize"),
            method("MallocDidAlloc"),
            method("MallocHeapMinimize"),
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
            owner: None,
        },
    );
    Ok(address)
}

fn object_mut(ext: &mut ComExt, address: u64) -> Result<&mut Object, ExitReason> {
    ext.objects
        .get_mut(&address)
        .ok_or(ExitReason::IllegalInstruction(0xfe))
}

fn canonical_address(ext: &ComExt, address: u64) -> Result<u64, ExitReason> {
    let object = ext
        .objects
        .get(&address)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    Ok(object.owner.unwrap_or(address))
}

fn canonical_object_mut(ext: &mut ComExt, address: u64) -> Result<&mut Object, ExitReason> {
    let canonical = canonical_address(ext, address)?;
    ext.objects
        .get_mut(&canonical)
        .ok_or(ExitReason::IllegalInstruction(0xfe))
}

/// Returns or allocates the guest-visible view for one interface of a canonical object.
///
/// All views share the canonical object's reference count. The view allocation itself does
/// not own a reference; callers add the reference when returning the view through QI-like logic.
fn interface_view(
    state: &ServicesState,
    memory: &mut GuestMemory,
    canonical: u64,
    kind: Kind,
) -> Outcome<u64> {
    {
        let ext = ext(state);
        if !ext.objects.contains_key(&canonical) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        if let Some(existing) = ext.aliases.get(&canonical).and_then(|aliases| {
            aliases.iter().copied().find(|address| {
                ext.objects
                    .get(address)
                    .is_some_and(|object| object.kind == kind)
            })
        }) {
            return Ok(existing);
        }
    }
    let view = allocate_object(state, memory, kind, Data::InterfaceView)?;
    if view == 0 {
        return Ok(0);
    }
    let mut ext = ext(state);
    if !ext.objects.contains_key(&canonical) {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    let object = object_mut(&mut ext, view)?;
    object.owner = Some(canonical);
    object.references = 0;
    ext.aliases.entry(canonical).or_default().insert(view);
    Ok(view)
}

/// Maps an IID implemented by a canonical object to either the canonical pointer (`None`)
/// or an interface-specific view kind (`Some(kind)`). The outer `None` means unsupported.
fn requested_interface(kind: Kind, iid: &[u8; 16]) -> Option<Option<Kind>> {
    if *iid == IID_UNKNOWN {
        return Some(None);
    }
    match kind {
        Kind::Stream => (*iid == IID_STREAM || *iid == IID_SEQUENTIAL_STREAM).then_some(Some(Kind::Stream)),
        Kind::FreeThreadedMarshaler => {
            (*iid == IID_MARSHAL).then_some(Some(Kind::FreeThreadedMarshaler))
        }
        Kind::AgileReference => {
            if *iid == IID_AGILE_OBJECT {
                Some(None)
            } else {
                (*iid == IID_AGILE_REFERENCE).then_some(Some(Kind::AgileReference))
            }
        }
        Kind::RestrictedError => {
            (*iid == IID_RESTRICTED_ERROR_INFO).then_some(Some(Kind::RestrictedError))
        }
        Kind::ActivationFactory => {
            if *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT {
                Some(None)
            } else if *iid == IID_ACTIVATION_FACTORY {
                Some(Some(Kind::ActivationFactory))
            } else {
                (*iid == IID_BUFFER_FACTORY).then_some(Some(Kind::BufferFactory))
            }
        }
        Kind::Buffer => {
            if *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT {
                Some(None)
            } else if *iid == IID_BUFFER {
                Some(Some(Kind::Buffer))
            } else {
                (*iid == IID_BUFFER_BYTE_ACCESS).then_some(Some(Kind::BufferByteAccess))
            }
        }
        Kind::BufferMarshaler => (*iid == IID_MARSHAL).then_some(Some(Kind::BufferMarshaler)),
        Kind::Malloc => {
            if *iid == IID_MALLOC { Some(None) } else { None }
        }
        // These kinds are views, never canonical logical objects.
        Kind::BufferFactory | Kind::BufferByteAccess => None,
    }
}

/// Resolves the correct guest interface pointer without changing the shared reference count.
/// `Some(0)` denotes allocation failure; `None` means the interface is unsupported.
pub(super) fn interface_pointer(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    iid: &[u8; 16],
) -> Outcome<Option<u64>> {
    let (canonical, current_kind, canonical_kind, request) = {
        let ext = ext(state);
        let object = ext
            .objects
            .get(&address)
            .ok_or(ExitReason::IllegalInstruction(0xfe))?;
        let canonical = object.owner.unwrap_or(address);
        let canonical_kind = ext
            .objects
            .get(&canonical)
            .ok_or(ExitReason::IllegalInstruction(0xfe))?
            .kind;
        let Some(request) = requested_interface(canonical_kind, iid) else {
            return Ok(None);
        };
        (canonical, object.kind, canonical_kind, request)
    };
    let Some(target) = request else {
        return Ok(Some(canonical));
    };
    if target == current_kind {
        return Ok(Some(address));
    }
    if target == canonical_kind {
        return Ok(Some(canonical));
    }
    interface_view(state, memory, canonical, target).map(Some)
}

pub(super) fn release_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Outcome<u32> {
    let mut ext = ext(state);
    let canonical = canonical_address(&ext, address)?;
    let object = ext
        .objects
        .get_mut(&canonical)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    object.references = object.references.saturating_sub(1);
    let remaining = object.references;
    if remaining == 0 {
        let object = ext
            .objects
            .remove(&canonical)
            .expect("object still present");
        let mut views = ext
            .aliases
            .remove(&canonical)
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<_>>();
        views.sort_unstable();
        for view in &views {
            ext.objects.remove(view);
        }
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
        if let Data::Buffer { base, .. } = object.data
            && base != 0
        {
            memory.release_heap_allocation(PROCESS_HEAP, base);
        }
        ext.readonly202.remove(&canonical);
        let heap = ext.heap.ok_or(ExitReason::IllegalInstruction(0xfe))?;
        for allocation in views.iter().chain([canonical].iter()) {
            if !memory.release_heap_allocation(heap, *allocation) {
                return Err(fault(MemoryError::UnmappedAddress(*allocation)));
            }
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
    if canonical_address(&ext,stream).ok().is_some_and(|p|ext.readonly202.contains(&p)){return 0x80030005u32 as i32;}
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
        let Some(grown) = end.checked_next_power_of_two()
            .and_then(|value| usize::try_from(value.max(256)).ok()) else {
            return E_OUTOFMEMORY;
        };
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

/// CopyTo for distinct process-local streams. No foreign COM invocation or
/// shared-backing/self-copy semantics are implied by this bounded subset.
#[allow(clippy::too_many_arguments)]
fn copy_stream_to(
    state: &ServicesState,
    memory: &mut GuestMemory,
    source: u64,
    destination: u64,
    requested: u64,
    read_out: u64,
    written_out: u64,
) -> Outcome<i32> {
    for output in [read_out, written_out] {
        if output != 0 {
            memory.check_write(output, 8).map_err(fault)?;
        }
    }
    if source == 0 || destination == 0 {
        return Ok(STG_E_INVALIDPOINTER);
    }
    let (Some((Kind::Stream, Data::Stream { base: source_base, size, position, .. })),
         Some((Kind::Stream, Data::Stream { base: destination_base, .. }))) =
        (object_data(state, source), object_data(state, destination)) else {
        return Ok(STG_E_INVALIDFUNCTION);
    };
    if source == destination || source_base == destination_base {
        return Ok(STG_E_INVALIDFUNCTION);
    }
    let count = size.saturating_sub(position).min(requested);
    if count > 16 * 1024 * 1024 {
        return Ok(STG_E_INVALIDFUNCTION);
    }
    if count != 0 {
        let Some(bytes) = stream_read_bytes(state, memory, source, position, count as usize) else {
            return Ok(STG_E_INVALIDPOINTER);
        };
        let hr = stream_write_bytes(state, memory, destination, &bytes);
        if hr != S_OK {
            return Ok(hr);
        }
        stream_set_position(state, source, position + count);
    }
    for output in [read_out, written_out] {
        if output != 0 {
            memory.write_u64(output, count).map_err(fault)?;
        }
    }
    Ok(S_OK)
}

fn stream_position(state: &ServicesState, stream: u64) -> Option<u64> {
    let ext = ext(state);
    let Data::Stream { position, .. } = &ext.objects.get(&stream)?.data else {
        return None;
    };
    Some(*position)
}

fn stream_set_position(state: &ServicesState, stream: u64, next: u64) {
    let mut ext = ext(state);
    if let Some(object) = ext.objects.get_mut(&stream)
        && let Data::Stream { position, .. } = &mut object.data
    {
        *position = next;
    }
}

fn stream_zero_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    offset: u64,
    len: usize,
) -> bool {
    let ext = ext(state);
    let Some(object) = ext.objects.get(&stream) else {
        return false;
    };
    let Data::Stream { base, size, .. } = &object.data else {
        return false;
    };
    if offset.checked_add(len as u64).is_none_or(|end| end > *size) {
        return false;
    }
    memory.write_bytes(base + offset, &vec![0; len]).is_ok()
}

fn stream_rewind(state: &ServicesState, stream: u64) -> bool {
    let mut ext = ext(state);
    let Some(object) = ext.objects.get_mut(&stream) else {
        return false;
    };
    let Data::Stream { position, .. } = &mut object.data else {
        return false;
    };
    *position = 0;
    true
}

pub(super) fn addref_object(state: &ServicesState, address: u64) -> Outcome<bool> {
    let mut ext = ext(state);
    if !ext.objects.contains_key(&address) {
        return Ok(false);
    }
    let object = canonical_object_mut(&mut ext, address)?;
    object.references = object
        .references
        .checked_add(1)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    Ok(true)
}

pub(super) fn release_known_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Outcome<Option<u32>> {
    if !ext(state).objects.contains_key(&address) {
        return Ok(None);
    }
    release_object(state, memory, address).map(Some)
}

pub(super) fn object_data(state: &ServicesState, address: u64) -> Option<(Kind, Data)> {
    let ext = ext(state);
    let canonical = ext
        .objects
        .get(&address)
        .map(|object| object.owner.unwrap_or(address))?;
    ext.objects
        .get(&canonical)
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

/// Report explicit apartments and the bounded cookie-backed implicit MTA.
pub(crate) fn co_get_apartment_type(
    context: &mut ServiceContext<'_>,
    apt_type: u64,
    qualifier: u64,
) -> Outcome<i32> {
    if apt_type == 0 || qualifier == 0 {
        return Ok(E_INVALIDARG);
    }
    let (apartment, qualifier_value) = {
        let com = context.state.com();
        let Some(apartment) = com.apartment_type(context.teb) else {
            return Ok(CO_E_NOTINITIALIZED);
        };
        (apartment, u32::from(com.membership(context.teb).is_none()))
    };
    context.memory.check_write(apt_type, 4).map_err(fault)?;
    context.memory.check_write(qualifier, 4).map_err(fault)?;
    context
        .memory
        .write_u32(apt_type, apartment as u32)
        .map_err(fault)?;
    context.memory.write_u32(qualifier, qualifier_value).map_err(fault)?;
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
    context.state.com().increment_mta216(context.memory, cookie_out)
}

/// CoDecrementMTAUsage consumes exactly one live cookie.
pub(crate) fn co_decrement_mta_usage(
    context: &mut ServiceContext<'_>,
    cookie: u64,
) -> Outcome<i32> {
    let removed = context.state.com().decrement_mta216(cookie);
    if !removed {
        return Ok(E_INVALIDARG);
    }
    super::com_fixture::retire_inactive(context.state, context.memory)?;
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
    // Validate the output before consuming a waitable.
    context.memory.check_write(index_out, 4).map_err(fault)?;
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
    let allocation = allocate_object(
        context.state,
        context.memory,
        Kind::Stream,
        Data::Stream {
            base,
            capacity,
            // A caller-supplied HGLOBAL initially contains capacity bytes;
            // a newly allocated empty stream starts with zero logical bytes.
            size: if global == 0 { 0 } else { capacity as u64 },
            position: 0,
            release_memory,
        },
    );
    let object = match allocation {
        Ok(object) if object != 0 => object,
        outcome => {
            // Caller-supplied storage remains caller-owned on failure.
            if global == 0 {
                context.memory.release_heap_allocation(PROCESS_HEAP, base);
            }
            return outcome.map(|_| E_OUTOFMEMORY);
        }
    };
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

/// CoGetMalloc returns the process-local task allocator as a real IMalloc object.
/// The canonical object keeps one internal reference for the process lifetime.
pub(crate) fn co_get_malloc(
    context: &mut ServiceContext<'_>,
    mem_context: u32,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    // MEMCTX_TASK is the only documented context.
    if mem_context != MEMCTX_TASK {
        return Ok(E_INVALIDARG);
    }
    let existing = ext(context.state).malloc;
    let object = if let Some(object) = existing {
        object
    } else {
        let created = allocate_object(context.state, context.memory, Kind::Malloc, Data::Malloc)?;
        if created == 0 {
            return Ok(E_OUTOFMEMORY);
        }
        let mut ext = ext(context.state);
        if let Some(object) = ext.malloc {
            drop(ext);
            let _ = release_object(context.state, context.memory, created)?;
            object
        } else {
            ext.malloc = Some(created);
            created
        }
    };
    if !addref_object(context.state, object)? {
        return Ok(E_UNEXPECTED);
    }
    context.memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

/// CoGetMarshalSizeMax reports the exact size of Xenora's in-process marshal record.
pub(crate) fn co_get_marshal_size_max(
    context: &mut ServiceContext<'_>,
    size: u64,
    iid_address: u64,
    object: u64,
    destination: u32,
    reserved: u64,
    flags: u32,
) -> Outcome<i32> {
    if size == 0 || object == 0 {
        return Ok(E_POINTER);
    }
    if iid_address == 0 || reserved != 0 {
        return Ok(E_INVALIDARG);
    }
    if context.state.com().apartment_type(context.teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if destination != MSHCTX_INPROC || flags != MSHLFLAGS_NORMAL {
        return Ok(CO_E_NOT_SUPPORTED);
    }
    let iid = read_guid(context.memory, iid_address)?;
    let ext = ext(context.state);
    let Some(entry) = ext.objects.get(&object) else {
        return Ok(E_INVALIDARG);
    };
    let canonical = entry.owner.unwrap_or(object);
    let Some(target) = ext.objects.get(&canonical) else {
        return Ok(E_INVALIDARG);
    };
    if !supported(target.kind, &iid) {
        return Ok(E_NOINTERFACE);
    }
    drop(ext);
    context
        .memory
        .write_u32(size, MARSHAL_LEN as u32)
        .map_err(fault)?;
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
    if context.state.com().apartment_type(context.teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if destination != MSHCTX_INPROC || flags != MSHLFLAGS_NORMAL {
        return Ok(CO_E_NOT_SUPPORTED);
    }
    let iid = read_guid(context.memory, iid_address)?;
    let canonical = {
        let mut ext = ext(context.state);
        let Some(entry) = ext.objects.get(&object) else {
            return Ok(E_INVALIDARG);
        };
        let canonical = entry.owner.unwrap_or(object);
        let Some(target) = ext.objects.get_mut(&canonical) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
        canonical
    };
    let record = marshal_record(canonical, &iid);
    let result = stream_write_bytes(context.state, context.memory, stream, &record);
    if result != 0 {
        let _ = release_object(context.state, context.memory, canonical);
    }
    Ok(result)
}

/// CoMarshalInterThreadInterfaceInStream creates a stream, writes one normal
/// in-process marshal record and rewinds it for the receiving thread.
pub(crate) fn co_marshal_inter_thread_interface_in_stream(
    context: &mut ServiceContext<'_>,
    iid_address: u64,
    object: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let created = create_stream_on_hglobal(context, 0, true, output)?;
    if created != S_OK {
        return Ok(created);
    }
    let stream = context.memory.read_u64(output).map_err(fault)?;
    let result = co_marshal_interface(
        context,
        stream,
        iid_address,
        object,
        MSHCTX_INPROC,
        0,
        MSHLFLAGS_NORMAL,
    );
    let result = match result {
        Ok(hr) => hr,
        Err(error) => {
            let _ = release_object(context.state, context.memory, stream);
            context.memory.write_u64(output, 0).map_err(fault)?;
            return Err(error);
        }
    };
    if result != S_OK || !stream_rewind(context.state, stream) {
        let _ = release_object(context.state, context.memory, stream);
        context.memory.write_u64(output, 0).map_err(fault)?;
        return Ok(if result == S_OK { E_INVALIDARG } else { result });
    }
    Ok(S_OK)
}

/// CoUnmarshalInterface consumes one normal in-proc marshal reference without
/// releasing the stream object itself.
pub(crate) fn co_unmarshal_interface(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    output: u64,
) -> Outcome<i32> {
    if stream == 0 || iid_address == 0 || output == 0 {
        return Ok(E_INVALIDARG);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let Some(position) = stream_position(context.state, stream) else {
        return Ok(E_INVALIDARG);
    };
    let Some(bytes) =
        stream_read_bytes(context.state, context.memory, stream, position, MARSHAL_LEN)
    else {
        return Ok(E_INVALIDARG);
    };
    stream_set_position(context.state, stream, position + MARSHAL_LEN as u64);
    let Some((object, marshaled_iid)) = unmarshal_record(&bytes) else {
        return Ok(E_INVALIDARG);
    };
    let requested = read_guid(context.memory, iid_address)?;
    // IID_NULL requests the interface carried by the marshal record.
    if requested != [0; 16] && requested != marshaled_iid {
        return Ok(E_INVALIDARG);
    }
    let requested = marshaled_iid;
    let exists = {
        let ext = ext(context.state);
        ext.objects
            .get(&object)
            .is_some_and(|target| supported(target.kind, &requested))
    };
    if !exists {
        return Ok(E_INVALIDARG);
    }
    match interface_pointer(context.state, context.memory, object, &requested)? {
        Some(0) => Ok(E_OUTOFMEMORY),
        Some(pointer) => {
            context.memory.write_u64(output, pointer).map_err(fault)?;
            // MSHLFLAGS_NORMAL marshal data is one-shot: a successful
            // unmarshal consumes the implicit CoReleaseMarshalData operation.
            // Xenora transfers that same reference to the output and then
            // invalidates the process-local record so rewinding the stream
            // cannot manufacture additional references.
            let _ = stream_zero_bytes(context.state, context.memory, stream, position, MARSHAL_LEN);
            Ok(S_OK)
        }
        None => Ok(E_NOINTERFACE),
    }
}

/// CoGetInterfaceAndReleaseStream unmarshals an in-proc reference and always releases the stream.
pub(crate) fn co_get_interface_and_release_stream(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    output: u64,
) -> Outcome<i32> {
    let result = co_unmarshal_interface(context, stream, iid_address, output);
    if stream != 0 {
        let _ = release_object(context.state, context.memory, stream);
    }
    result
}

/// CoReleaseMarshalData releases the reference owned by one in-proc marshal record.
pub(crate) fn co_release_marshal_data(
    context: &mut ServiceContext<'_>,
    stream: u64,
) -> Outcome<i32> {
    let Some(position) = stream_position(context.state, stream) else {
        return Ok(E_INVALIDARG);
    };
    let Some(bytes) =
        stream_read_bytes(context.state, context.memory, stream, position, MARSHAL_LEN)
    else {
        return Ok(E_INVALIDARG);
    };
    stream_set_position(context.state, stream, position + MARSHAL_LEN as u64);
    let Some((object, _)) = unmarshal_record(&bytes) else {
        return Ok(E_INVALIDARG);
    };
    let _ = release_object(context.state, context.memory, object)?;
    // Releasing normal marshal data consumes its serialized reference. Prevent
    // a rewound stream from manufacturing another unowned interface reference.
    let _ = stream_zero_bytes(context.state, context.memory, stream, position, MARSHAL_LEN);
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
    let canonical = {
        let mut ext = ext(context.state);
        let Some(entry) = ext.objects.get(&object) else {
            return Ok(E_INVALIDARG);
        };
        let canonical = entry.owner.unwrap_or(object);
        let Some(target) = ext.objects.get_mut(&canonical) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
        canonical
    };
    let agile = allocate_object(
        context.state,
        context.memory,
        Kind::AgileReference,
        Data::AgileReference {
            target: canonical,
            iid,
        },
    )?;
    if agile == 0 {
        let _ = release_object(context.state, context.memory, canonical);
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
    let Some(pointer) = interface_pointer(state, memory, args.rcx, &iid)? else {
        return Ok(E_NOINTERFACE as u32 as u64);
    };
    if pointer == 0 {
        return Ok(E_OUTOFMEMORY as u32 as u64);
    }
    let mut ext = ext(state);
    let object = canonical_object_mut(&mut ext, args.rcx)?;
    object.references = object
        .references
        .checked_add(1)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    drop(ext);
    memory.write_u64(args.r8, pointer).map_err(fault)?;
    Ok(0)
}

fn stream_args(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    write: bool,
) -> Outcome<u64> {
    if write { let t=ext(state); if canonical_address(&t,args.rcx).ok().is_some_and(|p|t.readonly202.contains(&p)){return Ok(0x80030005);} }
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
    if transferred != 0 {
        memory.check_write(transferred, 4).map_err(fault)?;
    }
    // A zero-byte transfer cannot grow the backing store or move the cursor.
    if count == 0 || (!write && *position >= *size) {
        if transferred != 0 {
            memory.write_u32(transferred, 0).map_err(fault)?;
        }
        return Ok(0);
    }
    if write && !memory.can_read(buffer, count as usize) {
        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
    }
    let count = count as u64;
    let actual = if write {
        let end = match position.checked_add(count) {
            Some(end) => end,
            None => return Ok(E_INVALIDARG as u32 as u64),
        };
        if end > *capacity as u64 {
            let Some(grown) = end.checked_next_power_of_two()
                .and_then(|value| usize::try_from(value.max(256)).ok()) else {
                return Ok(E_OUTOFMEMORY as u32 as u64);
            };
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

fn malloc_object(state: &Arc<ServicesState>, address: u64) -> bool {
    let ext = ext(state);
    let Ok(canonical) = canonical_address(&ext, address) else { return false; };
    ext.objects
        .get(&canonical)
        .is_some_and(|object| object.kind == Kind::Malloc)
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
        "StreamCopyTo",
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
        "BufferByteAccessBuffer",
        "MallocAlloc",
        "MallocRealloc",
        "MallocFree",
        "MallocGetSize",
        "MallocDidAlloc",
        "MallocHeapMinimize",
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
                    let object = canonical_object_mut(&mut ext, args.rcx)?;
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
                    if args.r9 != 0 {
                        memory.write_u64(args.r9, next as u64).map_err(fault)?;
                    }
                    *position = next as u64;
                    Ok(0)
                }
                "StreamSetSize" => {
                    let mut ext = ext(&state);
                    if canonical_address(&ext,args.rcx).ok().is_some_and(|p|ext.readonly202.contains(&p)){return Ok(0x80030005);}
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Stream {
                        base,
                        capacity,
                        size,
                        ..
                    } = &mut object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let new_size = args.rdx;
                    if new_size > *capacity as u64 {
                        let Some(grown) = new_size.checked_next_power_of_two()
                            .and_then(|value| usize::try_from(value.max(256)).ok()) else {
                            return Ok(E_OUTOFMEMORY as u32 as u64);
                        };
                        match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
                            Ok(new_base) => {
                                *base = new_base;
                                *capacity = grown;
                            }
                            Err(_) => return Ok(E_OUTOFMEMORY as u32 as u64),
                        }
                    }
                    // IStream::SetSize does not change the seek pointer.
                    *size = new_size;
                    Ok(0)
                }
                "StreamCopyTo" => {
                    let written = args.get(4, memory).map_err(fault)?;
                    copy_stream_to(&state, memory, args.rcx, args.rdx, args.r8, args.r9, written)
                        .map(|hr| hr as u32 as u64)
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
                    let mut object_ext = ext(&state);
                    let object = object_mut(&mut object_ext, args.rcx)?;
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
                    if !object_ext
                        .objects
                        .get(&target)
                        .is_some_and(|target_object| supported(target_object.kind, &iid))
                    {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    }
                    drop(object_ext);
                    let Some(pointer) = interface_pointer(&state, memory, target, &iid)? else {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    };
                    if pointer == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    let mut target_ext = ext(&state);
                    let target_object = canonical_object_mut(&mut target_ext, target)?;
                    target_object.references = target_object
                        .references
                        .checked_add(1)
                        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                    drop(target_ext);
                    memory.write_u64(args.r8, pointer).map_err(fault)?;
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
                    let canonical = canonical_address(&ext, args.rcx)?;
                    let Some(object) = ext.objects.get(&canonical) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let iids: Vec<[u8; 16]> = match object.kind {
                        Kind::ActivationFactory => vec![IID_ACTIVATION_FACTORY, IID_BUFFER_FACTORY],
                        Kind::Buffer => vec![IID_BUFFER],
                        _ => return Ok(E_INVALIDARG as u32 as u64),
                    };
                    drop(ext);
                    let Some(heap) = super::com::task_heap(&state, memory) else {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    };
                    let bytes = 16 * iids.len();
                    let allocation = memory.map_heap_allocation(heap, bytes).unwrap_or(0);
                    if allocation == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    for (index, iid) in iids.iter().enumerate() {
                        memory
                            .write_bytes(allocation + (16 * index) as u64, iid)
                            .map_err(fault)?;
                    }
                    memory
                        .write_u32(args.rdx, iids.len() as u32)
                        .map_err(fault)?;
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
                "BufferByteAccessBuffer" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let ext = ext(&state);
                    let canonical = canonical_address(&ext, args.rcx)?;
                    let Some(object) = ext.objects.get(&canonical) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Buffer { base, .. } = object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    memory.write_u64(args.rdx, base).map_err(fault)?;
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
                "MallocAlloc" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    Ok(super::com::task_mem_alloc(&state, memory, args.rdx))
                }
                "MallocRealloc" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    super::com::task_mem_realloc(&state, memory, args.rdx, args.r8).map_err(fault)
                }
                "MallocFree" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    super::com::task_mem_free(&state, memory, args.rdx).map_err(fault)?;
                    Ok(0)
                }
                "MallocGetSize" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    if args.rdx == 0 {
                        return Ok(u64::MAX);
                    }
                    Ok(super::com::task_mem_size(&state, memory, args.rdx)
                        .map_or(u64::MAX, |size| size as u64))
                }
                "MallocDidAlloc" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    if args.rdx == 0 {
                        return Ok((-1i32) as u32 as u64);
                    }
                    Ok(u64::from(
                        super::com::task_mem_size(&state, memory, args.rdx).is_some(),
                    ))
                }
                "MallocHeapMinimize" => {
                    if !malloc_object(&state, args.rcx) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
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
        "StreamCopyTo",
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
        "BufferByteAccessBuffer",
        "MallocAlloc",
        "MallocRealloc",
        "MallocFree",
        "MallocGetSize",
        "MallocDidAlloc",
        "MallocHeapMinimize",
    ] {
        if let Some(index) = registry.service_index(MODULE, name) {
            methods.insert(name, trampolines.expose(index));
        }
    }
    ext(state).methods = Some(methods);
}


// PHOENIX 202: read-only snapshot of a guest-provisioned file. Never opens a host path.
pub(super) fn register_file_stream202(r:&mut ImportRegistry,s:&Arc<ServicesState>){
    let st=s.clone();let module="api-ms-win-shcore-stream-l1-1-0.dll";
    if r.binding(module,"SHCreateStreamOnFileW").is_some(){return;}
    r.register_with_status(module,"SHCreateStreamOnFileW",ServiceStatus::Partial,move |a,_,m|{
        if a.r8==0||a.rcx==0{return Ok(0x80070057);}m.check_write(a.r8,8).map_err(fault)?;m.write_u64(a.r8,0).map_err(fault)?;
        // Read-only, deny-none or deny-write sharing; no create, truncate or host I/O.
        if !matches!(a.rdx as u32,0x20|0x40){return Ok(0x80030001);}
        let mut units=Vec::new();let mut ended=false;for i in 0..32768u64{let Some(p)=a.rcx.checked_add(2*i)else{return Ok(0x80070057);};let v=m.read_u16(p).map_err(fault)?;if v==0{ended=true;break;}units.push(v);}if !ended{return Ok(0x80070057);}let Ok(path)=String::from_utf16(&units)else{return Ok(0x80070057);};
        let Some(data)=st.file_contents(&path)else{return Ok(0x80070002);};if data.len()>16*1024*1024{return Ok(0x8007000e);}
        let cap=data.len().max(1);let Ok(base)=m.map_heap_allocation(PROCESS_HEAP,cap)else{return Ok(0x8007000e);};if let Err(e)=m.write_bytes(base,&data){m.release_heap_allocation(PROCESS_HEAP,base);return Err(fault(e));}
        let obj=match allocate_object(&st,m,Kind::Stream,Data::Stream{base,capacity:cap,size:data.len() as u64,position:0,release_memory:true}){Ok(v) if v!=0=>v,Ok(_)=>{m.release_heap_allocation(PROCESS_HEAP,base);return Ok(0x8007000e);},Err(e)=>{m.release_heap_allocation(PROCESS_HEAP,base);return Err(e);}};
        ext(&st).readonly202.insert(obj);m.write_u64(a.r8,obj).map_err(fault)?;Ok(0)
    });
}

#[cfg(test)]
mod phoenix_com_v2_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    #[test]
    fn invalid_wait_output_does_not_consume_auto_reset_event() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        let teb = 0x300010000;
        // CREATE_EVENT_INITIAL_SET, without CREATE_EVENT_MANUAL_RESET.
        let handle = super::super::events::create_event_ex_typed(
            &state, teb, 0, 0, 2, 0x001f0003,
        ).unwrap();
        assert_ne!(handle, 0);
        memory.write_u64(0x10000, handle).unwrap();
        let mut context = ServiceContext { state: &state, teb, memory: &mut memory };
        let result = co_wait_for_multiple_handles(&mut context, 0, 0, 1, 0x10000, 0x20000);
        assert!(matches!(result, Err(ExitReason::MemoryFault(_))));
        assert!(matches!(co_wait_for_multiple_handles(
            &mut context, 0, 0, 1, 0x10000, 0x10008,
        ), Ok(S_OK)));
        assert_eq!(context.memory.read_u32(0x10008).unwrap(), 0);
        assert!(matches!(co_wait_for_multiple_handles(
            &mut context, 0, 0, 1, 0x10000, 0x10008,
        ), Ok(RPC_S_CALLPENDING)));
    }
}

#[cfg(test)]
mod phoenix_xvii_batch03_tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn setup() -> (Arc<ServicesState>, ImportRegistry, GuestMemory, u64) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        super::super::register_standard_services(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE).unwrap();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(create_stream_on_hglobal(&mut ctx, 0, true, 0x10000), Ok(S_OK));
        let stream = memory.read_u64(0x10000).unwrap();
        (state, registry, memory, stream)
    }

    fn call(registry: &ImportRegistry, memory: &mut GuestMemory, name: &str,
            stream: u64, arg: u64, origin: u64, out: u64) -> Result<u64, ExitReason> {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, stream);
        cpu.set(Register::Rdx, arg);
        cpu.set(Register::R8, origin);
        cpu.set(Register::R9, out);
        let service = registry.resolve(MODULE, &ImportName::Name(name.to_owned())).unwrap();
        (service.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
    }

    #[test]
    fn phoenix_xvii_batch03_size_preserves_position() {
        let (state, registry, mut memory, stream) = setup();
        assert_eq!(call(&registry, &mut memory, "StreamSeek", stream, 9, 0, 0), Ok(0));
        assert_eq!(call(&registry, &mut memory, "StreamSetSize", stream, 2, 0, 0), Ok(0));
        assert_eq!(stream_position(&state, stream), Some(9));
        assert_eq!(call(&registry, &mut memory, "StreamSetSize", stream, u64::MAX, 0, 0),
            Ok(E_OUTOFMEMORY as u32 as u64));
        assert_eq!(stream_position(&state, stream), Some(9));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch03_seek_fault_preserves_position() {
        let (state, registry, mut memory, stream) = setup();
        assert_eq!(call(&registry, &mut memory, "StreamSeek", stream, 5, 0, 0), Ok(0));
        assert!(call(&registry, &mut memory, "StreamSeek", stream, 9, 0, 0x20000).is_err());
        assert_eq!(stream_position(&state, stream), Some(5));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch03_unmarshal_fault_releases_stream() {
        let (state, _, mut memory, stream) = setup();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert!(co_get_interface_and_release_stream(&mut ctx, stream, 0x10010, 0x20000).is_err());
        assert!(object_data(&state, stream).is_none());
    }

    #[test]
    fn phoenix_xvii_batch03_stream_write_growth_does_not_overflow() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, i64::MAX as u64);
        assert_eq!(stream_write_bytes(&state, &mut memory, stream, &[1, 2]), E_OUTOFMEMORY);
        assert_eq!(call(&registry, &mut memory, "StreamWrite", stream, 0x10020, 2, 0),
            Ok(E_OUTOFMEMORY as u32 as u64));
        assert_eq!(stream_position(&state, stream), Some(i64::MAX as u64));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_empty_write_keeps_stream_size() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, 4096);
        assert_eq!(call(&registry, &mut memory, "StreamWrite", stream, 0, 0, 0x10020), Ok(0));
        assert_eq!(memory.read_u32(0x10020), Ok(0));
        assert_eq!(stream_position(&state, stream), Some(4096));
        let (_, data) = object_data(&state, stream).unwrap();
        assert!(matches!(data, Data::Stream { size: 0, .. }));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_stream_transfer_fault_is_nonmutating() {
        let (state, registry, mut memory, stream) = setup();
        memory.write_bytes(0x10020, b"abc").unwrap();
        assert!(call(&registry, &mut memory, "StreamWrite", stream, 0x10020, 3, 0x20000).is_err());
        assert_eq!(stream_position(&state, stream), Some(0));
        let (_, data) = object_data(&state, stream).unwrap();
        assert!(matches!(data, Data::Stream { size: 0, .. }));
        assert_eq!(call(&registry, &mut memory, "StreamWrite", stream, 0x20000, 3, 0),
            Ok(STG_E_INVALIDPOINTER as u32 as u64));
        assert_eq!(stream_position(&state, stream), Some(0));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch04_read_past_end_does_not_access_backing() {
        let (state, registry, mut memory, stream) = setup();
        stream_set_position(&state, stream, 4096);
        assert_eq!(call(&registry, &mut memory, "StreamRead", stream, 0x10020, 3, 0x10030), Ok(0));
        assert_eq!(memory.read_u32(0x10030), Ok(0));
        assert_eq!(stream_position(&state, stream), Some(4096));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_sequential_stream_identity() {
        let (state, registry, mut memory, stream) = setup();
        memory.write_bytes(0x10020, &IID_SEQUENTIAL_STREAM).unwrap();
        assert_eq!(call(&registry, &mut memory, "QueryInterface", stream, 0x10020, 0x10040, 0), Ok(0));
        assert_eq!(memory.read_u64(0x10040), Ok(stream));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(1));
        assert_eq!(release_object(&state, &mut memory, stream), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_copy_to_exact_bytes() {
        let (state, registry, mut memory, source) = setup();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(create_stream_on_hglobal(&mut ctx, 0, true, 0x10008), Ok(S_OK));
        let destination = memory.read_u64(0x10008).unwrap();
        assert_eq!(stream_write_bytes(&state, &mut memory, source, b"abcdef"), S_OK);
        assert_eq!(stream_write_bytes(&state, &mut memory, destination, b"xy"), S_OK);
        stream_set_position(&state, source, 2);
        // Exercise the real hidden Win64 vtable method, including fifth argument.
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, source);
        cpu.set(Register::Rdx, destination);
        cpu.set(Register::R8, 99);
        cpu.set(Register::R9, 0x10040);
        cpu.set(Register::Rsp, 0x10800);
        memory.write_u64(0x10828, 0x10048).unwrap();
        let service = registry.resolve(MODULE, &ImportName::Name("StreamCopyTo".to_owned())).unwrap();
        assert_eq!((service.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(0x10040), Ok(4));
        assert_eq!(memory.read_u64(0x10048), Ok(4));
        assert_eq!(stream_position(&state, source), Some(6));
        assert_eq!(stream_position(&state, destination), Some(6));
        assert_eq!(stream_read_bytes(&state, &mut memory, destination, 0, 6).unwrap(), b"xycdef".to_vec());
        assert_eq!(release_object(&state, &mut memory, source), Ok(0));
        assert_eq!(release_object(&state, &mut memory, destination), Ok(0));
    }

    #[test]
    fn phoenix_xvii_batch05_copy_refuses_bad_output_and_shared_backing() {
        let (state, _, mut memory, source) = setup();
        let mut ctx = ServiceContext { state: &state, teb: 1, memory: &mut memory };
        assert_eq!(create_stream_on_hglobal(&mut ctx, 0, true, 0x10008), Ok(S_OK));
        let destination = memory.read_u64(0x10008).unwrap();
        assert_eq!(stream_write_bytes(&state, &mut memory, source, b"abc"), S_OK);
        stream_set_position(&state, source, 0);
        assert!(copy_stream_to(&state, &mut memory, source, destination, 3, 0x20000, 0).is_err());
        assert_eq!(copy_stream_to(&state, &mut memory, source, source, 3, 0, 0), Ok(STG_E_INVALIDFUNCTION));
        assert_eq!(stream_position(&state, source), Some(0));
        assert_eq!(stream_position(&state, destination), Some(0));
        assert_eq!(copy_stream_to(&state, &mut memory, source, destination, 0, 0x10040, 0x10048), Ok(S_OK));
        assert_eq!(memory.read_u64(0x10040), Ok(0));
        assert_eq!(memory.read_u64(0x10048), Ok(0));
        assert_eq!(release_object(&state, &mut memory, source), Ok(0));
        assert_eq!(release_object(&state, &mut memory, destination), Ok(0));
    }
}
