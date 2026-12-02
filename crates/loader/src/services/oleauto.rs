// SPDX-License-Identifier: GPL-3.0-or-later

//! OLE Automation BSTR storage used by COM and WinRT error infrastructure.
//! Full variant support is layered here in a later batch.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;

const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const MEM_E_INVALID_SIZE: i32 = 0x8000_000cu32 as i32;
const MAX_BSTR_CHARS: usize = 16 * 1024 * 1024;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
type Outcome<T> = Result<T, ExitReason>;

#[derive(Default)]
pub(crate) struct OleAuto {
    heap: Option<u64>,
    strings: BTreeMap<u64, u32>, // character pointer -> byte length without terminator
    pins: BTreeMap<u64, u32>,
}

fn ole(state: &ServicesState) -> std::sync::MutexGuard<'_, OleAuto> {
    state.oleauto.lock().expect("OLE Automation state")
}

pub(crate) fn alloc_bstr_units(
    state: &ServicesState,
    memory: &mut GuestMemory,
    units: &[u16],
) -> Outcome<u64> {
    if units.len() > MAX_BSTR_CHARS {
        return Ok(0);
    }
    let byte_len = units.len() * 2;
    let bytes = 4 + byte_len + 2;
    let mut ole = ole(state);
    let heap = match ole.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let Some(heap) = memory.create_private_heap(0) else {
                return Ok(0);
            };
            ole.heap = Some(heap);
            heap
        }
    };
    let Ok(base) = memory.map_heap_allocation(heap, bytes) else {
        return Ok(0);
    };
    let mut image = Vec::with_capacity(bytes);
    image.extend_from_slice(&(byte_len as u32).to_le_bytes());
    for unit in units {
        image.extend_from_slice(&unit.to_le_bytes())
    }
    image.extend_from_slice(&0u16.to_le_bytes());
    if let Err(error) = memory.write_bytes(base, &image) {
        memory.release_heap_allocation(heap, base);
        return Err(fault(error));
    }
    let text = base + 4;
    ole.strings.insert(text, byte_len as u32);
    Ok(text)
}

fn alloc_bstr_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    payload: Option<&[u8]>,
    byte_len: usize,
) -> Outcome<u64> {
    if byte_len > MAX_BSTR_CHARS * 2 {
        return Ok(0);
    }
    let bytes = 4 + byte_len + 2;
    let mut ole = ole(state);
    let heap = match ole.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let Some(heap) = memory.create_private_heap(0) else {
                return Ok(0);
            };
            ole.heap = Some(heap);
            heap
        }
    };
    let Ok(base) = memory.map_heap_allocation(heap, bytes) else {
        return Ok(0);
    };
    let mut image = Vec::with_capacity(bytes);
    image.extend_from_slice(&(byte_len as u32).to_le_bytes());
    if let Some(payload) = payload {
        image.extend_from_slice(payload);
    } else {
        image.resize(4 + byte_len, 0);
    }
    image.extend_from_slice(&0u16.to_le_bytes());
    if let Err(error) = memory.write_bytes(base, &image) {
        memory.release_heap_allocation(heap, base);
        return Err(fault(error));
    }
    let text = base + 4;
    ole.strings.insert(text, byte_len as u32);
    Ok(text)
}

pub(crate) fn free_bstr(
    state: &ServicesState,
    memory: &mut GuestMemory,
    text: u64,
) -> Outcome<bool> {
    if text == 0 {
        return Ok(true);
    }
    let mut ole = ole(state);
    if ole.strings.get(&text).is_none() {
        return Ok(false);
    }
    if ole.pins.get(&text).copied().unwrap_or(0) != 0 {
        return Ok(true); // pinned memory stays valid, as documented for scripting hosts
    }
    ole.strings.remove(&text);
    let Some(heap) = ole.heap.filter(|heap| memory.has_heap(*heap)) else {
        return Ok(false);
    };
    Ok(memory.release_heap_allocation(heap, text - 4))
}

pub(crate) fn bstr_len(state: &ServicesState, text: u64) -> Option<u32> {
    ole(state).strings.get(&text).copied()
}

fn read_c_string(memory: &GuestMemory, address: u64) -> Outcome<Vec<u16>> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut units = Vec::new();
    for index in 0..MAX_BSTR_CHARS + 1 {
        let unit = memory.read_u16(address + 2 * index as u64).map_err(fault)?;
        if unit == 0 {
            return Ok(units);
        }
        units.push(unit);
    }
    Err(ExitReason::IllegalInstruction(0xfe))
}

/// SysAllocStringLen copies exactly len UTF-16 units into a BSTR.
pub(crate) fn sys_alloc_string_len(
    context: &mut ServiceContext<'_>,
    input: u64,
    len: u32,
) -> Outcome<u64> {
    if len == 0 {
        return Ok(0);
    }
    let mut units = Vec::with_capacity(len as usize);
    if input == 0 {
        // The documented uninitialized payload has no meaningful bytes. Xenora's
        // deterministic zero page contents are one valid realization of that
        // uninitialized memory; the terminator is written by the allocator.
        units.resize(len as usize, 0);
    } else {
        for index in 0..len {
            units.push(
                context
                    .memory
                    .read_u16(input + 2 * u64::from(index))
                    .map_err(fault)?,
            );
        }
    }
    alloc_bstr_units(context.state, context.memory, &units)
}

/// SysAllocStringByteLen copies exactly len bytes without ANSI/Unicode conversion.
pub(crate) fn sys_alloc_string_byte_len(
    context: &mut ServiceContext<'_>,
    input: u64,
    len: u32,
) -> Outcome<u64> {
    if len == 0 {
        return Ok(0);
    }
    let len = len as usize;
    let payload = if input == 0 {
        None
    } else {
        let mut bytes = vec![0; len];
        context
            .memory
            .read_bytes(input, &mut bytes)
            .map_err(fault)?;
        Some(bytes)
    };
    alloc_bstr_bytes(context.state, context.memory, payload.as_deref(), len)
}

/// SysAllocString copies a null-terminated UTF-16 string; NULL means the empty BSTR.
pub(crate) fn sys_alloc_string(context: &mut ServiceContext<'_>, input: u64) -> Outcome<u64> {
    if input == 0 {
        return Ok(0);
    }
    let units = read_c_string(context.memory, input)?;
    if units.is_empty() {
        return Ok(0);
    }
    alloc_bstr_units(context.state, context.memory, &units)
}

/// SysFreeString releases a BSTR this allocator owns; unknown non-null input faults the guest.
pub(crate) fn sys_free_string(context: &mut ServiceContext<'_>, text: u64) -> Outcome<()> {
    if !free_bstr(context.state, context.memory, text)? {
        return Err(fault(MemoryError::UnmappedAddress(text)));
    }
    Ok(())
}

/// SysStringLen answers the length in UTF-16 code units.
pub(crate) fn sys_string_len(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u32> {
    if text == 0 {
        return Ok(0);
    }
    Ok(bstr_len(context.state, text).map_or(0, |bytes| bytes / 2))
}

/// SysStringByteLen answers the length in bytes, excluding the terminator.
pub(crate) fn sys_string_byte_len(context: &mut ServiceContext<'_>, text: u64) -> Outcome<u32> {
    if text == 0 {
        return Ok(0);
    }
    Ok(bstr_len(context.state, text).unwrap_or(0))
}

/// SysReAllocStringLen replaces an existing BSTR through a pointer to it.
pub(crate) fn sys_realloc_string_len(
    context: &mut ServiceContext<'_>,
    text_ptr: u64,
    input: u64,
    len: u32,
) -> Outcome<i32> {
    if text_ptr == 0 {
        return Ok(E_INVALIDARG);
    }
    let old = context.memory.read_u64(text_ptr).map_err(fault)?;
    let new = sys_alloc_string_len(context, input, len)?;
    if new == 0 && len != 0 {
        return Ok(MEM_E_INVALID_SIZE);
    }
    if old != 0 && !free_bstr(context.state, context.memory, old)? {
        return Err(fault(MemoryError::UnmappedAddress(old)));
    }
    context.memory.write_u64(text_ptr, new).map_err(fault)?;
    Ok(1)
}

const VT_BSTR: u16 = 8;
const VT_BYREF: u16 = 0x4000;
const S_OK: i32 = 0;
const DISP_E_BADVARTYPE: i32 = 0x8002_0008u32 as i32;

fn write_variant_empty(memory: &mut GuestMemory, address: u64) -> Outcome<()> {
    memory.write_bytes(address, &[0; 24]).map_err(fault)
}

/// VariantInit initializes the complete x64 VARIANT to VT_EMPTY.
pub(crate) fn variant_init(context: &mut ServiceContext<'_>, variant: u64) -> Outcome<()> {
    if variant == 0 {
        return Err(fault(MemoryError::UnmappedAddress(variant)));
    }
    write_variant_empty(context.memory, variant)
}

/// VariantClear releases owned BSTR payloads in scalar variants. Interface-pointer
/// ownership is not interpreted because arbitrary foreign COM implementations cannot
/// be inspected safely; such variants return DISP_E_BADVARTYPE.
pub(crate) fn variant_clear(context: &mut ServiceContext<'_>, variant: u64) -> Outcome<i32> {
    if variant == 0 {
        return Ok(E_INVALIDARG);
    }
    let vt = context.memory.read_u16(variant).map_err(fault)?;
    if vt & (VT_BYREF | 0x2000) != 0 {
        return Ok(DISP_E_BADVARTYPE);
    }
    if vt == VT_BSTR {
        let text = context.memory.read_u64(variant + 8).map_err(fault)?;
        if text != 0 && !free_bstr(context.state, context.memory, text)? {
            return Err(fault(MemoryError::UnmappedAddress(text)));
        }
    } else if vt == 9 || vt == 13 {
        let object = context.memory.read_u64(variant + 8).map_err(fault)?;
        if object != 0
            && super::com_ext::release_known_object(context.state, context.memory, object)?
                .is_none()
        {
            return Ok(DISP_E_BADVARTYPE);
        }
    }
    write_variant_empty(context.memory, variant)?;
    Ok(S_OK)
}

fn copy_variant_bytes_impl(
    context: &mut ServiceContext<'_>,
    output: u64,
    bytes: &mut [u8; 24],
    clear_destination: bool,
) -> Outcome<i32> {
    let vt = u16::from_le_bytes(bytes[..2].try_into().expect("variant type"));
    if vt & (VT_BYREF | 0x2000) != 0 {
        return Ok(DISP_E_BADVARTYPE);
    }
    if vt == 9 || vt == 13 {
        let object = u64::from_le_bytes(bytes[8..16].try_into().expect("variant payload"));
        if object != 0 && !super::com_ext::addref_object(context.state, object)? {
            return Ok(DISP_E_BADVARTYPE);
        }
    }
    // Copying a variant in place must duplicate any owned payload before the
    // destination clear can release the source payload.
    let bstr_duplicate = if vt == VT_BSTR {
        let text = u64::from_le_bytes(bytes[8..16].try_into().expect("variant payload"));
        if text == 0 {
            Some(0)
        } else {
            let byte_len = match bstr_len(context.state, text) {
                Some(len) => len as usize,
                None => return Err(fault(MemoryError::UnmappedAddress(text))),
            };
            let mut raw = vec![0u8; byte_len];
            context.memory.read_bytes(text, &mut raw).map_err(fault)?;
            let duplicated = alloc_bstr_bytes(context.state, context.memory, Some(&raw), byte_len)?;
            if duplicated == 0 && byte_len != 0 {
                return Ok(0x8007_000eu32 as i32);
            }
            Some(duplicated)
        }
    } else {
        None
    };
    if clear_destination {
        let result = variant_clear(context, output)?;
        if result != S_OK {
            return Ok(result);
        }
    }
    if let Some(duplicate) = bstr_duplicate {
        bytes[8..16].copy_from_slice(&duplicate.to_le_bytes());
    }
    context.memory.write_bytes(output, bytes).map_err(fault)?;
    Ok(S_OK)
}

fn copy_variant_bytes(
    context: &mut ServiceContext<'_>,
    output: u64,
    bytes: &mut [u8; 24],
) -> Outcome<i32> {
    copy_variant_bytes_impl(context, output, bytes, true)
}

/// VariantCopy performs a deep copy of scalar payload bits and owned BSTR strings.
pub(crate) fn variant_copy(
    context: &mut ServiceContext<'_>,
    output: u64,
    input: u64,
) -> Outcome<i32> {
    if output == 0 || input == 0 {
        return Ok(E_INVALIDARG);
    }
    let mut bytes = [0; 24];
    context
        .memory
        .read_bytes(input, &mut bytes)
        .map_err(fault)?;
    copy_variant_bytes(context, output, &mut bytes)
}

fn scalar_width(vt: u16) -> Option<usize> {
    match vt {
        0 | 1 => Some(0),                      // VT_EMPTY, VT_NULL
        2 | 11 | 18 => Some(2),                // VT_I2, VT_BOOL, VT_UI2
        3 | 10 | 19 | 22 | 23 | 25 => Some(4), // common 32-bit scalar types
        4 => Some(4),                          // VT_R4
        5 | 6 | 7 | 20 | 21 | 64 => Some(8),   // 64-bit scalar types
        16 | 17 => Some(1),                    // VT_I1, VT_UI1
        _ => None,
    }
}

/// VariantCopyInd copies a variant while recursively removing documented VT_BYREF indirection.
pub(crate) fn variant_copy_ind(
    context: &mut ServiceContext<'_>,
    output: u64,
    input: u64,
) -> Outcome<i32> {
    if output == 0 || input == 0 {
        return Ok(E_INVALIDARG);
    }
    let mut source = [0; 24];
    context
        .memory
        .read_bytes(input, &mut source)
        .map_err(fault)?;
    let mut vt = u16::from_le_bytes(source[..2].try_into().expect("variant type"));
    let source_was_byref = vt & VT_BYREF != 0;
    if vt & VT_BYREF == 0 {
        return copy_variant_bytes(context, output, &mut source);
    }

    // Resolve a bounded chain of by-reference scalar or variant payloads. The
    // documented recursion is small; the bound prevents cyclic guest memory from
    // trapping the runtime.
    let mut bytes = [0; 24];
    for _ in 0..8 {
        let base = vt & !VT_BYREF;
        if base == 0 || base & 0x2000 != 0 {
            return Ok(E_INVALIDARG);
        }
        let indirect = u64::from_le_bytes(source[8..16].try_into().expect("variant payload"));
        if indirect == 0 {
            return Ok(E_INVALIDARG);
        }
        if base == 12 {
            // VT_VARIANT | VT_BYREF points at another complete VARIANT.
            context
                .memory
                .read_bytes(indirect, &mut source)
                .map_err(fault)?;
            vt = u16::from_le_bytes(source[..2].try_into().expect("variant type"));
            if vt & VT_BYREF != 0 {
                continue;
            }
            if vt & 0x2000 != 0 {
                return Ok(DISP_E_BADVARTYPE);
            }
            bytes = source;
            break;
        }
        if base == VT_BSTR {
            let text = context.memory.read_u64(indirect).map_err(fault)?;
            bytes[..2].copy_from_slice(&VT_BSTR.to_le_bytes());
            bytes[8..16].copy_from_slice(&text.to_le_bytes());
            break;
        }
        let Some(width) = scalar_width(base) else {
            return Ok(E_INVALIDARG);
        };
        bytes[..2].copy_from_slice(&base.to_le_bytes());
        if width != 0 {
            context
                .memory
                .read_bytes(indirect, &mut bytes[8..8 + width])
                .map_err(fault)?;
        }
        break;
    }
    if bytes[..2] == [0, 0] && vt & VT_BYREF != 0 {
        return Ok(E_INVALIDARG);
    }
    copy_variant_bytes_impl(
        context,
        output,
        &mut bytes,
        !(source_was_byref && output == input),
    )
}

/// SysAddRefString increments the documented pinning count for an owned BSTR.
pub(crate) fn sys_add_ref_string(context: &mut ServiceContext<'_>, text: u64) -> Outcome<i32> {
    if text == 0 {
        return Ok(E_INVALIDARG);
    }
    if bstr_len(context.state, text).is_none() {
        return Err(fault(MemoryError::UnmappedAddress(text)));
    }
    let mut ole = ole(context.state);
    let pin_count = ole.pins.entry(text).or_insert(0);
    *pin_count = pin_count.saturating_add(1);
    Ok(S_OK)
}

/// SysReleaseString decrements one pinning reference. It does not itself free the BSTR.
pub(crate) fn sys_release_string(context: &mut ServiceContext<'_>, text: u64) -> Outcome<()> {
    if text == 0 {
        return Ok(());
    }
    if bstr_len(context.state, text).is_none() {
        return Err(fault(MemoryError::UnmappedAddress(text)));
    }
    let mut ole = ole(context.state);
    if let Some(count) = ole.pins.get_mut(&text) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            ole.pins.remove(&text);
        }
    }
    Ok(())
}

/// SysReAllocString replaces a BSTR through a pointer using its NUL-terminated input.
pub(crate) fn sys_realloc_string(
    context: &mut ServiceContext<'_>,
    text_ptr: u64,
    input: u64,
) -> Outcome<i32> {
    if text_ptr == 0 {
        return Ok(E_INVALIDARG);
    }
    let units = if input == 0 {
        Vec::new()
    } else {
        read_c_string(context.memory, input)?
    };
    sys_realloc_string_len(context, text_ptr, input, units.len() as u32)
}
