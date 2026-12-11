// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded IMFAttributes / IMFMediaType / IMFSample fixtures for independently
//! authored programs: GUID, integer, double, string and blob attributes, COM
//! identity and lifetime, inherited sample attributes, a bounded sample buffer
//! list, a PCM wave source/resolver/reader and presentation duration. No
//! codecs, host COM, foreign-object interoperability or network streaming.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const MOD: &str = "xenora_mf_attributes.dll";
const DLL: &str = "mfplat.dll";
const E_POINTER: u64 = 0x80004003;
const E_NOINTERFACE: u64 = 0x80004002;
const E_NOTIMPL: u64 = 0x80004001;
const E_INVALIDARG: u64 = 0x80070057;
const E_OUTOFMEMORY: u64 = 0x8007000e;
const NOT_FOUND: u64 = 0xc00d36e6;
const INVALID_TYPE: u64 = 0xc00d36bd;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const ATTR: [u8; 16] = [
    0x21, 0xd9, 0xd2, 0x2c, 0x47, 0xc4, 0xa7, 0x44, 0xa1, 0x3c, 0x4a, 0xda, 0xbf, 0xc2, 0x47, 0xe3,
];
const MEDIA: [u8; 16] = [
    0xa8, 0x0f, 0xae, 0x44, 0x31, 0xea, 0x09, 0x41, 0x8d, 0x2e, 0x4c, 0xae, 0x49, 0x97, 0xc5, 0x55,
];
const MAJOR: [u8; 16] = [
    0x8e, 0xa1, 0xeb, 0x48, 0xc9, 0xf8, 0x87, 0x46, 0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f,
];
// Public COM order from mfobjects.idl; unimplemented slots are real E_NOTIMPL
// boundaries, not successful no-op methods. The two factories and the four
// PCM entry points count as imports. The Media Foundation witness in
// fixtures/pe/media-foundation exercises the implemented attribute, sample and
// reader paths; the remaining exports are documented boundaries.
const NAMES: [&str; 38] = [
    "QueryInterface",
    "AddRef",
    "Release",
    "GetItem",
    "GetItemType",
    "CompareItem",
    "Compare",
    "GetUINT32",
    "GetUINT64",
    "GetDouble",
    "GetGUID",
    "GetStringLength",
    "GetString",
    "GetAllocatedString",
    "GetBlobSize",
    "GetBlob",
    "GetAllocatedBlob",
    "GetUnknown",
    "SetItem",
    "DeleteItem",
    "DeleteAllItems",
    "SetUINT32",
    "SetUINT64",
    "SetDouble",
    "SetGUID",
    "SetString",
    "SetBlob",
    "SetUnknown",
    "LockStore",
    "UnlockStore",
    "GetCount",
    "GetItemByIndex",
    "CopyAllItems",
    "GetMajorType",
    "IsCompressedFormat",
    "IsEqual",
    "GetRepresentation",
    "FreeRepresentation",
];
const INSUFFICIENT_BUFFER: u64 = 0x8007_007a;
const ITEM_LIMIT: usize = 256;
const STRING_UNIT_LIMIT: usize = 4096;
const BLOB_BYTE_LIMIT: usize = 1024 * 1024;

/// The `PROPVARIANT` types this fixture stores: the integer and GUID forms of
/// the earlier pass, plus the double, string and blob forms of the public
/// `mfobjects.idl` contract. Unknown interface values stay an explicit
/// boundary because storing one would require a guest `AddRef` this fixture
/// cannot issue.
#[derive(Clone)]
enum Value {
    U32(u32),
    U64(u64),
    R8(f64),
    Guid([u8; 16]),
    Str(Vec<u16>),
    Blob(Vec<u8>),
}
impl Value {
    fn kind(&self) -> u32 {
        match self {
            Self::U32(_) => 19,
            Self::U64(_) => 21,
            Self::R8(_) => 5,
            Self::Guid(_) => 72,
            Self::Str(_) => 31,
            Self::Blob(_) => 65,
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::U32(a), Self::U32(b)) => a == b,
            (Self::U64(a), Self::U64(b)) => a == b,
            (Self::R8(a), Self::R8(b)) => a.to_bits() == b.to_bits(),
            (Self::Guid(a), Self::Guid(b)) => a == b,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Blob(a), Self::Blob(b)) => a == b,
            _ => false,
        }
    }
}
struct Object {
    refs: u32,
    media: bool,
    locks: u32,
    items: BTreeMap<[u8; 16], Value>,
}
#[derive(Default)]
struct State {
    objects: BTreeMap<u64, Object>,
}
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn guid(m: &GuestMemory, ptr: u64) -> Result<[u8; 16], ExitReason> {
    let mut g = [0; 16];
    m.read_bytes(ptr, &mut g).map_err(fault)?;
    Ok(g)
}
fn write_value(m: &mut GuestMemory, ptr: u64, value: &Value) -> Result<(), ExitReason> {
    match value {
        Value::U32(v) => m.write_u32(ptr, *v).map_err(fault),
        Value::U64(v) => m.write_u64(ptr, *v).map_err(fault),
        Value::R8(v) => m.write_bytes(ptr, &v.to_le_bytes()).map_err(fault),
        Value::Guid(v) => m.write_bytes(ptr, v).map_err(fault),
        Value::Str(_) | Value::Blob(_) => Err(LIMIT),
    }
}

/// Read a bounded UTF-16 string. A null pointer is `None`, and so is a string
/// that does not terminate inside the fixture limit.
fn read_wide(m: &GuestMemory, ptr: u64) -> Result<Option<Vec<u16>>, ExitReason> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for i in 0..STRING_UNIT_LIMIT {
        let at = ptr.checked_add(i as u64 * 2).ok_or(LIMIT)?;
        let mut b = [0; 2];
        m.read_bytes(at, &mut b).map_err(fault)?;
        let unit = u16::from_le_bytes(b);
        if unit == 0 {
            return Ok(Some(units));
        }
        units.push(unit);
    }
    Ok(None)
}

fn check_writable(m: &GuestMemory, ptr: u64, len: usize) -> Result<(), ExitReason> {
    m.validate_access(ptr, len, "write").map_err(fault)
}

/// Allocate from the guest task heap, the allocator `CoTaskMemFree` releases.
fn task_alloc(state: &super::ServicesState, m: &mut GuestMemory, bytes: usize) -> Option<u64> {
    let heap = super::com::task_heap(state, m)?;
    m.map_heap_allocation(heap, bytes.max(1)).ok()
}

/// Write one `PROPVARIANT` in the documented 24-byte x64 layout. String and
/// blob payloads go to the task heap, so `PropVariantClear` frees them.
fn write_propvariant(
    state: &super::ServicesState,
    m: &mut GuestMemory,
    ptr: u64,
    value: &Value,
) -> Result<u64, ExitReason> {
    if ptr == 0 {
        return Ok(E_POINTER);
    }
    check_writable(m, ptr, 24)?;
    m.write_bytes(ptr, &[0; 24]).map_err(fault)?;
    match value {
        Value::U32(v) => {
            m.write_u16(ptr, 19).map_err(fault)?;
            m.write_u32(ptr + 8, *v).map_err(fault)?;
        }
        Value::U64(v) => {
            m.write_u16(ptr, 21).map_err(fault)?;
            m.write_u64(ptr + 8, *v).map_err(fault)?;
        }
        Value::R8(v) => {
            m.write_u16(ptr, 5).map_err(fault)?;
            m.write_bytes(ptr + 8, &v.to_le_bytes()).map_err(fault)?;
        }
        Value::Guid(v) => {
            m.write_u16(ptr, 72).map_err(fault)?;
            m.write_bytes(ptr + 8, v).map_err(fault)?;
        }
        Value::Str(units) => {
            let bytes = (units.len() + 1) * 2;
            let Some(copy) = task_alloc(state, m, bytes) else {
                return Ok(E_OUTOFMEMORY);
            };
            let mut encoded = Vec::with_capacity(bytes);
            for unit in units {
                encoded.extend(unit.to_le_bytes());
            }
            encoded.extend(0u16.to_le_bytes());
            m.write_bytes(copy, &encoded).map_err(fault)?;
            m.write_u16(ptr, 31).map_err(fault)?;
            m.write_u64(ptr + 8, copy).map_err(fault)?;
        }
        Value::Blob(bytes) => {
            let Some(copy) = task_alloc(state, m, bytes.len()) else {
                return Ok(E_OUTOFMEMORY);
            };
            m.write_bytes(copy, bytes).map_err(fault)?;
            m.write_u16(ptr, 65).map_err(fault)?;
            m.write_u32(ptr + 8, bytes.len() as u32).map_err(fault)?;
            m.write_u64(ptr + 16, copy).map_err(fault)?;
        }
    }
    Ok(0)
}

/// Read a `PROPVARIANT` this fixture stores. `None` means a null pointer or a
/// type outside the stored set; callers answer the latter with `INVALID_TYPE`.
fn read_propvariant(m: &GuestMemory, ptr: u64) -> Result<Option<Value>, ExitReason> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut vt = [0; 2];
    m.read_bytes(ptr, &mut vt).map_err(fault)?;
    Ok(match u16::from_le_bytes(vt) {
        19 => Some(Value::U32(m.read_u32(ptr + 8).map_err(fault)?)),
        21 => Some(Value::U64(m.read_u64(ptr + 8).map_err(fault)?)),
        5 => {
            let mut b = [0; 8];
            m.read_bytes(ptr + 8, &mut b).map_err(fault)?;
            Some(Value::R8(f64::from_le_bytes(b)))
        }
        72 => {
            let mut b = [0; 16];
            m.read_bytes(ptr + 8, &mut b).map_err(fault)?;
            Some(Value::Guid(b))
        }
        31 => {
            let text = m.read_u64(ptr + 8).map_err(fault)?;
            read_wide(m, text)?.map(Value::Str)
        }
        65 => {
            let len = m.read_u32(ptr + 8).map_err(fault)? as usize;
            if len > BLOB_BYTE_LIMIT {
                return Ok(None);
            }
            let data = m.read_u64(ptr + 16).map_err(fault)?;
            if len == 0 {
                Some(Value::Blob(Vec::new()))
            } else if data == 0 {
                None
            } else {
                let mut bytes = vec![0; len];
                m.read_bytes(data, &mut bytes).map_err(fault)?;
                Some(Value::Blob(bytes))
            }
        }
        _ => None,
    })
}

fn set_item(
    items: &mut BTreeMap<[u8; 16], Value>,
    key: [u8; 16],
    value: Value,
) -> Result<u64, ExitReason> {
    if !items.contains_key(&key) && items.len() >= ITEM_LIMIT {
        return Ok(E_OUTOFMEMORY);
    }
    items.insert(key, value);
    Ok(0)
}

/// The documented four match modes of `IMFAttributes::Compare`.
fn compare_items(
    ours: &BTreeMap<[u8; 16], Value>,
    theirs: &BTreeMap<[u8; 16], Value>,
    mode: u32,
) -> Option<bool> {
    let contained = |left: &BTreeMap<[u8; 16], Value>, right: &BTreeMap<[u8; 16], Value>| {
        left.iter()
            .all(|(key, value)| right.get(key).is_some_and(|other| value.same(other)))
    };
    Some(match mode {
        0 => contained(ours, theirs),
        1 => contained(theirs, ours),
        2 => ours
            .iter()
            .all(|(key, value)| theirs.get(key).is_none_or(|other| value.same(other))),
        3 => {
            if ours.len() <= theirs.len() {
                contained(ours, theirs)
            } else {
                contained(theirs, ours)
            }
        }
        _ => return None,
    })
}

/// The public `IMFAttributes` method bodies, shared by attribute objects and
/// by the attributes a sample inherits. Slots 0..=2, 6, 32, 33 and 35 need
/// object identity and stay with their owners.
fn attr_method(
    state: &super::ServicesState,
    m: &mut GuestMemory,
    a: &Win64Args,
    slot: usize,
    items: &mut BTreeMap<[u8; 16], Value>,
    locks: &mut u32,
    media: bool,
) -> Result<u64, ExitReason> {
    match slot {
        3 => {
            let key = guid(m, a.rdx)?;
            let Some(value) = items.get(&key) else {
                return Ok(NOT_FOUND);
            };
            write_propvariant(state, m, a.r8, value)
        }
        4 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(value) = items.get(&key) else {
                return Ok(NOT_FOUND);
            };
            m.write_u32(a.r8, value.kind()).map_err(fault)?;
            Ok(0)
        }
        5 => {
            if a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(theirs) = read_propvariant(m, a.r8)? else {
                return Ok(INVALID_TYPE);
            };
            let Some(ours) = items.get(&key) else {
                return Ok(NOT_FOUND);
            };
            let equal = ours.same(&theirs);
            m.write_u32(a.r9, u32::from(equal)).map_err(fault)?;
            Ok(0)
        }
        7 | 8 | 9 | 10 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(value) = items.get(&key) else {
                return Ok(NOT_FOUND);
            };
            if !matches!(
                (slot, value),
                (7, Value::U32(_)) | (8, Value::U64(_)) | (9, Value::R8(_)) | (10, Value::Guid(_))
            ) {
                return Ok(INVALID_TYPE);
            }
            match value {
                Value::U32(v) => m.write_u32(a.r8, *v).map_err(fault)?,
                Value::U64(v) => m.write_u64(a.r8, *v).map_err(fault)?,
                Value::R8(v) => m.write_bytes(a.r8, &v.to_le_bytes()).map_err(fault)?,
                Value::Guid(v) => m.write_bytes(a.r8, v).map_err(fault)?,
                _ => unreachable!("guarded by the type match"),
            }
            Ok(0)
        }
        11 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(Value::Str(units)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            m.write_u32(a.r8, units.len() as u32).map_err(fault)?;
            Ok(0)
        }
        12 => {
            if a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(Value::Str(units)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            let capacity = a.r8 as u32 as usize;
            if capacity < units.len() + 1 {
                return Ok(INSUFFICIENT_BUFFER);
            }
            check_writable(m, a.r9, (units.len() + 1) * 2)?;
            let mut encoded = Vec::with_capacity((units.len() + 1) * 2);
            for unit in units {
                encoded.extend(unit.to_le_bytes());
            }
            encoded.extend(0u16.to_le_bytes());
            m.write_bytes(a.r9, &encoded).map_err(fault)?;
            let length_out = a.get(4, m).map_err(fault)?;
            if length_out != 0 {
                m.write_u32(length_out, units.len() as u32).map_err(fault)?;
            }
            Ok(0)
        }
        13 => {
            if a.r8 == 0 || a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(Value::Str(units)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            let bytes = (units.len() + 1) * 2;
            let Some(copy) = task_alloc(state, m, bytes) else {
                return Ok(E_OUTOFMEMORY);
            };
            let mut encoded = Vec::with_capacity(bytes);
            for unit in units {
                encoded.extend(unit.to_le_bytes());
            }
            encoded.extend(0u16.to_le_bytes());
            m.write_bytes(copy, &encoded).map_err(fault)?;
            m.write_u64(a.r8, copy).map_err(fault)?;
            m.write_u32(a.r9, units.len() as u32).map_err(fault)?;
            Ok(0)
        }
        14 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(Value::Blob(bytes)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            m.write_u32(a.r8, bytes.len() as u32).map_err(fault)?;
            Ok(0)
        }
        15 => {
            let key = guid(m, a.rdx)?;
            let Some(Value::Blob(bytes)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            let size = bytes.len() as u32;
            let size_out = a.get(4, m).map_err(fault)?;
            if size_out != 0 {
                m.write_u32(size_out, size).map_err(fault)?;
            }
            if a.r9 != 0 {
                if a.r8 < u64::from(size) {
                    return Ok(E_INVALIDARG);
                }
                check_writable(m, a.r9, bytes.len())?;
                m.write_bytes(a.r9, bytes).map_err(fault)?;
            }
            Ok(0)
        }
        16 => {
            if a.r8 == 0 || a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let Some(Value::Blob(bytes)) = items.get(&key) else {
                return Ok(if items.contains_key(&key) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            let Some(copy) = task_alloc(state, m, bytes.len()) else {
                return Ok(E_OUTOFMEMORY);
            };
            m.write_bytes(copy, bytes).map_err(fault)?;
            m.write_u64(a.r8, copy).map_err(fault)?;
            m.write_u32(a.r9, bytes.len() as u32).map_err(fault)?;
            Ok(0)
        }
        17 => {
            // Holding an arbitrary COM pointer would require a guest AddRef
            // this fixture cannot issue; the documented error stays.
            if a.r9 == 0 {
                return Ok(E_POINTER);
            }
            m.write_u64(a.r9, 0).map_err(fault)?;
            Ok(E_NOTIMPL)
        }
        18 => {
            let key = guid(m, a.rdx)?;
            let Some(value) = read_propvariant(m, a.r8)? else {
                if a.r8 == 0 {
                    return Ok(E_POINTER);
                }
                return Ok(INVALID_TYPE);
            };
            set_item(items, key, value)
        }
        19 => {
            let key = guid(m, a.rdx)?;
            items.remove(&key);
            Ok(0)
        }
        20 => {
            items.clear();
            Ok(0)
        }
        21 => {
            let key = guid(m, a.rdx)?;
            set_item(items, key, Value::U32(a.r8 as u32))
        }
        22 => {
            let key = guid(m, a.rdx)?;
            set_item(items, key, Value::U64(a.r8))
        }
        23 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            let mut b = [0; 8];
            m.read_bytes(a.r8, &mut b).map_err(fault)?;
            set_item(items, key, Value::R8(f64::from_le_bytes(b)))
        }
        24 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let key = guid(m, a.rdx)?;
            set_item(items, key, Value::Guid(guid(m, a.r8)?))
        }
        25 => {
            let key = guid(m, a.rdx)?;
            let Some(units) = read_wide(m, a.r8)? else {
                return Ok(if a.r8 == 0 { E_POINTER } else { E_INVALIDARG });
            };
            set_item(items, key, Value::Str(units))
        }
        26 => {
            let key = guid(m, a.rdx)?;
            let len = a.r9 as u32 as usize;
            if len > BLOB_BYTE_LIMIT {
                return Ok(E_INVALIDARG);
            }
            if len == 0 {
                return set_item(items, key, Value::Blob(Vec::new()));
            }
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let mut bytes = vec![0; len];
            m.read_bytes(a.r8, &mut bytes).map_err(fault)?;
            set_item(items, key, Value::Blob(bytes))
        }
        27 => {
            // Storing an unknown would need a guest AddRef; the documented
            // boundary refuses it after validating the interface pointer.
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            Ok(E_NOTIMPL)
        }
        28 => {
            *locks = locks.checked_add(1).ok_or(LIMIT)?;
            Ok(0)
        }
        29 => {
            if *locks == 0 {
                return Ok(E_INVALIDARG);
            }
            *locks -= 1;
            Ok(0)
        }
        30 => {
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            m.write_u32(a.rdx, items.len() as u32).map_err(fault)?;
            Ok(0)
        }
        31 => {
            if a.r9 != 0 {
                // The fixture returns the key only; a PROPVARIANT out is an
                // explicit boundary.
                return Ok(E_NOTIMPL);
            }
            let Some((key, _)) = items.iter().nth(a.rdx as u32 as usize) else {
                return Ok(E_INVALIDARG);
            };
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            m.write_bytes(a.r8, key).map_err(fault)?;
            Ok(0)
        }
        34 => {
            if !media {
                return Ok(E_NOTIMPL);
            }
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let Some(Value::Guid(major)) = items.get(&MAJOR) else {
                return Ok(if items.contains_key(&MAJOR) {
                    INVALID_TYPE
                } else {
                    NOT_FOUND
                });
            };
            if *major != pcm::AUDIO {
                return Ok(INVALID_TYPE);
            }
            let compressed = match items.get(&pcm::SUBTYPE) {
                Some(Value::Guid(subtype)) => *subtype != pcm::PCM,
                Some(_) => return Ok(INVALID_TYPE),
                None => return Ok(NOT_FOUND),
            };
            m.write_u32(a.rdx, u32::from(compressed)).map_err(fault)?;
            Ok(0)
        }
        36 => {
            // The representation GUIDs of `mfobjects.idl` are not modelled;
            // the out pointer is cleared and the call is an explicit boundary.
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            m.write_u64(a.r8, 0).map_err(fault)?;
            Ok(E_NOTIMPL)
        }
        37 => {
            // Nothing was ever handed out, so only a null representation is
            // accepted; any other pointer did not come from this fixture.
            if a.r8 == 0 { Ok(0) } else { Ok(E_INVALIDARG) }
        }
        _ => Ok(E_NOTIMPL),
    }
}

fn method(
    state: &mut State,
    runtime: &super::ServicesState,
    m: &mut GuestMemory,
    a: &Win64Args,
    slot: usize,
    object: u64,
) -> Result<u64, ExitReason> {
    match slot {
        0 => {
            if a.r8 == 0 {
                return Ok(E_POINTER);
            };
            m.write_u64(a.r8, 0).map_err(fault)?;
            let id = guid(m, a.rdx)?;
            let o = state.objects.get_mut(&object).ok_or(LIMIT)?;
            if id != UNKNOWN && id != ATTR && !(o.media && id == MEDIA) {
                return Ok(E_NOINTERFACE);
            };
            let next = o.refs.checked_add(1).ok_or(LIMIT)?;
            m.write_u64(a.r8, object).map_err(fault)?;
            o.refs = next;
            Ok(0)
        }
        1 => {
            let o = state.objects.get_mut(&object).ok_or(LIMIT)?;
            o.refs = o.refs.checked_add(1).ok_or(LIMIT)?;
            Ok(u64::from(o.refs))
        }
        2 => {
            let o = state.objects.get_mut(&object).ok_or(LIMIT)?;
            o.refs = o.refs.checked_sub(1).ok_or(LIMIT)?;
            let left = o.refs;
            if left == 0 {
                if !m.release_heap_allocation(PROCESS_HEAP, object) {
                    return Err(LIMIT);
                };
                state.objects.remove(&object);
            }
            Ok(u64::from(left))
        }
        6 => {
            if a.r9 == 0 {
                return Ok(E_POINTER);
            }
            let ours = &state.objects.get(&object).ok_or(LIMIT)?.items;
            let Some(theirs) = state.objects.get(&a.rdx) else {
                return Ok(E_INVALIDARG);
            };
            let Some(result) = compare_items(ours, &theirs.items, a.r8 as u32) else {
                return Ok(E_INVALIDARG);
            };
            m.write_u32(a.r9, u32::from(result)).map_err(fault)?;
            Ok(0)
        }
        32 => {
            if object == a.rdx {
                return Ok(0);
            }
            let items = state.objects.get(&object).ok_or(LIMIT)?.items.clone();
            let Some(dest) = state.objects.get_mut(&a.rdx) else {
                return Ok(E_INVALIDARG);
            };
            if dest.items.len()
                + items
                    .keys()
                    .filter(|key| !dest.items.contains_key(*key))
                    .count()
                > ITEM_LIMIT
            {
                return Ok(E_OUTOFMEMORY);
            }
            dest.items.extend(items);
            Ok(0)
        }
        33 => {
            let o = state.objects.get(&object).ok_or(LIMIT)?;
            if !o.media {
                return Ok(E_NOTIMPL);
            }
            if a.rdx == 0 {
                return Ok(E_POINTER);
            }
            let Some(value) = o.items.get(&MAJOR) else {
                return Ok(NOT_FOUND);
            };
            if !matches!(value, Value::Guid(_)) {
                return Ok(INVALID_TYPE);
            }
            write_value(m, a.rdx, value)?;
            Ok(0)
        }
        35 => {
            let o = state.objects.get(&object).ok_or(LIMIT)?;
            if !o.media {
                return Ok(E_NOTIMPL);
            }
            let Some(theirs) = state.objects.get(&a.rdx) else {
                return Ok(E_INVALIDARG);
            };
            if !theirs.media {
                return Ok(INVALID_TYPE);
            }
            if a.r8 == 0 {
                return Ok(E_POINTER);
            }
            let equal = o.items.len() == theirs.items.len()
                && o.items.iter().all(|(key, value)| {
                    theirs.items.get(key).is_some_and(|other| value.same(other))
                });
            m.write_u32(a.r8, u32::from(equal)).map_err(fault)?;
            Ok(0)
        }
        _ => {
            let o = state.objects.get_mut(&object).ok_or(LIMIT)?;
            attr_method(runtime, m, a, slot, &mut o.items, &mut o.locks, o.media)
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry, runtime: &Arc<super::ServicesState>) {
    let state = Arc::new(Mutex::new(State::default()));
    let owner = Arc::clone(runtime);
    for (slot, name) in NAMES.iter().enumerate() {
        let s = Arc::clone(&state);
        let owner = Arc::clone(&owner);
        // Every method either implements the documented part or validates its
        // arguments and answers with the documented boundary code; none is a
        // bare not-implemented import.
        registry.register_with_status(MOD, name, ServiceStatus::Partial, move |a, cpu, m| {
            if slot == 23 {
                // SetDouble takes the value in XMM2 by position (this, key, double).
                let key = guid(m, a.rdx)?;
                let mut state = s.lock().expect("MF attribute objects");
                let object = state.objects.get_mut(&a.rcx).ok_or(LIMIT)?;
                let value = Value::R8(f64::from_bits(cpu.xmm[2] as u64));
                return set_item(&mut object.items, key, value);
            }
            method(
                &mut s.lock().expect("MF attribute objects"),
                &owner,
                m,
                a,
                slot,
                a.rcx,
            )
        });
    }
    let tramp = registry.dynamic_trampolines();
    let methods = NAMES.map(|name| {
        tramp.expose(
            registry
                .service_index(MOD, name)
                .expect("MF attribute method"),
        )
    });
    for (symbol, media) in [("MFCreateAttributes", false), ("MFCreateMediaType", true)] {
        let s = Arc::clone(&state);
        registry.register_with_status(DLL, symbol, ServiceStatus::Partial, move |a, _, m| {
            if a.rcx == 0 {
                return Ok(E_POINTER);
            };
            m.write_u64(a.rcx, 0).map_err(fault)?;
            if !media && a.rdx as u32 > 256 {
                return Ok(E_OUTOFMEMORY);
            };
            let mut state = s.lock().expect("MF attribute objects");
            if state.objects.len() >= 128 {
                return Ok(E_OUTOFMEMORY);
            };
            let count = if media { 38 } else { 33 };
            let address = match m.map_heap_allocation(PROCESS_HEAP, 8 + count * 8) {
                Ok(p) => p,
                Err(_) => return Ok(E_OUTOFMEMORY),
            };
            let mut bytes = Vec::with_capacity(8 + count * 8);
            bytes.extend((address + 8).to_le_bytes());
            for method in &methods[..count] {
                bytes.extend(method.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(address, &bytes) {
                m.release_heap_allocation(PROCESS_HEAP, address);
                return Err(fault(e));
            }
            if let Err(e) = m.write_u64(a.rcx, address) {
                m.release_heap_allocation(PROCESS_HEAP, address);
                return Err(fault(e));
            }
            state.objects.insert(
                address,
                Object {
                    refs: 1,
                    media,
                    locks: 0,
                    items: BTreeMap::new(),
                },
            );
            Ok(0)
        });
    }
    pcm::register(registry, state, methods, runtime);
}

// Wave 15: public Media Foundation COM layouts, PCM RIFF/WAVE only.
// See public mfidl.idl, mfreadwrite.idl, mfobjects.idl and mfapi.h.
mod pcm {
    use super::*;
    use crate::imports::Win64Args;
    use std::sync::atomic::{AtomicBool, Ordering};
    const PCM_MOD: &str = "xenora_mf_pcm.dll";
    const E_STREAM: u64 = 0xc00d36b3;
    const E_REQUEST: u64 = 0xc00d36b2;
    const E_TYPE: u64 = 0xc00d36b4;
    const E_MORE: u64 = 0xc00d36b9;
    const E_SCHEME: u64 = 0xc00d36c3;
    const E_FORMAT: u64 = 0xc00d36c4;
    const E_SHUTDOWN: u64 = 0xc00d3e85;
    const RESOLVER: [u8; 16] = [
        0x2d, 0xa3, 0xe5, 0xfb, 0x97, 0xa4, 0x61, 0x4b, 0xbb, 0x85, 0x97, 0xb1, 0xa8, 0x48, 0xa6,
        0xe3,
    ];
    const SOURCE: [u8; 16] = [
        0x8d, 0x80, 0x9a, 0x27, 0xc7, 0xae, 0xc8, 0x40, 0x9c, 0x6b, 0xa6, 0xb4, 0x92, 0xc7, 0x8a,
        0x66,
    ];
    const READER: [u8; 16] = [
        0xf2, 0x66, 0xae, 0x70, 0x09, 0xc8, 0x4f, 0x4e, 0x89, 0x15, 0xbd, 0xcb, 0x40, 0x6b, 0x79,
        0x93,
    ];
    const SAMPLE: [u8; 16] = [
        0xf2, 0x00, 0x0a, 0xc4, 0x3a, 0xb9, 0x80, 0x4d, 0xae, 0x8c, 0x5a, 0x1c, 0x63, 0x4f, 0x58,
        0xe4,
    ];
    const BUFFER: [u8; 16] = [
        0x93, 0xa5, 0x5f, 0x04, 0x99, 0x87, 0xb8, 0x42, 0xbc, 0x8d, 0x89, 0x68, 0xc6, 0x45, 0x35,
        0x07,
    ];
    pub(super) const SUBTYPE: [u8; 16] = [
        0x9a, 0x4c, 0xe3, 0xf7, 0xe8, 0x42, 0x14, 0x47, 0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35,
        0xe5,
    ];
    /// `MF_PD_DURATION` 6c990d33-bb8e-477a-8598-0d5d96fcd88a (public mfidl.idl).
    const PD_DURATION: [u8; 16] = [
        0x33, 0x0d, 0x99, 0x6c, 0x8e, 0xbb, 0x7a, 0x47, 0x85, 0x98, 0x0d, 0x5d, 0x96, 0xfc, 0xd8,
        0x8a,
    ];
    pub(super) const AUDIO: [u8; 16] = [
        0x61, 0x75, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ];
    pub(super) const PCM: [u8; 16] = [
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ];
    const CHANNELS: [u8; 16] = [
        0xf5, 0x8b, 0xe4, 0x37, 0x5e, 0x64, 0x5b, 0x4c, 0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69,
        0x6a,
    ];
    const RATE: [u8; 16] = [
        0xe7, 0xea, 0xae, 0x5f, 0x90, 0x02, 0x31, 0x4c, 0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d,
        0xba,
    ];
    const AVG: [u8; 16] = [
        0xc8, 0x75, 0xab, 0x1a, 0xef, 0xcf, 0x1c, 0x45, 0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17,
        0x31,
    ];
    const ALIGN: [u8; 16] = [
        0x30, 0xe2, 0x2d, 0x32, 0xeb, 0x9e, 0xbd, 0x43, 0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54,
        0x1d,
    ];
    const BITS: [u8; 16] = [
        0x7f, 0xb5, 0xde, 0xf2, 0xfa, 0x40, 0x64, 0x47, 0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6,
        0x69,
    ];
    const RES_NAMES: &[&str] = &[
        "ResolverQuery",
        "ResolverAddRef",
        "ResolverRelease",
        "CreateObjectFromURL",
        "ResolverFromByteStream",
        "ResolverBeginURL",
        "ResolverEndURL",
        "ResolverBeginStream",
        "ResolverEndStream",
        "ResolverCancel",
    ];
    const SRC_NAMES: &[&str] = &[
        "SourceQuery",
        "SourceAddRef",
        "SourceRelease",
        "SourceGetEvent",
        "SourceBeginEvent",
        "SourceEndEvent",
        "SourceQueueEvent",
        "SourceCharacteristics",
        "SourcePresentation",
        "SourceStart",
        "SourceStop",
        "SourcePause",
        "SourceShutdown",
    ];
    const RD_NAMES: &[&str] = &[
        "ReaderQuery",
        "ReaderAddRef",
        "ReaderRelease",
        "GetStreamSelection",
        "SetStreamSelection",
        "GetNativeMediaType",
        "GetCurrentMediaType",
        "SetCurrentMediaType",
        "SetCurrentPosition",
        "ReadSample",
        "ReaderFlush",
        "ReaderService",
        "ReaderPresentation",
    ];
    const BF_NAMES: &[&str] = &[
        "BufferQuery",
        "BufferAddRef",
        "BufferRelease",
        "BufferLock",
        "BufferUnlock",
        "BufferGetLength",
        "BufferSetLength",
        "BufferGetMaxLength",
    ];
    const SP_EXTRA: &[&str] = &[
        "SampleGetFlags",
        "SampleSetFlags",
        "SampleGetTime",
        "SampleSetTime",
        "SampleGetDuration",
        "SampleSetDuration",
        "SampleGetBufferCount",
        "SampleGetBufferByIndex",
        "SampleContiguous",
        "SampleAddBuffer",
        "SampleRemoveBuffer",
        "SampleRemoveAll",
        "SampleGetTotalLength",
        "SampleCopyToBuffer",
    ];
    #[derive(Debug)]
    struct Wave {
        channels: u32,
        rate: u32,
        bits: u32,
        align: u32,
        bytes: Vec<u8>,
        shutdown: AtomicBool,
    }
    impl Wave {
        fn parse(input: &[u8]) -> Option<Self> {
            if input.len() < 12
                || input.len() > 4 * 1024 * 1024
                || &input[..4] != b"RIFF"
                || &input[8..12] != b"WAVE"
            {
                return None;
            }
            let le16 = |i: usize| {
                Some(u16::from_le_bytes(
                    input.get(i..i.checked_add(2)?)?.try_into().ok()?,
                ))
            };
            let le32 = |i: usize| {
                Some(u32::from_le_bytes(
                    input.get(i..i.checked_add(4)?)?.try_into().ok()?,
                ))
            };
            let end = (le32(4)? as usize).checked_add(8)?;
            if end > input.len() || end < 12 {
                return None;
            }
            let mut cursor = 12;
            let mut format = None;
            let mut data = None;
            while cursor < end {
                if cursor + 8 > end {
                    return None;
                }
                let n = le32(cursor + 4)? as usize;
                let start = cursor + 8;
                let stop = start.checked_add(n)?;
                if stop > end {
                    return None;
                }
                match &input[cursor..cursor + 4] {
                    b"fmt " => {
                        if n < 16 || format.is_some() || le16(start)? != 1 {
                            return None;
                        }
                        let c = u32::from(le16(start + 2)?);
                        let r = le32(start + 4)?;
                        let a = u32::from(le16(start + 12)?);
                        let b = u32::from(le16(start + 14)?);
                        if !(1..=2).contains(&c)
                            || !(8000..=192000).contains(&r)
                            || !matches!(b, 8 | 16 | 24 | 32)
                            || a != c * (b / 8)
                            || le32(start + 8)? != r * a
                        {
                            return None;
                        }
                        format = Some((c, r, b, a));
                    }
                    b"data" => {
                        if data.is_some() {
                            return None;
                        }
                        data = Some(&input[start..stop]);
                    }
                    _ => {}
                }
                cursor = stop.checked_add(n & 1)?;
                if cursor > end {
                    return None;
                }
            }
            let (channels, rate, bits, align) = format?;
            let data = data?;
            if data.len() % align as usize != 0 {
                return None;
            }
            Some(Self {
                channels,
                rate,
                bits,
                align,
                bytes: data.to_vec(),
                shutdown: AtomicBool::new(false),
            })
        }
        fn time(&self, offset: usize) -> u64 {
            (offset as u64 / u64::from(self.align)) * 10_000_000 / u64::from(self.rate)
        }
        fn attributes(&self) -> BTreeMap<[u8; 16], Value> {
            BTreeMap::from([
                (MAJOR, Value::Guid(AUDIO)),
                (SUBTYPE, Value::Guid(PCM)),
                (CHANNELS, Value::U32(self.channels)),
                (RATE, Value::U32(self.rate)),
                (AVG, Value::U32(self.rate * self.align)),
                (ALIGN, Value::U32(self.align)),
                (BITS, Value::U32(self.bits)),
            ])
        }
    }
    enum Kind {
        Resolver,
        Source(Arc<Wave>),
        Reader {
            wave: Arc<Wave>,
            pos: usize,
            selected: bool,
        },
        Sample {
            buffers: Vec<u64>,
            time: u64,
            duration: u64,
            flags: u32,
            items: BTreeMap<[u8; 16], Value>,
            locks: u32,
        },
        Buffer {
            data: u64,
            max: u32,
            len: u32,
            locks: u32,
        },
    }
    struct PObj {
        refs: u32,
        kind: Kind,
    }
    #[derive(Default)]
    struct PState {
        objects: BTreeMap<u64, PObj>,
    }
    fn alloc(m: &mut GuestMemory, methods: &[u64]) -> Result<u64, ExitReason> {
        let p = m
            .map_heap_allocation(PROCESS_HEAP, 8 + methods.len() * 8)
            .map_err(fault)?;
        let mut b = Vec::with_capacity(8 + methods.len() * 8);
        b.extend((p + 8).to_le_bytes());
        for v in methods {
            b.extend(v.to_le_bytes())
        }
        if let Err(e) = m.write_bytes(p, &b) {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(fault(e));
        }
        Ok(p)
    }
    fn insert(
        s: &mut PState,
        m: &mut GuestMemory,
        table: &[u64],
        kind: Kind,
    ) -> Result<u64, ExitReason> {
        if s.objects.len() >= 128 {
            return Err(LIMIT);
        }
        let p = alloc(m, table)?;
        s.objects.insert(p, PObj { refs: 1, kind });
        Ok(p)
    }
    fn add(s: &mut PState, p: u64) -> Result<u64, ExitReason> {
        let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
        o.refs = o.refs.checked_add(1).ok_or(LIMIT)?;
        Ok(o.refs.into())
    }
    fn release(s: &mut PState, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
        let o = s.objects.get_mut(&p).ok_or(LIMIT)?;
        o.refs = o.refs.checked_sub(1).ok_or(LIMIT)?;
        let n = o.refs;
        if n == 0 {
            let o = s.objects.remove(&p).ok_or(LIMIT)?;
            match o.kind {
                Kind::Sample { buffers, .. } => {
                    for buffer in buffers {
                        release(s, m, buffer)?;
                    }
                }
                Kind::Buffer { data, .. } => {
                    if !m.release_heap_allocation(PROCESS_HEAP, data) {
                        return Err(LIMIT);
                    }
                }
                Kind::Reader { wave, .. } => wave.shutdown.store(true, Ordering::Relaxed),
                _ => {}
            }
            if !m.release_heap_allocation(PROCESS_HEAP, p) {
                return Err(LIMIT);
            }
        }
        Ok(n.into())
    }
    fn q(
        s: &mut PState,
        m: &mut GuestMemory,
        p: u64,
        id: u64,
        out: u64,
    ) -> Result<u64, ExitReason> {
        if out == 0 {
            return Ok(E_POINTER);
        }
        m.write_u64(out, 0).map_err(fault)?;
        let id = guid(m, id)?;
        let expected = match &s.objects.get(&p).ok_or(LIMIT)?.kind {
            Kind::Resolver => RESOLVER,
            Kind::Source(_) => SOURCE,
            Kind::Reader { .. } => READER,
            Kind::Sample { .. } => SAMPLE,
            Kind::Buffer { .. } => BUFFER,
        };
        if id != UNKNOWN && id != expected && !(expected == SAMPLE && id == ATTR) {
            return Ok(E_NOINTERFACE);
        }
        add(s, p)?;
        m.write_u64(out, p).map_err(fault)?;
        Ok(0)
    }
    fn check(m: &GuestMemory, p: u64, n: usize) -> Result<(), ExitReason> {
        m.validate_access(p, n, "write").map_err(fault)
    }
    fn w32(m: &mut GuestMemory, p: u64, v: u32) -> Result<(), ExitReason> {
        if p != 0 {
            m.write_u32(p, v).map_err(fault)?
        }
        Ok(())
    }
    fn w64(m: &mut GuestMemory, p: u64, v: u64) -> Result<(), ExitReason> {
        if p != 0 {
            m.write_u64(p, v).map_err(fault)?
        }
        Ok(())
    }
    fn wide(m: &GuestMemory, p: u64) -> Result<Option<String>, ExitReason> {
        if p == 0 {
            return Ok(None);
        }
        let mut units = Vec::new();
        for i in 0..1024u64 {
            let at = p.checked_add(i * 2).ok_or(LIMIT)?;
            let mut b = [0; 2];
            m.read_bytes(at, &mut b).map_err(fault)?;
            let u = u16::from_le_bytes(b);
            if u == 0 {
                return Ok(String::from_utf16(&units).ok());
            }
            units.push(u)
        }
        Ok(None)
    }
    fn arg(a: &Win64Args, m: &GuestMemory, i: usize) -> Result<u64, ExitReason> {
        a.get(i, m).map_err(fault)
    }
    fn stream(i: u32, all: bool) -> bool {
        matches!(i, 0 | 0xfffffffd) || (all && i == 0xfffffffe)
    }
    fn tables(
        registry: &mut ImportRegistry,
        names: &[&str],
        implemented: &[usize],
        state: &Arc<Mutex<PState>>,
        f: impl Fn(
            &mut PState,
            &Win64Args,
            &crate::cpu::CpuState,
            &mut GuestMemory,
            usize,
        ) -> Result<u64, ExitReason>
        + Send
        + Sync
        + 'static,
    ) -> Vec<u64> {
        let f = Arc::new(f);
        for (i, name) in names.iter().enumerate() {
            let s = Arc::clone(state);
            let f = Arc::clone(&f);
            registry.register_with_status(
                PCM_MOD,
                name,
                if i < 3 || implemented.contains(&i) {
                    ServiceStatus::Partial
                } else {
                    ServiceStatus::Stub
                },
                move |a, cpu, m| {
                    let mut s = s.lock().expect("PCM COM objects");
                    match i {
                        0 => q(&mut s, m, a.rcx, a.rdx, a.r8),
                        1 => add(&mut s, a.rcx),
                        2 => release(&mut s, m, a.rcx),
                        _ => f(&mut s, a, cpu, m, i),
                    }
                },
            );
        }
        let t = registry.dynamic_trampolines();
        names
            .iter()
            .map(|n| t.expose(registry.service_index(PCM_MOD, n).expect("PCM method")))
            .collect()
    }
    pub(super) fn register(
        registry: &mut ImportRegistry,
        attrs: Arc<Mutex<State>>,
        attr_table: [u64; 38],
        runtime: &Arc<super::super::ServicesState>,
    ) {
        let state = Arc::new(Mutex::new(PState::default()));
        let bf = tables(
            registry,
            BF_NAMES,
            &[3, 4, 5, 6, 7],
            &state,
            |s, a, _cpu, m, i| {
                let Kind::Buffer {
                    data,
                    max,
                    len,
                    locks,
                } = &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                else {
                    return Err(LIMIT);
                };
                match i {
                    3 => {
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, a.rdx, 8)?;
                        if a.r8 != 0 {
                            check(m, a.r8, 4)?
                        }
                        if a.r9 != 0 {
                            check(m, a.r9, 4)?
                        }
                        let n = locks.checked_add(1).ok_or(LIMIT)?;
                        w64(m, a.rdx, *data)?;
                        w32(m, a.r8, *max)?;
                        w32(m, a.r9, *len)?;
                        *locks = n;
                        Ok(0)
                    }
                    4 => {
                        if *locks == 0 {
                            return Ok(E_REQUEST);
                        }
                        *locks -= 1;
                        Ok(0)
                    }
                    5 | 7 => {
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        w32(m, a.rdx, if i == 5 { *len } else { *max })?;
                        Ok(0)
                    }
                    6 => {
                        if a.rdx as u32 > *max {
                            return Ok(E_INVALIDARG);
                        }
                        *len = a.rdx as u32;
                        Ok(0)
                    }
                    _ => Ok(E_NOTIMPL),
                }
            },
        );
        // IMFSample inherits the complete IMFAttributes store; slots 3..32
        // delegate to the attribute dispatcher unless they need the sample
        // object table (Compare, SetDouble, CopyAllItems).
        let mut sp_names = vec![
            "SampleQuery".to_owned(),
            "SampleAddRef".into(),
            "SampleRelease".into(),
        ];
        for i in 3..33 {
            sp_names.push(format!("SampleAttribute{i}"))
        }
        sp_names.extend(SP_EXTRA.iter().map(|s| s.to_string()));
        let sp_refs: Vec<&str> = sp_names.iter().map(String::as_str).collect();
        let attr_for_sample = Arc::clone(&attrs);
        let sample_owner = Arc::clone(runtime);
        let sp_done: Vec<usize> = (3..=46).collect();
        let sp = tables(
            registry,
            &sp_refs,
            &sp_done,
            &state,
            move |s, a, cpu, m, i| {
                // The sample is taken out of the map so buffer helpers can
                // borrow the object table without aliasing its own fields.
                let mut object = s.objects.remove(&a.rcx).ok_or(LIMIT)?;
                let result = (|| -> Result<u64, ExitReason> {
                    let Kind::Sample {
                        buffers,
                        time,
                        duration,
                        flags,
                        items,
                        locks,
                    } = &mut object.kind
                    else {
                        return Err(LIMIT);
                    };
                    if i == 23 {
                        // SetDouble takes the value in XMM2 by position.
                        let key = guid(m, a.rdx)?;
                        let value = Value::R8(f64::from_bits(cpu.xmm[2] as u64));
                        return set_item(items, key, value);
                    }
                    if (3..=32).contains(&i) {
                        if i == 31 && a.r9 != 0 {
                            return Ok(E_NOTIMPL);
                        }
                        if i == 32 {
                            // CopyAllItems reaches a sibling attribute object.
                            let mut attrs = attr_for_sample.lock().expect("MF attribute objects");
                            let Some(dest) = attrs.objects.get_mut(&a.rdx) else {
                                return Ok(E_INVALIDARG);
                            };
                            if dest.items.len()
                                + items
                                    .keys()
                                    .filter(|key| !dest.items.contains_key(*key))
                                    .count()
                                > ITEM_LIMIT
                            {
                                return Ok(E_OUTOFMEMORY);
                            }
                            dest.items.extend(items.clone());
                            return Ok(0);
                        }
                        if i == 6 {
                            if a.r9 == 0 {
                                return Ok(E_POINTER);
                            }
                            let attrs = attr_for_sample.lock().expect("MF attribute objects");
                            let Some(theirs) = attrs.objects.get(&a.rdx) else {
                                return Ok(E_INVALIDARG);
                            };
                            let Some(result) = compare_items(items, &theirs.items, a.r8 as u32)
                            else {
                                return Ok(E_INVALIDARG);
                            };
                            m.write_u32(a.r9, u32::from(result)).map_err(fault)?;
                            return Ok(0);
                        }
                        return attr_method(&sample_owner, m, a, i, items, locks, false);
                    }
                    match i {
                        33 | 35 | 37 | 39 | 45 => {
                            if a.rdx == 0 {
                                return Ok(E_POINTER);
                            }
                            match i {
                                33 => w32(m, a.rdx, *flags)?,
                                35 => w64(m, a.rdx, *time)?,
                                37 => w64(m, a.rdx, *duration)?,
                                39 => w32(m, a.rdx, buffers.len() as u32)?,
                                _ => {
                                    let mut total = 0u64;
                                    for buffer in buffers.iter() {
                                        let Kind::Buffer { len, .. } =
                                            &s.objects.get(buffer).ok_or(LIMIT)?.kind
                                        else {
                                            return Err(LIMIT);
                                        };
                                        total += u64::from(*len);
                                    }
                                    w32(m, a.rdx, total as u32)?;
                                }
                            }
                            Ok(0)
                        }
                        34 => {
                            *flags = a.rdx as u32;
                            Ok(0)
                        }
                        36 => {
                            *time = a.rdx;
                            Ok(0)
                        }
                        38 => {
                            *duration = a.rdx;
                            Ok(0)
                        }
                        40 | 41 => {
                            let (buffer, out) = if i == 40 {
                                let index = a.rdx as u32 as usize;
                                let Some(buffer) = buffers.get(index).copied() else {
                                    return Ok(E_INVALIDARG);
                                };
                                (buffer, a.r8)
                            } else {
                                if buffers.len() != 1 {
                                    // Contiguous needs exactly one buffer.
                                    return Ok(E_INVALIDARG);
                                }
                                (buffers[0], a.rdx)
                            };
                            if out == 0 {
                                return Ok(E_POINTER);
                            }
                            check(m, out, 8)?;
                            add(s, buffer)?;
                            w64(m, out, buffer)?;
                            Ok(0)
                        }
                        42 => {
                            let buffer = a.rdx;
                            if !matches!(
                                s.objects.get(&buffer).map(|object| &object.kind),
                                Some(Kind::Buffer { .. })
                            ) {
                                return Ok(E_INVALIDARG);
                            }
                            if buffers.len() >= 8 {
                                return Ok(E_OUTOFMEMORY);
                            }
                            add(s, buffer)?;
                            buffers.push(buffer);
                            Ok(0)
                        }
                        43 => {
                            let index = a.rdx as u32 as usize;
                            if index >= buffers.len() {
                                return Ok(E_INVALIDARG);
                            }
                            let buffer = buffers.remove(index);
                            release(s, m, buffer)?;
                            Ok(0)
                        }
                        44 => {
                            let removed: Vec<u64> = buffers.drain(..).collect();
                            for buffer in removed {
                                release(s, m, buffer)?;
                            }
                            Ok(0)
                        }
                        46 => {
                            let mut bytes = Vec::new();
                            for buffer in buffers.iter() {
                                let Kind::Buffer { data, len, .. } =
                                    &s.objects.get(buffer).ok_or(LIMIT)?.kind
                                else {
                                    return Err(LIMIT);
                                };
                                let mut chunk = vec![0; *len as usize];
                                m.read_bytes(*data, &mut chunk).map_err(fault)?;
                                bytes.extend(chunk);
                            }
                            if (a.r8 as u32 as usize) < bytes.len() {
                                return Ok(E_INVALIDARG);
                            }
                            if a.rdx == 0 {
                                return Ok(E_POINTER);
                            }
                            check(m, a.rdx, bytes.len())?;
                            m.write_bytes(a.rdx, &bytes).map_err(fault)?;
                            if a.r9 != 0 {
                                w32(m, a.r9, bytes.len() as u32)?;
                            }
                            Ok(0)
                        }
                        _ => Ok(E_NOTIMPL),
                    }
                })();
                s.objects.insert(a.rcx, object);
                result
            },
        );
        let src = tables(
            registry,
            SRC_NAMES,
            &[3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            &state,
            |s, a, _cpu, m, i| {
                let Kind::Source(w) = &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind else {
                    return Err(LIMIT);
                };
                match i {
                    7 => {
                        if w.shutdown.load(Ordering::Relaxed) {
                            return Ok(E_SHUTDOWN);
                        }
                        if a.rdx == 0 {
                            return Ok(E_POINTER);
                        }
                        w32(m, a.rdx, 0)?;
                        Ok(0)
                    }
                    12 => {
                        if w.shutdown.swap(true, Ordering::Relaxed) {
                            return Ok(E_SHUTDOWN);
                        }
                        Ok(0)
                    }
                    _ => {
                        // No event queue or presentation descriptor is published,
                        // so the start family, the event queue and the descriptor
                        // are explicit boundaries that still check their outputs.
                        if a.rdx == 0 && matches!(i, 3 | 4 | 6 | 8) {
                            return Ok(E_POINTER);
                        }
                        Ok(E_NOTIMPL)
                    }
                }
            },
        );
        let drive = Arc::clone(runtime);
        let resolver = tables(
            registry,
            RES_NAMES,
            &[3, 4, 5, 6, 7, 8, 9],
            &state,
            move |s, a, _cpu, m, i| {
                if i != 3 {
                    // Byte-stream creation and the begin/end operation pair are
                    // explicit boundaries: no guest IStream model and no
                    // asynchronous operation object exist here.
                    let out = match i {
                        4 => arg(a, m, 4)?,
                        5 | 7 => arg(a, m, 5)?,
                        6 | 8 => a.r9,
                        _ => a.rdx,
                    };
                    if i == 9 {
                        if out == 0 {
                            return Ok(E_INVALIDARG);
                        }
                        return Ok(E_NOTIMPL);
                    }
                    if out == 0 {
                        return Ok(E_POINTER);
                    }
                    check(m, out, 8)?;
                    w64(m, out, 0)?;
                    return Ok(E_NOTIMPL);
                }
                if !matches!(&s.objects.get(&a.rcx).ok_or(LIMIT)?.kind, Kind::Resolver) {
                    return Err(LIMIT);
                }
                let typ = arg(a, m, 4)?;
                let out = arg(a, m, 5)?;
                if typ == 0 || out == 0 {
                    return Ok(E_POINTER);
                }
                check(m, typ, 4)?;
                check(m, out, 8)?;
                w32(m, typ, 2)?;
                w64(m, out, 0)?;
                if a.r8 as u32 != 1 || a.r9 != 0 {
                    return Ok(E_NOTIMPL);
                }
                let Some(path) = wide(m, a.rdx)? else {
                    return Ok(E_INVALIDARG);
                };
                if path.contains("://") || !path.to_ascii_lowercase().starts_with("c:\\") {
                    return Ok(E_SCHEME);
                }
                let Some(path) = super::super::ObjectState::drive_path(path.as_bytes()) else {
                    return Ok(E_INVALIDARG);
                };
                let wave = {
                    let disk = drive.objects.lock().expect("guest object state");
                    let Some(bytes) = disk.drive_file_bytes(&path) else {
                        return Ok(0x80070002);
                    };
                    Wave::parse(&bytes)
                };
                let Some(wave) = wave else {
                    return Ok(E_FORMAT);
                };
                let p = insert(s, m, &src, Kind::Source(Arc::new(wave)))?;
                w32(m, typ, 0)?;
                w64(m, out, p)?;
                Ok(0)
            },
        );
        let attr = attrs;
        let reader = tables(
            registry,
            RD_NAMES,
            &[3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            &state,
            move |s, a, _cpu, m, i| {
                let (wave, pos, selected) = match &s.objects.get(&a.rcx).ok_or(LIMIT)?.kind {
                    Kind::Reader {
                        wave,
                        pos,
                        selected,
                    } => (Arc::clone(wave), *pos, *selected),
                    _ => return Err(LIMIT),
                };
                if wave.shutdown.load(Ordering::Relaxed) {
                    return Ok(E_SHUTDOWN);
                }
                if !stream(a.rdx as u32, matches!(i, 4 | 9 | 10)) {
                    return Ok(E_STREAM);
                }
                match i {
                    3 => {
                        if a.r8 == 0 {
                            return Ok(E_POINTER);
                        }
                        w32(m, a.r8, u32::from(selected))?;
                        Ok(0)
                    }
                    4 => {
                        if let Kind::Reader { selected, .. } =
                            &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                        {
                            *selected = a.r8 as u32 != 0
                        }
                        Ok(0)
                    }
                    5 | 6 => {
                        let out = if i == 5 { a.r9 } else { a.r8 };
                        if out == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, out, 8)?;
                        w64(m, out, 0)?;
                        if i == 5 && !matches!(a.r8 as u32, 0 | 0xffffffff) {
                            return Ok(E_MORE);
                        }
                        let mut a = attr.lock().expect("MF attribute objects");
                        if a.objects.len() >= 128 {
                            return Ok(E_OUTOFMEMORY);
                        }
                        let p = alloc(m, &attr_table)?;
                        a.objects.insert(
                            p,
                            Object {
                                refs: 1,
                                media: true,
                                locks: 0,
                                items: wave.attributes(),
                            },
                        );
                        w64(m, out, p)?;
                        Ok(0)
                    }
                    7 => {
                        if a.r8 != 0 {
                            return Ok(E_INVALIDARG);
                        }
                        let media_type = a.r9;
                        let a = attr.lock().expect("MF attribute objects");
                        let Some(obj) = a.objects.get(&media_type) else {
                            return Ok(E_TYPE);
                        };
                        if !obj.media {
                            return Ok(E_TYPE);
                        };
                        let expected = wave.attributes();
                        for (k, v) in expected {
                            let ok = match (obj.items.get(&k), v) {
                                (Some(Value::U32(x)), Value::U32(y)) => *x == y,
                                (Some(Value::Guid(x)), Value::Guid(y)) => *x == y,
                                _ => false,
                            };
                            if !ok {
                                return Ok(E_TYPE);
                            }
                        }
                        Ok(0)
                    }
                    9 => {
                        if a.r8 as u32 != 0 {
                            return Ok(E_NOTIMPL);
                        }
                        if !selected {
                            return Ok(E_REQUEST);
                        }
                        let flags = arg(a, m, 4)?;
                        let time = arg(a, m, 5)?;
                        let sample = arg(a, m, 6)?;
                        if flags == 0 || sample == 0 {
                            return Ok(E_POINTER);
                        }
                        if a.rdx as u32 == 0xfffffffe && a.r9 == 0 {
                            return Ok(E_POINTER);
                        }
                        for (p, n) in [(a.r9, 4), (flags, 4), (time, 8), (sample, 8)] {
                            if p != 0 {
                                check(m, p, n)?
                            }
                        }
                        w32(m, a.r9, 0)?;
                        w32(m, flags, 0)?;
                        w64(m, time, wave.time(pos))?;
                        w64(m, sample, 0)?;
                        if pos == wave.bytes.len() {
                            w32(m, flags, 2)?;
                            return Ok(0);
                        }
                        if s.objects.len() > 126 {
                            return Ok(E_OUTOFMEMORY);
                        }
                        let end = (pos + 4096 * wave.align as usize).min(wave.bytes.len());
                        let data = &wave.bytes[pos..end];
                        let payload = m
                            .map_heap_allocation(PROCESS_HEAP, data.len())
                            .map_err(fault)?;
                        if let Err(e) = m.write_bytes(payload, data) {
                            m.release_heap_allocation(PROCESS_HEAP, payload);
                            return Err(fault(e));
                        }
                        let len = data.len() as u32;
                        let buffer = match insert(
                            s,
                            m,
                            &bf,
                            Kind::Buffer {
                                data: payload,
                                max: len,
                                len,
                                locks: 0,
                            },
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                m.release_heap_allocation(PROCESS_HEAP, payload);
                                return Err(e);
                            }
                        };
                        let p = match insert(
                            s,
                            m,
                            &sp,
                            Kind::Sample {
                                buffers: vec![buffer],
                                time: wave.time(pos),
                                duration: wave.time(end) - wave.time(pos),
                                flags: 0,
                                items: wave.attributes(),
                                locks: 0,
                            },
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                release(s, m, buffer)?;
                                return Err(e);
                            }
                        };
                        w64(m, sample, p)?;
                        if let Kind::Reader { pos, .. } =
                            &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                        {
                            *pos = end
                        }
                        Ok(0)
                    }
                    8 => {
                        if a.rdx == 0 || a.r8 == 0 {
                            return Ok(E_POINTER);
                        }
                        // Only GUID_NULL, the 100-nanosecond time format, is
                        // modelled; a VT_I8 target seeks the pull reader.
                        let format = guid(m, a.rdx)?;
                        if format != [0; 16] {
                            return Ok(E_TYPE);
                        }
                        let mut vt = [0; 2];
                        m.read_bytes(a.r8, &mut vt).map_err(fault)?;
                        if u16::from_le_bytes(vt) != 20 {
                            return Ok(E_TYPE);
                        }
                        let target = m.read_u64(a.r8 + 8).map_err(fault)? as i64;
                        if target < 0 {
                            return Ok(E_INVALIDARG);
                        }
                        let rate = u64::from(wave.rate) * u64::from(wave.align);
                        let bytes = (target as u64).saturating_mul(rate) / 10_000_000;
                        let aligned = bytes - bytes % u64::from(wave.align);
                        if aligned > wave.bytes.len() as u64 {
                            return Ok(E_INVALIDARG);
                        }
                        if let Kind::Reader { pos, .. } =
                            &mut s.objects.get_mut(&a.rcx).ok_or(LIMIT)?.kind
                        {
                            *pos = aligned as usize;
                        }
                        Ok(0)
                    }
                    11 => {
                        // GetServiceForStream: this fixture publishes no
                        // service object, so the output is cleared.
                        let out = arg(a, m, 4)?;
                        if out == 0 {
                            return Ok(E_POINTER);
                        }
                        check(m, out, 8)?;
                        w64(m, out, 0)?;
                        Ok(E_NOTIMPL)
                    }
                    12 => {
                        // GetPresentationAttribute: only the media-source
                        // duration is published.
                        if a.r8 == 0 || a.r9 == 0 {
                            return Ok(E_POINTER);
                        }
                        if a.rdx as u32 != 0xffff_fffd {
                            return Ok(E_STREAM);
                        }
                        let key = guid(m, a.r8)?;
                        if key != PD_DURATION {
                            return Ok(NOT_FOUND);
                        }
                        check(m, a.r9, 24)?;
                        m.write_u16(a.r9, 21).map_err(fault)?;
                        m.write_bytes(a.r9 + 2, &[0; 6]).map_err(fault)?;
                        m.write_u64(a.r9 + 8, wave.time(wave.bytes.len()))
                            .map_err(fault)?;
                        m.write_bytes(a.r9 + 16, &[0; 8]).map_err(fault)?;
                        Ok(0)
                    }
                    10 => Ok(0),
                    _ => Ok(E_NOTIMPL),
                }
            },
        );
        let s = Arc::clone(&state);
        registry.register_with_status(
            DLL,
            "MFCreateSourceResolver",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.rcx == 0 {
                    return Ok(E_POINTER);
                }
                check(m, a.rcx, 8)?;
                w64(m, a.rcx, 0)?;
                let mut s = s.lock().expect("PCM COM objects");
                if s.objects.len() >= 128 {
                    return Ok(E_OUTOFMEMORY);
                }
                let p = insert(&mut s, m, &resolver, Kind::Resolver)?;
                w64(m, a.rcx, p)?;
                Ok(0)
            },
        );
        registry.register_with_status(
            "mfreadwrite.dll",
            "MFCreateSourceReaderFromMediaSource",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.r8 == 0 {
                    return Ok(E_POINTER);
                }
                check(m, a.r8, 8)?;
                w64(m, a.r8, 0)?;
                if a.rdx != 0 {
                    return Ok(E_NOTIMPL);
                }
                let mut s = state.lock().expect("PCM COM objects");
                let Some(PObj {
                    kind: Kind::Source(wave),
                    ..
                }) = s.objects.get(&a.rcx)
                else {
                    return Ok(E_INVALIDARG);
                };
                if wave.shutdown.load(Ordering::Relaxed) {
                    return Ok(E_SHUTDOWN);
                }
                let wave = Arc::clone(wave);
                if s.objects.len() >= 128 {
                    return Ok(E_OUTOFMEMORY);
                }
                let p = insert(
                    &mut s,
                    m,
                    &reader,
                    Kind::Reader {
                        wave,
                        pos: 0,
                        selected: true,
                    },
                )?;
                w64(m, a.r8, p)?;
                Ok(0)
            },
        );
    }
}
