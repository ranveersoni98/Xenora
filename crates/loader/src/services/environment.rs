// SPDX-License-Identifier: GPL-3.0-or-later

//! Environment block services. The environment starts empty - no host
//! variable passes through - and `SetEnvironmentVariable` maintains it:
//! queries answer case-insensitively with the documented size semantics,
//! expansion resolves `%name%` with unresolved names copied verbatim, and
//! the block strings come sorted upper-case first. The C runtime's own
//! `_environ` copy does not follow these writes, which is what Windows
//! programs observe: only the CRT's own `_putenv` would update that copy.

use super::codepages;
use super::{ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ServicesState};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::sync::Mutex;

const MAX_VALUE_UNITS: usize = 32_767;
// A UTF-16 unit takes at most three bytes in valid UTF-8.
const MAX_VALUE_UTF8_BYTES: usize = 3 * MAX_VALUE_UNITS;

// ---- typed environment services, one per catalog handler ----

/// ExpandEnvironmentStrings resolves each `%name%` against the process
/// environment exactly as documented: a name that resolves to nothing keeps
/// its percent signs verbatim, and the count of the copy, terminator
/// included, answers in the service's units in both the success return and
/// the required size.
pub(super) fn expand_environment_strings_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    source: u64,
    target: u64,
    capacity: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let fault = ExitReason::MemoryFault;
    // Read the source in the service's width.
    let mut input: Vec<u16> = Vec::new();
    loop {
        let unit = if wide {
            memory
                .read_u16(source + 2 * input.len() as u64)
                .map_err(fault)?
        } else {
            u16::from(memory.read_u8(source + input.len() as u64).map_err(fault)?)
        };
        if unit == 0 {
            break;
        }
        input.push(unit);
        if input.len() > 32768 {
            return Ok(0);
        }
    }

    // Expand each %name% against the process environment. A name that
    // resolves to nothing keeps its percent signs verbatim, the documented
    // behaviour.
    let mut output: Vec<u16> = Vec::new();
    let mut index = 0;
    while index < input.len() {
        if input[index] == u16::from(b'%')
            && let Some(end) = input[index + 1..]
                .iter()
                .position(|&unit| unit == u16::from(b'%'))
        {
            let close = index + 1 + end;
            // Only decode the token name. Literal units stay in their
            // original encoding even when a lookup cannot be made.
            let name_units = &input[index + 1..close];
            let name = if wide {
                String::from_utf16(name_units).ok()
            } else {
                let bytes = name_units.iter().map(|&unit| unit as u8).collect();
                String::from_utf8(bytes).ok()
            };
            if let Some(name) = name.filter(|name| !name.is_empty())
                && let Some(value) = state.environment_variable_value(&name)
            {
                if wide {
                    output.extend(value.encode_utf16());
                } else {
                    output.extend(value.bytes().map(u16::from));
                }
                index = close + 1;
                continue;
            }
        }
        output.push(input[index]);
        index += 1;
    }

    let mut bytes: Vec<u8> = Vec::new();
    for unit in &output {
        if wide {
            bytes.extend_from_slice(&unit.to_le_bytes());
        } else {
            bytes.push(*unit as u8);
        }
    }

    let needed = output.len() as u64 + 1;
    if needed > capacity {
        // A small buffer answers the required size; what it holds is
        // undefined, and nothing is written here.
        return Ok(needed);
    }
    bytes.extend_from_slice(if wide { &[0, 0] } else { &[0] });
    memory.write_bytes(target, &bytes).map_err(fault)?;
    Ok(needed)
}

/// GetEnvironmentStringsW hands the caller its own copy of the environment
/// block from the process heap exactly as documented, because the
/// documentation requires the caller to free it with FreeEnvironmentStringsW.
pub(super) fn get_environment_strings_w_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let bytes: Vec<u8> = environment_units(state)
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    let length = bytes.len();
    let target = memory
        .map_heap_allocation(PROCESS_HEAP, length)
        .unwrap_or(0);
    if target == 0 {
        return Ok(0);
    }
    if memory.write_bytes(target, &bytes).is_err() {
        return Ok(0);
    }
    Ok(target)
}

/// The narrow environment block gives its copies their own allocation owner
/// exactly as the handwritten service did, so neither the wide release nor
/// a process-heap free can release them.
pub(super) fn get_environment_strings_narrow_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    let units = environment_units(state);
    let (bytes, _) = codepages::encode(
        codepages::resolve(437).expect("the OEM page is served"),
        &units,
        b'?',
    );

    let Some(heap) = narrow_heap(&state.narrow_environment_heap, memory) else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    let Ok(target) = memory.map_heap_allocation(heap, bytes.len()) else {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    };
    if let Err(error) = memory.write_bytes(target, &bytes) {
        memory.release_heap_allocation(heap, target);
        return Err(ExitReason::MemoryFault(error));
    }
    Ok(target)
}

/// FreeEnvironmentStringsW releases the block copy exactly as documented.
pub(super) fn free_environment_strings_w_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    block: u64,
) -> Result<u64, ExitReason> {
    if block != 0 && memory.release_heap_allocation(PROCESS_HEAP, block) {
        Ok(1)
    } else {
        state.fail(teb, ERROR_INVALID_PARAMETER, 0)
    }
}

/// FreeEnvironmentStringsA releases a narrow block copy exactly as
/// documented, against the narrow copies' own allocation owner.
pub(super) fn free_environment_strings_a_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    block: u64,
) -> Result<u64, ExitReason> {
    let heap = *state
        .narrow_environment_heap
        .lock()
        .expect("narrow environment heap");
    if block != 0 && heap.is_some_and(|heap| memory.release_heap_allocation(heap, block)) {
        Ok(1)
    } else {
        state.fail(teb, ERROR_INVALID_PARAMETER, 0)
    }
}

/// SetEnvironmentVariable sets and deletes variables exactly as documented:
/// the name must be non-empty and free of '=', a null value deletes the
/// variable, and the C runtime's own copy does not follow, which is what
/// Windows programs observe.
pub(super) fn set_environment_variable_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    name_ptr: u64,
    value_ptr: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    if name_ptr == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let name = if wide {
        String::from_utf16_lossy(&read_wide(memory, name_ptr, 32_768)?)
    } else {
        let bytes = read_narrow_bytes(memory, name_ptr, 32_768)?;
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if name.is_empty() || name.contains('=') {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let value = if value_ptr == 0 {
        None
    } else if wide {
        let units = read_wide(memory, value_ptr, MAX_VALUE_UNITS)?;
        if units.len() > MAX_VALUE_UNITS {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        Some(String::from_utf16_lossy(&units))
    } else {
        let bytes = read_narrow_bytes(memory, value_ptr, MAX_VALUE_UTF8_BYTES)?;
        let value = String::from_utf8_lossy(&bytes);
        if bytes.len() > MAX_VALUE_UTF8_BYTES || value.encode_utf16().count() > MAX_VALUE_UNITS {
            return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        Some(value.into_owned())
    };
    state.set_environment_variable(&name, value.as_deref());
    Ok(1)
}

fn environment_units(state: &ServicesState) -> Vec<u16> {
    let entries = state.environment_block_entries();
    let mut units = Vec::new();
    for (name, value) in &entries {
        units.extend(name.encode_utf16());
        units.push(u16::from(b'='));
        units.extend(value.encode_utf16());
        units.push(0);
    }
    units.push(0);
    if entries.is_empty() {
        units.push(0);
    }
    units
}

fn narrow_heap(stored: &Mutex<Option<u64>>, memory: &mut GuestMemory) -> Option<u64> {
    let mut stored = stored.lock().expect("narrow environment heap");
    if let Some(heap) = *stored
        && memory.has_heap(heap)
    {
        return Some(heap);
    }
    let heap = memory.create_private_heap(0)?;
    *stored = Some(heap);
    Some(heap)
}

/// Read the UTF-16 code units through the first terminator or one past the limit.
fn read_wide(memory: &GuestMemory, address: u64, limit: usize) -> Result<Vec<u16>, ExitReason> {
    let mut units = Vec::new();
    loop {
        let unit = memory
            .read_u16(address + 2 * units.len() as u64)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        if unit == 0 {
            break;
        }
        units.push(unit);
        if units.len() > limit {
            break;
        }
    }
    Ok(units)
}

/// Read narrow bytes through the first terminator or one past the byte limit.
fn read_narrow_bytes(
    memory: &GuestMemory,
    address: u64,
    limit: usize,
) -> Result<Vec<u8>, ExitReason> {
    let mut bytes = Vec::new();
    loop {
        let byte = memory
            .read_u8(address + bytes.len() as u64)
            .map_err(crate::cpu::ExitReason::MemoryFault)?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
        if bytes.len() > limit {
            break;
        }
    }
    Ok(bytes)
}
