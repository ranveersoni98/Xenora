// SPDX-License-Identifier: GPL-3.0-or-later

//! WinRT HSTRING lifetime and UTF-16 storage.
//!
//! Semantics are re-derived from the public `winstring.h` documentation.
//! HSTRING values are opaque to guests; Xenora nevertheless backs owned strings
//! by checked guest memory so deletion has deterministic, testable lifetime.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::ServiceContext;
use std::collections::BTreeMap;

pub(crate) const S_OK: i32 = 0;
pub(crate) const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
pub(crate) const E_POINTER: i32 = 0x8000_4003u32 as i32;
pub(crate) const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
pub(crate) const MEM_E_INVALID_SIZE: i32 = 0x8000_000cu32 as i32;
pub(crate) const E_BOUNDS: i32 = 0x8000_000bu32 as i32;
const HEADER_BYTES: usize = 16;
const HSTRING_HEADER_BYTES: usize = 24;
const FASTPASS_MAGIC: u64 = 0x4653_5450_5354_5247;
const MAX_STRING_UNITS: u64 = 32 * 1024 * 1024;

type Outcome<T> = Result<T, ExitReason>;

macro_rules! hresult_arg {
    ($expression:expr) => {
        match $expression {
            Ok(value) => value,
            Err(code) => return Ok(code),
        }
    };
}

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

#[derive(Clone, Copy)]
enum Backing {
    Owned { data: u64, references: u32 },
    FastPass { source: u64 },
}

#[derive(Clone, Copy)]
struct Entry {
    len: u32,
    backing: Backing,
}

#[derive(Clone, Copy)]
struct PendingBuffer {
    data: u64,
    len: u32,
}

#[derive(Default)]
pub(crate) struct WinRt {
    heap: Option<u64>,
    empty: Option<u64>,
    strings: BTreeMap<u64, Entry>,
    buffers: BTreeMap<u64, PendingBuffer>,
    pub(super) ro_apartments: BTreeMap<u64, (bool, u32)>,
    pub(super) restricted_errors: BTreeMap<u64, super::com_ext::RestrictedErrorData>,
}

impl WinRt {
    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    fn empty_units(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(address) = self
            .empty
            .filter(|address| memory.read_u16(*address) == Ok(0))
        {
            return Some(address);
        }
        let heap = self.heap(memory)?;
        let allocation = memory.map_heap_allocation(heap, 2).ok()?;
        memory.write_u16(allocation, 0).ok()?;
        self.empty = Some(allocation);
        Some(allocation)
    }
}

pub(super) fn winrt(state: &ServicesState) -> std::sync::MutexGuard<'_, WinRt> {
    state.winrt.lock().expect("WinRT state")
}

fn checked_units_len(address: u64, len: u32) -> Result<u64, i32> {
    u64::from(len)
        .checked_mul(2)
        .and_then(|bytes| address.checked_add(bytes))
        .ok_or(E_INVALIDARG)
}

fn read_units(memory: &GuestMemory, address: u64, len: u32) -> Result<Vec<u16>, i32> {
    let bytes = usize::try_from(u64::from(len) * 2).map_err(|_| MEM_E_INVALID_SIZE)?;
    let mut raw = vec![0u8; bytes];
    memory
        .read_bytes(address, &mut raw)
        .map_err(|_| E_POINTER)?;
    Ok(raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .collect())
}

fn encode_units(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

fn allocate_owned(
    state: &ServicesState,
    memory: &mut GuestMemory,
    units: &[u16],
) -> Result<u64, i32> {
    if units.len() as u64 > MAX_STRING_UNITS {
        return Err(MEM_E_INVALID_SIZE);
    }
    let len = units.len();
    let bytes = HEADER_BYTES
        .checked_add((len + 1) * 2)
        .ok_or(MEM_E_INVALID_SIZE)?;
    let mut rt = winrt(state);
    let Some(heap) = rt.heap(memory) else {
        return Err(E_OUTOFMEMORY);
    };
    let base = memory
        .map_heap_allocation(heap, bytes)
        .map_err(|_| E_OUTOFMEMORY)?;
    let mut image = Vec::with_capacity(bytes);
    image.extend_from_slice(&(len as u64).to_le_bytes());
    image.extend_from_slice(&1u64.to_le_bytes());
    image.extend_from_slice(&encode_units(units));
    image.extend_from_slice(&0u16.to_le_bytes());
    if memory.write_bytes(base, &image).is_err() {
        memory.release_heap_allocation(heap, base);
        return Err(E_OUTOFMEMORY);
    }
    rt.strings.insert(
        base,
        Entry {
            len: len as u32,
            backing: Backing::Owned {
                data: base + HEADER_BYTES as u64,
                references: 1,
            },
        },
    );
    Ok(base)
}

pub(super) fn create_owned_hstring(
    state: &ServicesState,
    memory: &mut GuestMemory,
    units: &[u16],
) -> Option<u64> {
    allocate_owned(state, memory, units).ok()
}

fn entry(state: &ServicesState, string: u64) -> Option<Entry> {
    winrt(state).strings.get(&string).copied()
}

pub(super) fn units_of(
    state: &ServicesState,
    memory: &GuestMemory,
    string: u64,
) -> Result<Vec<u16>, i32> {
    if string == 0 {
        return Ok(Vec::new());
    }
    let Some(entry) = entry(state, string) else {
        return Err(E_INVALIDARG);
    };
    match entry.backing {
        Backing::Owned { data, .. } => read_units(memory, data, entry.len),
        Backing::FastPass { source } => {
            if entry.len == 0 {
                Ok(Vec::new())
            } else {
                let end = checked_units_len(source, entry.len)?;
                let terminator = memory.read_u16(end).map_err(|_| E_POINTER)?;
                if terminator != 0 {
                    return Err(E_INVALIDARG);
                }
                read_units(memory, source, entry.len)
            }
        }
    }
}

fn write_hresult_output(memory: &mut GuestMemory, output: u64, value: u64) -> Outcome<()> {
    memory.write_u64(output, value).map_err(fault)
}

/// WindowsCreateString: copy exactly `length` UTF-16 units into owned memory.
pub(crate) fn windows_create_string(
    context: &mut ServiceContext<'_>,
    source: u64,
    len: u32,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    if source == 0 && len != 0 {
        return Ok(E_POINTER);
    }
    if len == 0 {
        return Ok(S_OK);
    }
    hresult_arg!(checked_units_len(source, len));
    let units = hresult_arg!(read_units(context.memory, source, len));
    let handle = hresult_arg!(allocate_owned(context.state, context.memory, &units));
    write_hresult_output(context.memory, output, handle)?;
    Ok(S_OK)
}

/// WindowsCreateStringReference: create a fast-pass string over caller memory.
pub(crate) fn windows_create_string_reference(
    context: &mut ServiceContext<'_>,
    source: u64,
    len: u32,
    header: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 || header == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    if source == 0 && len != 0 {
        return Ok(E_POINTER);
    }
    hresult_arg!(
        context
            .memory
            .check_write(header, HSTRING_HEADER_BYTES)
            .map_err(|_| E_POINTER)
    );
    if len == 0 {
        return Ok(S_OK);
    }
    let end = hresult_arg!(checked_units_len(source, len));
    if hresult_arg!(context.memory.read_u16(end).map_err(|_| E_POINTER)) != 0 {
        return Ok(E_INVALIDARG);
    }
    let mut image = [0u8; HSTRING_HEADER_BYTES];
    image[..8].copy_from_slice(&FASTPASS_MAGIC.to_le_bytes());
    image[8..16].copy_from_slice(&source.to_le_bytes());
    image[16..20].copy_from_slice(&len.to_le_bytes());
    hresult_arg!(
        context
            .memory
            .write_bytes(header, &image)
            .map_err(|_| E_POINTER)
    );
    winrt(context.state).strings.insert(
        header,
        Entry {
            len,
            backing: Backing::FastPass { source },
        },
    );
    write_hresult_output(context.memory, output, header)?;
    Ok(S_OK)
}

/// WindowsDeleteString: decrement an owned reference. Null, empty and fast-pass are no-ops.
pub(crate) fn windows_delete_string(context: &mut ServiceContext<'_>, string: u64) -> Outcome<i32> {
    if string == 0 {
        return Ok(S_OK);
    }
    let mut rt = winrt(context.state);
    let Some(entry) = rt.strings.get(&string).copied() else {
        return Ok(S_OK);
    };
    let Backing::Owned { references, .. } = entry.backing else {
        return Ok(S_OK);
    };
    if references > 1 {
        if let Some(stored) = rt.strings.get_mut(&string) {
            stored.backing = Backing::Owned {
                data: string + HEADER_BYTES as u64,
                references: references - 1,
            };
        }
        if let Ok(count) = context.memory.read_u64(string + 8) {
            let _ = context
                .memory
                .write_u64(string + 8, count.saturating_sub(1));
        }
        return Ok(S_OK);
    }
    rt.strings.remove(&string);
    if let Some(heap) = rt.heap.filter(|heap| context.memory.has_heap(*heap))
        && !context.memory.release_heap_allocation(heap, string)
    {
        return Err(fault(MemoryError::UnmappedAddress(string)));
    }
    Ok(S_OK)
}

/// WindowsDuplicateString: owned strings share backing; fast-pass strings are copied.
pub(crate) fn windows_duplicate_string(
    context: &mut ServiceContext<'_>,
    string: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    if string == 0 {
        return Ok(S_OK);
    }
    let Some(mut found) = entry(context.state, string) else {
        return Ok(E_INVALIDARG);
    };
    match &mut found.backing {
        Backing::Owned { references, .. } => {
            *references = hresult_arg!(references.checked_add(1).ok_or(E_OUTOFMEMORY));
            winrt(context.state).strings.insert(string, found);
            if let Ok(count) = context.memory.read_u64(string + 8) {
                let _ = context
                    .memory
                    .write_u64(string + 8, count.saturating_add(1));
            }
            write_hresult_output(context.memory, output, string)?;
        }
        Backing::FastPass { .. } => {
            let units = hresult_arg!(units_of(context.state, context.memory, string));
            if units.is_empty() {
                return Ok(S_OK);
            }
            let copy = hresult_arg!(allocate_owned(context.state, context.memory, &units));
            write_hresult_output(context.memory, output, copy)?;
        }
    }
    Ok(S_OK)
}

/// WindowsGetStringLen: length in UTF-16 content units, excluding the terminator.
pub(crate) fn windows_get_string_len(
    context: &mut ServiceContext<'_>,
    string: u64,
) -> Outcome<u32> {
    if string == 0 {
        return Ok(0);
    }
    Ok(entry(context.state, string).map_or(0, |entry| entry.len))
}

/// WindowsGetStringRawBuffer: expose immutable UTF-16 storage and optional length.
pub(crate) fn windows_get_string_raw_buffer(
    context: &mut ServiceContext<'_>,
    string: u64,
    len: u64,
) -> Outcome<u64> {
    if string == 0 {
        if len != 0 && context.memory.write_u32(len, 0).is_err() {
            return Ok(0);
        }
        let Some(empty) = winrt(context.state).empty_units(context.memory) else {
            return Ok(0);
        };
        return Ok(empty);
    }
    let Some(found) = entry(context.state, string) else {
        return Ok(0);
    };
    if len != 0 && context.memory.write_u32(len, found.len).is_err() {
        return Ok(0);
    }
    match found.backing {
        Backing::Owned { data, .. } => Ok(data),
        Backing::FastPass { source } => {
            if found.len == 0 {
                Ok(winrt(context.state)
                    .empty_units(context.memory)
                    .unwrap_or(0))
            } else {
                Ok(source)
            }
        }
    }
}

/// WindowsIsStringEmpty: TRUE for null or zero content units.
pub(crate) fn windows_is_string_empty(
    context: &mut ServiceContext<'_>,
    string: u64,
) -> Outcome<u32> {
    Ok(u32::from(windows_get_string_len(context, string)? == 0))
}

/// WindowsCompareStringOrdinal: lexicographic comparison of UTF-16 code units.
pub(crate) fn windows_compare_string_ordinal(
    context: &mut ServiceContext<'_>,
    first: u64,
    second: u64,
    result: u64,
) -> Outcome<i32> {
    if result == 0 {
        return Ok(E_INVALIDARG);
    }
    let a = hresult_arg!(units_of(context.state, context.memory, first));
    let b = hresult_arg!(units_of(context.state, context.memory, second));
    let ordering = a.cmp(&b);
    let value = match ordering {
        std::cmp::Ordering::Less => -1i32,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    context
        .memory
        .write_u32(result, value as u32)
        .map_err(fault)?;
    Ok(S_OK)
}

/// WindowsConcatString: concatenate all units, including embedded NULs.
pub(crate) fn windows_concat_string(
    context: &mut ServiceContext<'_>,
    first: u64,
    second: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    let mut units = hresult_arg!(units_of(context.state, context.memory, first));
    let tail = hresult_arg!(units_of(context.state, context.memory, second));
    if (units.len() as u64) + (tail.len() as u64) > u64::from(u32::MAX) {
        return Ok(E_INVALIDARG);
    }
    units.extend_from_slice(&tail);
    if units.is_empty() {
        return Ok(S_OK);
    }
    let handle = hresult_arg!(allocate_owned(context.state, context.memory, &units));
    write_hresult_output(context.memory, output, handle)?;
    Ok(S_OK)
}

fn write_allocated_string(
    context: &mut ServiceContext<'_>,
    units: &[u16],
    output: u64,
) -> Outcome<i32> {
    if units.is_empty() {
        return Ok(S_OK);
    }
    if units.len() as u64 > MAX_STRING_UNITS {
        return Ok(MEM_E_INVALID_SIZE);
    }
    let handle = hresult_arg!(allocate_owned(context.state, context.memory, units));
    write_hresult_output(context.memory, output, handle)?;
    Ok(S_OK)
}

/// WindowsSubstring: copy the UTF-16 suffix beginning at a code-unit index.
pub(crate) fn windows_substring(
    context: &mut ServiceContext<'_>,
    string: u64,
    start_index: u32,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    let units = hresult_arg!(units_of(context.state, context.memory, string));
    if start_index as usize > units.len() {
        return Ok(E_BOUNDS);
    }
    write_allocated_string(context, &units[start_index as usize..], output)
}

/// WindowsSubstringWithSpecifiedLength: copy a bounded UTF-16 code-unit range.
pub(crate) fn windows_substring_with_specified_length(
    context: &mut ServiceContext<'_>,
    string: u64,
    start_index: u32,
    length: u32,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    if u64::from(start_index) + u64::from(length) > u64::from(u32::MAX) {
        return Ok(E_INVALIDARG);
    }
    let units = hresult_arg!(units_of(context.state, context.memory, string));
    let start = start_index as usize;
    let length = length as usize;
    if start > units.len() || length > units.len().saturating_sub(start) {
        return Ok(E_BOUNDS);
    }
    write_allocated_string(context, &units[start..start + length], output)
}

/// WindowsReplaceString: replace non-overlapping occurrences of one exact UTF-16 sequence.
pub(crate) fn windows_replace_string(
    context: &mut ServiceContext<'_>,
    string: u64,
    string_replaced: u64,
    string_replace_with: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    let source = hresult_arg!(units_of(context.state, context.memory, string));
    let needle = hresult_arg!(units_of(context.state, context.memory, string_replaced));
    if needle.is_empty() {
        return Ok(E_INVALIDARG);
    }
    let replacement = hresult_arg!(units_of(context.state, context.memory, string_replace_with));

    // First count non-overlapping matches so the required result length is
    // known before allocating attacker-controlled growth.
    let mut matches = 0usize;
    let mut position = 0usize;
    while position <= source.len().saturating_sub(needle.len()) {
        if source[position..position + needle.len()] == needle[..] {
            matches += 1;
            position += needle.len();
        } else {
            position += 1;
        }
    }
    let result_len = (source.len() as u64)
        .saturating_sub(matches as u64 * needle.len() as u64)
        .saturating_add(matches as u64 * replacement.len() as u64);
    if result_len > u64::from(u32::MAX) {
        return Ok(E_INVALIDARG);
    }
    if result_len > MAX_STRING_UNITS {
        return Ok(MEM_E_INVALID_SIZE);
    }
    if result_len == 0 {
        return Ok(S_OK);
    }

    let mut result = Vec::with_capacity(result_len as usize);
    position = 0;
    while position <= source.len().saturating_sub(needle.len()) {
        if source[position..position + needle.len()] == needle[..] {
            result.extend_from_slice(&replacement);
            position += needle.len();
        } else {
            result.push(source[position]);
            position += 1;
        }
    }
    result.extend_from_slice(&source[position..]);
    write_allocated_string(context, &result, output)
}

/// WindowsPreallocateStringBuffer: create mutable zeroed UTF-16 storage plus terminator.
pub(crate) fn windows_preallocate_string_buffer(
    context: &mut ServiceContext<'_>,
    len: u32,
    chars: u64,
    handle_out: u64,
) -> Outcome<i32> {
    if chars == 0 || handle_out == 0 {
        return Ok(E_POINTER);
    }
    write_hresult_output(context.memory, chars, 0)?;
    write_hresult_output(context.memory, handle_out, 0)?;
    if len == 0 {
        let Some(empty) = winrt(context.state).empty_units(context.memory) else {
            return Ok(E_OUTOFMEMORY);
        };
        write_hresult_output(context.memory, chars, empty)?;
        return Ok(S_OK);
    }
    if u64::from(len) > MAX_STRING_UNITS {
        return Ok(MEM_E_INVALID_SIZE);
    }
    let bytes = HEADER_BYTES + (len as usize + 1) * 2;
    let mut rt = winrt(context.state);
    let Some(heap) = rt.heap(context.memory) else {
        return Ok(E_OUTOFMEMORY);
    };
    let base = match context.memory.map_heap_allocation(heap, bytes) {
        Ok(base) => base,
        Err(_) => return Ok(E_OUTOFMEMORY),
    };
    let data = base + HEADER_BYTES as u64;
    if context
        .memory
        .write_bytes(data, &vec![0; (len as usize + 1) * 2])
        .is_err()
    {
        context.memory.release_heap_allocation(heap, base);
        return Ok(E_OUTOFMEMORY);
    }
    rt.buffers.insert(base, PendingBuffer { data, len });
    write_hresult_output(context.memory, chars, data)?;
    write_hresult_output(context.memory, handle_out, base)?;
    Ok(S_OK)
}

/// WindowsPromoteStringBuffer: freeze a valid pending buffer into an owned HSTRING.
pub(crate) fn windows_promote_string_buffer(
    context: &mut ServiceContext<'_>,
    buffer: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    write_hresult_output(context.memory, output, 0)?;
    if buffer == 0 {
        return Ok(S_OK);
    }
    let mut rt = winrt(context.state);
    let Some(pending) = rt.buffers.get(&buffer).copied() else {
        return Ok(E_INVALIDARG);
    };
    let terminator = pending.data + u64::from(pending.len) * 2;
    if hresult_arg!(context.memory.read_u16(terminator).map_err(|_| E_POINTER)) != 0 {
        return Ok(E_INVALIDARG);
    }
    rt.buffers.remove(&buffer);
    rt.strings.insert(
        buffer,
        Entry {
            len: pending.len,
            backing: Backing::Owned {
                data: pending.data,
                references: 1,
            },
        },
    );
    drop(rt);
    let _ = context.memory.write_u64(buffer, u64::from(pending.len));
    let _ = context.memory.write_u64(buffer + 8, 1);
    write_hresult_output(context.memory, output, buffer)?;
    Ok(S_OK)
}

/// WindowsDeleteStringBuffer: discard a pending, unpromoted buffer.
pub(crate) fn windows_delete_string_buffer(
    context: &mut ServiceContext<'_>,
    buffer: u64,
) -> Outcome<i32> {
    if buffer == 0 {
        return Ok(S_OK);
    }
    let mut rt = winrt(context.state);
    if rt.buffers.remove(&buffer).is_none() {
        return Ok(E_INVALIDARG);
    }
    if let Some(heap) = rt.heap.filter(|heap| context.memory.has_heap(*heap))
        && !context.memory.release_heap_allocation(heap, buffer)
    {
        return Err(fault(MemoryError::UnmappedAddress(buffer)));
    }
    Ok(S_OK)
}

fn trim(
    context: &mut ServiceContext<'_>,
    string: u64,
    trim_string: u64,
    output: u64,
    start: bool,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    write_hresult_output(context.memory, output, 0)?;
    let trim = hresult_arg!(units_of(context.state, context.memory, trim_string));
    if trim.is_empty() {
        return Ok(E_INVALIDARG);
    }
    let mut units = hresult_arg!(units_of(context.state, context.memory, string));
    if start {
        let count = units.iter().take_while(|unit| trim.contains(unit)).count();
        units.drain(..count);
    } else {
        while units.last().is_some_and(|unit| trim.contains(unit)) {
            units.pop();
        }
    }
    if units.is_empty() {
        return Ok(S_OK);
    }
    let handle = hresult_arg!(allocate_owned(context.state, context.memory, &units));
    write_hresult_output(context.memory, output, handle)?;
    Ok(S_OK)
}

pub(crate) fn windows_trim_string_start(
    context: &mut ServiceContext<'_>,
    string: u64,
    trim_string: u64,
    output: u64,
) -> Outcome<i32> {
    trim(context, string, trim_string, output, true)
}

pub(crate) fn windows_trim_string_end(
    context: &mut ServiceContext<'_>,
    string: u64,
    trim_string: u64,
    output: u64,
) -> Outcome<i32> {
    trim(context, string, trim_string, output, false)
}

/// WindowsStringHasEmbeddedNull: detect NUL before the declared length.
pub(crate) fn windows_string_has_embedded_null(
    context: &mut ServiceContext<'_>,
    string: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_INVALIDARG);
    }
    let units = hresult_arg!(units_of(context.state, context.memory, string));
    let embedded = units.contains(&0);
    context
        .memory
        .write_u32(output, u32::from(embedded))
        .map_err(fault)?;
    Ok(S_OK)
}
