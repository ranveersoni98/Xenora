// SPDX-License-Identifier: GPL-3.0-or-later
//
//! Bounded readers for the Microsoft x64 EH3 metadata Clang emits.
//!
//! The layouts are the public LLVM Win64 emitter's `FuncInfo`, unwind map,
//! try-block map, handler type, `ThrowInfo`, catchable-type array and
//! catchable-type records. They are image-relative on x64. This module only
//! describes scalar exception objects and ordinary non-polymorphic class objects;
//! copy-constructor records and virtual-base adjustment remain explicit
//! boundaries.

use super::{at, fault};
use crate::cpu::ExitReason;
use crate::memory::GuestMemory;

pub(super) const CXX_EXCEPTION: u32 = 0xE06D_7363;
pub(super) const CXX_MAGIC: u64 = 0x1993_0520;
pub(super) const FUNCINFO_MAGIC: u32 = 0x1993_0522;

pub(super) const HANDLER_CONST: u32 = 0x1;
pub(super) const HANDLER_VOLATILE: u32 = 0x2;
pub(super) const HANDLER_REFERENCE: u32 = 0x8;

pub(super) const TYPE_SIMPLE_SCALAR: u32 = 0x1;
pub(super) const THROW_CONST: u32 = 0x1;
pub(super) const THROW_VOLATILE: u32 = 0x2;

pub(super) const EH_SYNCHRONOUS: u32 = 0x1;

const MAX_EH_ENTRIES: u32 = 4096;
const MAX_CATCHABLE_TYPES: u32 = 64;
const MAX_TYPE_NAME: usize = 512;
/// Maximum bytes accepted for one ordinary class exception object.
const MAX_CLASS_OBJECT_BYTES: u32 = 64;

#[derive(Clone, Copy, Debug)]
pub(super) struct FuncInfo {
    pub(super) max_state: i32,
    pub(super) unwind_map: u64,
    pub(super) try_count: u32,
    pub(super) try_map: u64,
    pub(super) ip_count: u32,
    pub(super) ip_map: u64,
    pub(super) unwind_help: i32,
    pub(super) flags: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct UnwindEntry {
    pub(super) to_state: i32,
    pub(super) action: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TryBlock {
    pub(super) low: i32,
    pub(super) high: i32,
    pub(super) catch_high: i32,
    pub(super) catch_count: u32,
    pub(super) handlers: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Handler {
    pub(super) adjectives: u32,
    pub(super) type_descriptor: u64,
    pub(super) object_offset: i32,
    pub(super) funclet: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CatchableType {
    pub(super) type_descriptor: u64,
    pub(super) size: u32,
    pub(super) class_object: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ThrowInfo {
    pub(super) attributes: u32,
    pub(super) destructor: u64,
    pub(super) types: Vec<CatchableType>,
}

fn u32_at(memory: &GuestMemory, address: u64) -> Result<u32, ExitReason> {
    memory.read_u32(address).map_err(fault)
}

fn i32_at(memory: &GuestMemory, address: u64) -> Result<i32, ExitReason> {
    Ok(u32_at(memory, address)? as i32)
}

fn rva(memory: &GuestMemory, base: u64, address: u64) -> Result<u64, ExitReason> {
    at(base, u64::from(u32_at(memory, address)?))
}

fn entries(count: u32, each: u64, table: u64) -> Result<(), ExitReason> {
    let bytes = u64::from(count)
        .checked_mul(each)
        .ok_or(ExitReason::InvalidUnwind)?;
    at(table, bytes).map(|_| ())
}

/// Read the `FuncInfo` whose RVA is stored at `data`, the x64 unwind handler
/// data slot. Unsupported magic, dynamic exception-specification data and
/// unreasonable counts are explicit failures.
pub(super) fn func_info(
    memory: &GuestMemory,
    data: u64,
    image_base: u64,
) -> Result<FuncInfo, ExitReason> {
    let address = rva(memory, image_base, data)?;
    if u32_at(memory, address)? != FUNCINFO_MAGIC {
        return Err(ExitReason::InvalidUnwind);
    }
    let max_state = i32_at(memory, at(address, 4)?)?;
    let unwind_map = rva(memory, image_base, at(address, 8)?)?;
    let try_count = u32_at(memory, at(address, 12)?)?;
    let try_map = rva(memory, image_base, at(address, 16)?)?;
    let ip_count = u32_at(memory, at(address, 20)?)?;
    let ip_map = rva(memory, image_base, at(address, 24)?)?;
    let unwind_help = i32_at(memory, at(address, 28)?)?;
    let expect_list = u32_at(memory, at(address, 32)?)?;
    let flags = u32_at(memory, at(address, 36)?)?;
    if max_state < 0
        || max_state as u32 > MAX_EH_ENTRIES
        || try_count > MAX_EH_ENTRIES
        || ip_count == 0
        || ip_count > MAX_EH_ENTRIES
        || expect_list != 0
    {
        return Err(ExitReason::InvalidUnwind);
    }
    entries(max_state as u32, 8, unwind_map)?;
    entries(try_count, 20, try_map)?;
    entries(ip_count, 8, ip_map)?;
    Ok(FuncInfo {
        max_state,
        unwind_map,
        try_count,
        try_map,
        ip_count,
        ip_map,
        unwind_help,
        flags,
    })
}

pub(super) fn unwind_entry(
    memory: &GuestMemory,
    info: &FuncInfo,
    state: i32,
    image_base: u64,
) -> Result<UnwindEntry, ExitReason> {
    if state < 0 || state >= info.max_state {
        return Err(ExitReason::InvalidUnwind);
    }
    let address = at(info.unwind_map, 8 * state as u64)?;
    Ok(UnwindEntry {
        to_state: i32_at(memory, address)?,
        action: optional_rva(memory, image_base, at(address, 4)?)?,
    })
}

pub(super) fn try_block(
    memory: &GuestMemory,
    info: &FuncInfo,
    index: u32,
) -> Result<TryBlock, ExitReason> {
    if index >= info.try_count {
        return Err(ExitReason::InvalidUnwind);
    }
    let address = at(info.try_map, 20 * u64::from(index))?;
    let catch_count = u32_at(memory, at(address, 12)?)?;
    let handlers = memory.read_u32(at(address, 16)?).map_err(fault)?;
    Ok(TryBlock {
        low: i32_at(memory, address)?,
        high: i32_at(memory, at(address, 4)?)?,
        catch_high: i32_at(memory, at(address, 8)?)?,
        catch_count,
        handlers: u64::from(handlers),
    })
}

pub(super) fn handler(
    memory: &GuestMemory,
    try_block: TryBlock,
    index: u32,
    image_base: u64,
) -> Result<Handler, ExitReason> {
    if index >= try_block.catch_count || try_block.catch_count > MAX_EH_ENTRIES {
        return Err(ExitReason::InvalidUnwind);
    }
    // Try-block maps store the handler-array RVA image-relatively. They are
    // read here rather than in `try_block` so a zero-count zero-RVA array is
    // never accidentally dereferenced.
    let handlers = at(image_base, try_block.handlers)?;
    let address = at(handlers, 20 * u64::from(index))?;
    Ok(Handler {
        adjectives: u32_at(memory, address)?,
        type_descriptor: optional_rva(memory, image_base, at(address, 4)?)?,
        object_offset: i32_at(memory, at(address, 8)?)?,
        funclet: rva(memory, image_base, at(address, 12)?)?,
    })
}

/// The EH state in effect at `control_pc`: the state attached to the last
/// sorted IP map entry at or before it, or -1 before the first entry.
pub(super) fn state_at(
    memory: &GuestMemory,
    info: &FuncInfo,
    image_base: u64,
    control_pc: u64,
) -> Result<i32, ExitReason> {
    let mut state = -1;
    let mut previous_ip = 0;
    for index in 0..info.ip_count {
        let address = at(info.ip_map, 8 * u64::from(index))?;
        let ip = rva(memory, image_base, address)?;
        if index != 0 && ip < previous_ip {
            return Err(ExitReason::InvalidUnwind);
        }
        if ip > control_pc {
            break;
        }
        state = i32_at(memory, at(address, 4)?)?;
        previous_ip = ip;
    }
    Ok(state)
}

/// Resolve one image-relative field only when it is nonzero.
fn optional_rva(memory: &GuestMemory, base: u64, address: u64) -> Result<u64, ExitReason> {
    let value = u32_at(memory, address)?;
    if value == 0 {
        Ok(0)
    } else {
        at(base, u64::from(value))
    }
}

/// Read and validate the supported subset of a `ThrowInfo`. Scalar objects and
/// ordinary non-polymorphic class objects are accepted; copy constructors,
/// virtual bases and other type shapes are refused rather than silently mishandled.
pub(super) fn throw_info(
    memory: &GuestMemory,
    address: u64,
    throw_base: u64,
) -> Result<ThrowInfo, ExitReason> {
    let attributes = u32_at(memory, address)?;
    let destructor = optional_rva(memory, throw_base, at(address, 4)?)?;
    let forward = optional_rva(memory, throw_base, at(address, 8)?)?;
    let array = rva(memory, throw_base, at(address, 12)?)?;
    if forward != 0 {
        return Err(ExitReason::InvalidUnwind);
    }
    let count = u32_at(memory, array)?;
    if count == 0 || count > MAX_CATCHABLE_TYPES {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut types = Vec::with_capacity(count as usize);
    for index in 0..count {
        let catchable = rva(memory, throw_base, at(array, 4 + 4 * u64::from(index))?)?;
        let properties = u32_at(memory, catchable)?;
        let type_descriptor = rva(memory, throw_base, at(catchable, 4)?)?;
        let member_displacement = i32_at(memory, at(catchable, 8)?)?;
        let base_pointer_displacement = i32_at(memory, at(catchable, 12)?)?;
        let virtual_displacement = i32_at(memory, at(catchable, 16)?)?;
        let size = u32_at(memory, at(catchable, 20)?)?;
        let copy_constructor = optional_rva(memory, throw_base, at(catchable, 24)?)?;
        let scalar = properties & TYPE_SIMPLE_SCALAR != 0;
        let class_object = properties == 0;
        if !(scalar || class_object)
            || size == 0
            || size > if scalar { 16 } else { MAX_CLASS_OBJECT_BYTES }
            || copy_constructor != 0
            // Only class objects can carry an exception-object destructor.
            // Scalar storage may be released at the end of its last handler.
            || (scalar && destructor != 0)
            || member_displacement != 0
            || base_pointer_displacement != -1
            || virtual_displacement != 0
        {
            return Err(ExitReason::InvalidUnwind);
        }
        types.push(CatchableType {
            type_descriptor,
            size,
            class_object,
        });
    }
    Ok(ThrowInfo {
        attributes,
        destructor,
        types,
    })
}

/// The decorated type name in a Microsoft RTTI type descriptor. The first
/// sixteen bytes are the type-info vtable pointer and spare pointer.
pub(super) fn type_name(memory: &GuestMemory, type_descriptor: u64) -> Result<Vec<u8>, ExitReason> {
    let start = at(type_descriptor, 16)?;
    let mut name = Vec::new();
    for index in 0..MAX_TYPE_NAME {
        let byte = memory.read_u8(at(start, index as u64)?).map_err(fault)?;
        if byte == 0 {
            if name.is_empty() {
                return Err(ExitReason::InvalidUnwind);
            }
            return Ok(name);
        }
        name.push(byte);
    }
    Err(ExitReason::InvalidUnwind)
}

/// Whether a catch handler type matches one catchable type. Distinct images
/// can carry distinct scalar type-descriptor copies, so equality of the
/// decorated names is accepted after exact-address equality.
pub(super) fn same_type(
    memory: &GuestMemory,
    handler_type: u64,
    thrown_type: u64,
) -> Result<bool, ExitReason> {
    if handler_type == thrown_type {
        return Ok(true);
    }
    Ok(type_name(memory, handler_type)? == type_name(memory, thrown_type)?)
}

/// Microsoft CV qualification rule: a throw whose object type is const or
/// volatile requires at least that qualification on the catch type.
pub(super) fn qualifications_match(throw_attributes: u32, handler_adjectives: u32) -> bool {
    (throw_attributes & THROW_CONST == 0 || handler_adjectives & HANDLER_CONST != 0)
        && (throw_attributes & THROW_VOLATILE == 0 || handler_adjectives & HANDLER_VOLATILE != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn scalar_exception_metadata_cannot_name_a_destructor() {
        const BASE: u64 = 0x1_0000;
        const THROW: u64 = BASE + 0x10;
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("metadata image");
        // One ordinary four-byte scalar catchable type. The header fields
        // are image-relative, as emitted for Win64 EH3.
        memory.write_u32(THROW + 12, 0x100).unwrap();
        memory.write_u32(BASE + 0x100, 1).unwrap();
        memory.write_u32(BASE + 0x104, 0x200).unwrap();
        memory.write_u32(BASE + 0x200, TYPE_SIMPLE_SCALAR).unwrap();
        memory.write_u32(BASE + 0x204, 0x300).unwrap();
        memory.write_u32(BASE + 0x20c, u32::MAX).unwrap(); // Non-virtual PMD.
        memory.write_u32(BASE + 0x214, 4).unwrap();

        let scalar = throw_info(&memory, THROW, BASE).expect("ordinary scalar metadata");
        assert_eq!(scalar.destructor, 0);
        assert_eq!(scalar.types.len(), 1);
        assert_eq!(scalar.types[0].size, 4);
        assert!(!scalar.types[0].class_object);

        // A nonzero destructor field is inconsistent with scalar lifetime.
        // The shared metadata reader used in both raise and search must
        // reject it before any exception object or catch frame is installed.
        memory.write_u32(THROW + 4, 0x400).unwrap();
        assert!(matches!(
            throw_info(&memory, THROW, BASE),
            Err(ExitReason::InvalidUnwind)
        ));
    }
}
