// SPDX-License-Identifier: GPL-3.0-or-later

//! OLE Automation BSTR storage used by COM and WinRT error infrastructure.
//! Full variant support is layered here in a later batch.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::{Float64, ServiceContext};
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
const DISP_E_TYPEMISMATCH: i32 = 0x8002_0005u32 as i32;
const DISP_E_OVERFLOW: i32 = 0x8002_000au32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const VARIANT_ALPHABOOL: u32 = 0x2;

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

#[derive(Clone, Copy)]
enum NumericScalar {
    Integer(i128),
    Float(f64),
    Boolean(i16),
}

fn numeric_scalar(bytes: &[u8; 24]) -> Result<(u16, NumericScalar), i32> {
    let vt = u16::from_le_bytes(bytes[..2].try_into().expect("variant type"));
    let payload = &bytes[8..16];
    let scalar = match vt {
        2 => NumericScalar::Integer(i128::from(i16::from_le_bytes(
            payload[..2].try_into().expect("i16 payload"),
        ))),
        3 | 22 => NumericScalar::Integer(i128::from(i32::from_le_bytes(
            payload[..4].try_into().expect("i32 payload"),
        ))),
        4 => NumericScalar::Float(f64::from(f32::from_le_bytes(
            payload[..4].try_into().expect("r4 payload"),
        ))),
        5 => NumericScalar::Float(f64::from_le_bytes(
            payload[..8].try_into().expect("r8 payload"),
        )),
        11 => NumericScalar::Boolean(i16::from_le_bytes(
            payload[..2].try_into().expect("bool payload"),
        )),
        16 => NumericScalar::Integer(i128::from(payload[0] as i8)),
        17 => NumericScalar::Integer(i128::from(payload[0])),
        18 => NumericScalar::Integer(i128::from(u16::from_le_bytes(
            payload[..2].try_into().expect("ui2 payload"),
        ))),
        19 | 23 => NumericScalar::Integer(i128::from(u32::from_le_bytes(
            payload[..4].try_into().expect("ui4 payload"),
        ))),
        20 => NumericScalar::Integer(i128::from(i64::from_le_bytes(
            payload[..8].try_into().expect("i8 payload"),
        ))),
        21 => NumericScalar::Integer(i128::from(u64::from_le_bytes(
            payload[..8].try_into().expect("ui8 payload"),
        ))),
        _ => return Err(DISP_E_TYPEMISMATCH),
    };
    Ok((vt, scalar))
}

fn integer_range(vt: u16) -> Option<(i128, i128, usize)> {
    match vt {
        16 => Some((i128::from(i8::MIN), i128::from(i8::MAX), 1)),
        17 => Some((0, i128::from(u8::MAX), 1)),
        2 => Some((i128::from(i16::MIN), i128::from(i16::MAX), 2)),
        18 => Some((0, i128::from(u16::MAX), 2)),
        3 | 22 => Some((i128::from(i32::MIN), i128::from(i32::MAX), 4)),
        19 | 23 => Some((0, i128::from(u64::from(u32::MAX)), 4)),
        20 => Some((i128::from(i64::MIN), i128::from(i64::MAX), 8)),
        21 => Some((0, i128::from(u64::MAX), 8)),
        _ => None,
    }
}

fn rounded_integer(value: f64, min: i128, max: i128) -> Result<i128, i32> {
    if !value.is_finite() {
        return Err(DISP_E_OVERFLOW);
    }
    // OLE numeric coercion uses the documented Dutch/round-half-even rule.
    let rounded = value.round_ties_even();
    if rounded.is_nan() {
        return Err(DISP_E_OVERFLOW);
    }
    let integer = rounded as i128;
    if integer < min || integer > max {
        return Err(DISP_E_OVERFLOW);
    }
    Ok(integer)
}

fn integer_payload(value: i128, width: usize, signed: bool, bytes: &mut [u8; 24]) {
    match (width, signed) {
        (1, true) => bytes[8] = (value as i8) as u8,
        (1, false) => bytes[8] = value as u8,
        (2, _) => bytes[8..10].copy_from_slice(&(value as i16).to_le_bytes()),
        (4, true) => bytes[8..12].copy_from_slice(&(value as i32).to_le_bytes()),
        (4, false) => bytes[8..12].copy_from_slice(&(value as u32).to_le_bytes()),
        (8, true) => bytes[8..16].copy_from_slice(&(value as i64).to_le_bytes()),
        (8, false) => bytes[8..16].copy_from_slice(&(value as u64).to_le_bytes()),
        _ => unreachable!("validated integer payload width"),
    }
}

fn numeric_target(scalar: NumericScalar, target: u16, bytes: &mut [u8; 24]) -> Result<(), i32> {
    if target == 11 {
        let truth = match scalar {
            NumericScalar::Integer(value) => value != 0,
            NumericScalar::Float(value) => value != 0.0,
            NumericScalar::Boolean(value) => value != 0,
        };
        bytes[8..10].copy_from_slice(&(if truth { -1i16 } else { 0i16 }).to_le_bytes());
        return Ok(());
    }
    if target == 4 || target == 5 {
        let value = match scalar {
            NumericScalar::Integer(value) => value as f64,
            NumericScalar::Float(value) => value,
            NumericScalar::Boolean(value) => f64::from(value),
        };
        if target == 4 {
            let narrowed = value as f32;
            if narrowed.is_infinite() && value.is_finite() {
                return Err(DISP_E_OVERFLOW);
            }
            bytes[8..12].copy_from_slice(&narrowed.to_le_bytes());
        } else {
            bytes[8..16].copy_from_slice(&value.to_le_bytes());
        }
        return Ok(());
    }
    let Some((min, max, width)) = integer_range(target) else {
        return Err(DISP_E_BADVARTYPE);
    };
    let unsigned = min == 0;
    let value = match scalar {
        NumericScalar::Integer(value) => {
            if value < min || value > max {
                return Err(DISP_E_OVERFLOW);
            }
            value
        }
        NumericScalar::Float(value) => rounded_integer(value, min, max)?,
        NumericScalar::Boolean(value) => {
            // Wine-compatible unsigned boolean bit behavior is not established
            // by the public contract. Reject it explicitly rather than inventing
            // whether VARIANT_TRUE means 1 or a sign-extended bit pattern.
            if unsigned && value != 0 {
                return Err(DISP_E_TYPEMISMATCH);
            }
            i128::from(value)
        }
    };
    integer_payload(value, width, !unsigned, bytes);
    Ok(())
}

/// VariantChangeType converts bounded numeric and boolean scalar variants.
/// String, date, currency, decimal, object default-value and array coercions are
/// explicit unsupported boundaries rather than fabricated locale behavior.
pub(crate) fn variant_change_type(
    context: &mut ServiceContext<'_>,
    output: u64,
    input: u64,
    flags: u32,
    target: u32,
) -> Outcome<i32> {
    if output == 0 || input == 0 {
        return Ok(E_INVALIDARG);
    }
    // wFlags and VARTYPE are 16-bit ABI inputs even though the generic
    // dispatcher carries registers as wider words; upper bits are undefined.
    let flags = flags & 0xffff;
    let target = (target & 0xffff) as u16;
    if target & (VT_BYREF | 0x2000) != 0 {
        return Ok(DISP_E_BADVARTYPE);
    }
    let mut source = [0; 24];
    context
        .memory
        .read_bytes(input, &mut source)
        .map_err(fault)?;
    let source_vt = u16::from_le_bytes(source[..2].try_into().expect("variant type"));
    if source_vt & (VT_BYREF | 0x2000) != 0 {
        return Ok(DISP_E_BADVARTYPE);
    }
    if source_vt == target {
        return copy_variant_bytes(context, output, &mut source);
    }

    let (_, scalar) = match numeric_scalar(&source) {
        Ok(value) => value,
        Err(error) => return Ok(error),
    };
    let mut converted = [0; 24];
    converted[..2].copy_from_slice(&target.to_le_bytes());

    if target == VT_BSTR {
        let NumericScalar::Boolean(value) = scalar else {
            return Ok(DISP_E_TYPEMISMATCH);
        };
        if flags & 0x10 != 0 {
            // VARIANT_LOCALBOOL requires a real user-locale database, which
            // Xenora does not fabricate.
            return Ok(DISP_E_TYPEMISMATCH);
        }
        let text = if flags & VARIANT_ALPHABOOL != 0 {
            if value == 0 { "False" } else { "True" }
        } else if value == 0 {
            "0"
        } else {
            "-1"
        };
        let units: Vec<u16> = text.encode_utf16().collect();
        let bstr = alloc_bstr_units(context.state, context.memory, &units)?;
        if bstr == 0 {
            return Ok(E_OUTOFMEMORY);
        }
        converted[8..16].copy_from_slice(&bstr.to_le_bytes());
    } else if let Err(error) = numeric_target(scalar, target, &mut converted) {
        return Ok(error);
    }

    let clear = variant_clear(context, output)?;
    if clear != S_OK {
        return Ok(clear);
    }
    context
        .memory
        .write_bytes(output, &converted)
        .map_err(fault)?;
    Ok(S_OK)
}

/// VariantChangeTypeEx applies the bounded scalar conversion using the invariant
/// locale only. Other LCIDs require locale data that Xenora does not fabricate.
pub(crate) fn variant_change_type_ex(
    context: &mut ServiceContext<'_>,
    output: u64,
    input: u64,
    lcid: u32,
    flags: u32,
    target: u32,
) -> Outcome<i32> {
    const LOCALE_INVARIANT: u32 = 0x7f;
    if lcid != LOCALE_INVARIANT {
        return Ok(DISP_E_TYPEMISMATCH);
    }
    variant_change_type(context, output, input, flags, target)
}

fn leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn month_days(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn normalize_variant_date(year: i64, month: i64, day: i64) -> Option<(i64, i64, i64)> {
    if !(100..=9999).contains(&year) || !(1..=12).contains(&month) || !(0..=31).contains(&day) {
        return None;
    }
    let (mut year, mut month, mut day) = (year, month, day);
    if day == 0 {
        month -= 1;
        if month == 0 {
            month = 12;
            year -= 1;
        }
        if year < 100 {
            return None;
        }
        day = month_days(year, month);
    }
    while day > month_days(year, month) {
        day -= month_days(year, month);
        month += 1;
        if month == 13 {
            month = 1;
            year += 1;
        }
        if year > 9999 {
            return None;
        }
    }
    Some((year, month, day))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Gregorian proleptic calendar, relative to 1970-01-01.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

fn read_system_time(memory: &GuestMemory, address: u64) -> Outcome<[u16; 8]> {
    let mut out = [0; 8];
    for (index, value) in out.iter_mut().enumerate() {
        *value = memory.read_u16(address + 2 * index as u64).map_err(fault)?;
    }
    Ok(out)
}

fn write_system_time(memory: &mut GuestMemory, address: u64, parts: [u16; 8]) -> Outcome<()> {
    for (index, value) in parts.iter().enumerate() {
        memory
            .write_u16(address + 2 * index as u64, *value)
            .map_err(fault)?;
    }
    Ok(())
}

fn system_time_variant_value(st: [u16; 8]) -> Option<f64> {
    let year = i64::from(st[0]);
    let month = i64::from(st[1]);
    let day = i64::from(st[3]);
    if st[4] >= 24 || st[5] >= 60 || st[6] >= 60 || st[7] >= 1000 {
        return None;
    }
    let (year, month, day) = normalize_variant_date(year, month, day)?;
    let serial_day = days_from_civil(year, month, day) + 25_569;
    // Variant time resolves to whole seconds; input milliseconds are ignored.
    let milliseconds =
        u64::from(st[4]) * 3_600_000 + u64::from(st[5]) * 60_000 + u64::from(st[6]) * 1000;
    let fraction = milliseconds as f64 / 86_400_000.0;
    Some(if serial_day < 0 {
        serial_day as f64 - fraction
    } else {
        serial_day as f64 + fraction
    })
}

fn variant_time_system_parts(value: f64) -> Option<[u16; 8]> {
    if !value.is_finite() || !(-657_435.0..=2_958_466.0).contains(&value) {
        return None;
    }
    let serial_day = value.trunc() as i64;
    let fraction = (value - serial_day as f64).abs();
    let mut total_ms = (fraction * 86_400.0).round() as i64 * 1000;
    let mut day = serial_day;
    if total_ms == 86_400_000 {
        day += if day < 0 { -1 } else { 1 };
        total_ms = 0;
    }
    let unix_day = day - 25_569;
    let (year, month, month_day) = civil_from_days(unix_day);
    if !(100..=9999).contains(&year) {
        return None;
    }
    let hour = total_ms / 3_600_000;
    let minute = total_ms % 3_600_000 / 60_000;
    let second = total_ms % 60_000 / 1000;
    let millisecond = total_ms % 1000;
    let weekday = (unix_day + 4).rem_euclid(7);
    Some([
        year as u16,
        month as u16,
        weekday as u16,
        month_day as u16,
        hour as u16,
        minute as u16,
        second as u16,
        millisecond as u16,
    ])
}

/// SystemTimeToVariantTime converts a validated Gregorian SYSTEMTIME to an OLE DATE.
pub(crate) fn system_time_to_variant_time(
    context: &mut ServiceContext<'_>,
    system_time: u64,
    variant_time: u64,
) -> Outcome<i32> {
    if system_time == 0 || variant_time == 0 {
        return Ok(0);
    }
    let st = read_system_time(context.memory, system_time)?;
    let Some(value) = system_time_variant_value(st) else {
        return Ok(0);
    };
    context
        .memory
        .write_bytes(variant_time, &value.to_le_bytes())
        .map_err(fault)?;
    Ok(1)
}

/// VariantTimeToSystemTime converts a finite in-range OLE DATE to SYSTEMTIME.
pub(crate) fn variant_time_to_system_time(
    context: &mut ServiceContext<'_>,
    variant_time: Float64,
    system_time: u64,
) -> Outcome<i32> {
    if system_time == 0 {
        return Ok(0);
    }
    let value = f64::from_bits(variant_time.0);
    let Some(parts) = variant_time_system_parts(value) else {
        return Ok(0);
    };
    write_system_time(context.memory, system_time, parts)?;
    Ok(1)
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

/// DosDateTimeToVariantTime converts packed MS-DOS date/time fields to an OLE DATE.
pub(crate) fn dos_date_time_to_variant_time(
    context: &mut ServiceContext<'_>,
    dos_date: u32,
    dos_time: u32,
    variant_time: u64,
) -> Outcome<i32> {
    if variant_time == 0 {
        return Ok(0);
    }
    let (dos_date, dos_time) = (dos_date as u16, dos_time as u16);
    let day = i64::from(dos_date & 31);
    let month = i64::from((dos_date >> 5) & 15);
    let year = 1980 + i64::from(dos_date >> 9);
    let second = i64::from((dos_time & 31) * 2);
    let minute = i64::from((dos_time >> 5) & 63);
    let hour = i64::from(dos_time >> 11);
    if !(1980..=2099).contains(&year)
        || !(1..=12).contains(&month)
        || day > 31
        || (year == 1980 && month == 1 && day == 0)
        || hour >= 24
        || minute >= 60
        || second >= 60
    {
        return Ok(0);
    }
    let Some(value) = system_time_variant_value([
        year as u16,
        month as u16,
        0,
        day as u16,
        hour as u16,
        minute as u16,
        second as u16,
        0,
    ]) else {
        return Ok(0);
    };
    context
        .memory
        .write_bytes(variant_time, &value.to_le_bytes())
        .map_err(fault)?;
    Ok(1)
}

/// VariantTimeToDosDateTime packs an in-range OLE DATE into MS-DOS fields.
pub(crate) fn variant_time_to_dos_date_time(
    context: &mut ServiceContext<'_>,
    variant_time: Float64,
    dos_date: u64,
    dos_time: u64,
) -> Outcome<i32> {
    if dos_date == 0 || dos_time == 0 {
        return Ok(0);
    }
    let value = f64::from_bits(variant_time.0);
    let Some(parts) = variant_time_system_parts(value) else {
        return Ok(0);
    };
    let year = i64::from(parts[0]);
    if !(1980..=2099).contains(&year) {
        return Ok(0);
    }
    let date = u16::try_from((year - 1980) << 9 | i64::from(parts[1]) << 5 | i64::from(parts[3]))
        .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
    let time = parts[4] << 11 | parts[5] << 5 | (parts[6] >> 1);
    context.memory.write_u16(dos_date, date).map_err(fault)?;
    context.memory.write_u16(dos_time, time).map_err(fault)?;
    Ok(1)
}
