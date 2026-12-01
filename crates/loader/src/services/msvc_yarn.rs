// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 release `_Yarn` string ownership.
//!
//! The public Microsoft STL `stl/inc/xlocinfo` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines every entry point in
//! this family. `_Yarn<_Elem>` is two fields: a pointer to an owned
//! null-terminated copy at offset zero and one `_Elem` terminator at offset
//! eight. The default constructor leaves the pointer null and the terminator
//! zero; `c_str()` and `_C_str()` answer the embedded terminator while empty,
//! and `empty()`/`_Empty()` test the pointer, not the first character. Copying
//! a non-null pointer calls the inline `_Ntcts_dup_dbg`, which uses
//! `malloc(sizeof(_Elem) * (length + 1))`; assignment and destruction release
//! the previous pointer with `free` before storing null.
//!
//! The Microsoft x64 object facts below come from the public header and the
//! emitted calls of original callers, not from Windows measurement. The
//! Microsoft mangling spells the element types `D` (`char`), `_W`
//! (`wchar_t`) and `G` (`unsigned short`); both wide forms use two-byte
//! little-endian units. The release DLL exports constructors, destructor,
//! both assignment forms, the four observers and the private `_Tidy` for all
//! three specializations.
//!
//! Copies own distinct storage and self-assignment is a no-op because the
//! source and destination pointers are compared before anything is freed.
//! This implementation uses the process heap already shared by the guest CRT,
//! so a pointer released here is a block the guest allocator also knows. A
//! string longer than one million units, an invalid object pointer and an
//! object pointer that does not own a live heap block are explicit stops: the
//! native runtime has no bound and no way to report those states, and this
//! boundary must not turn them into successful no-ops.

use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

#[cfg(test)]
const MODULE: &str = "msvcp140.dll";
/// Offset of `_Myptr`.
const MYPTR: u64 = 0;
/// Offset of `_Nul`, the fallback terminator for an empty object.
const NUL: u64 = 8;
/// One million units is the same order as the other bounded string services.
const MAX_UNITS: u64 = 1 << 20;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

#[derive(Clone, Copy)]
enum Element {
    /// `char`: `D`, one byte per unit.
    Narrow,
    /// `wchar_t` (`_W`) or `unsigned short` (`G`): two bytes per unit.
    Wide,
}

impl Element {
    fn width(self) -> u64 {
        match self {
            Self::Narrow => 1,
            Self::Wide => 2,
        }
    }

    /// Read the source unit string that `_Ntcts_dup_dbg` would duplicate.
    /// The returned bytes exclude the terminator and stay in guest byte order.
    fn read_units(self, memory: &GuestMemory, source: u64) -> Result<Vec<u8>, ExitReason> {
        let width = self.width();
        let mut units = Vec::new();
        for index in 0..MAX_UNITS {
            let address = source
                .checked_add(index.checked_mul(width).ok_or(LIMIT)?)
                .ok_or(LIMIT)?;
            match self {
                Self::Narrow => {
                    let byte = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
                    if byte == 0 {
                        return Ok(units);
                    }
                    units.push(byte);
                }
                Self::Wide => {
                    let unit = memory.read_u16(address).map_err(ExitReason::MemoryFault)?;
                    if unit == 0 {
                        return Ok(units);
                    }
                    units.extend_from_slice(&unit.to_le_bytes());
                }
            }
        }
        Err(LIMIT)
    }

    fn write_terminator(self, memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
        match self {
            Self::Narrow => memory.write_u8(address, 0).map_err(ExitReason::MemoryFault),
            Self::Wide => memory
                .write_u16(address, 0)
                .map_err(ExitReason::MemoryFault),
        }
    }
}

fn field(object: u64, offset: u64) -> Result<u64, ExitReason> {
    if object == 0 {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)));
    }
    object.checked_add(offset).ok_or(LIMIT)
}

fn owned_pointer(memory: &GuestMemory, object: u64) -> Result<u64, ExitReason> {
    memory
        .read_u64(field(object, MYPTR)?)
        .map_err(ExitReason::MemoryFault)
}

/// Initialise both fields of caller-owned object storage.
fn reset(memory: &mut GuestMemory, object: u64, element: Element) -> Result<(), ExitReason> {
    memory
        .write_u64(field(object, MYPTR)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    element.write_terminator(memory, field(object, NUL)?)
}

/// `_Tidy`: release the owned copy, if any, and leave the object empty.
fn tidy(memory: &mut GuestMemory, object: u64, element: Element) -> Result<(), ExitReason> {
    let previous = owned_pointer(memory, object)?;
    if previous != 0 && !memory.release_heap_allocation(PROCESS_HEAP, previous) {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            previous,
        )));
    }
    reset(memory, object, element)
}

/// `_Ntcts_dup_dbg` against the shared guest heap. A failed allocation answers
/// null exactly as `malloc` does, leaving the destination empty.
fn duplicate(memory: &mut GuestMemory, source: u64, element: Element) -> Result<u64, ExitReason> {
    let units = element.read_units(memory, source)?;
    let bytes = units
        .len()
        .checked_add(element.width() as usize)
        .ok_or(LIMIT)?;
    let Ok(address) = memory.map_heap_allocation(PROCESS_HEAP, bytes) else {
        return Ok(0);
    };
    if !units.is_empty() {
        memory
            .write_bytes(address, &units)
            .map_err(ExitReason::MemoryFault)?;
    }
    element.write_terminator(memory, address + units.len() as u64)?;
    Ok(address)
}

/// `operator=(const _Elem*)` and the copy constructor's delegated operation.
fn assign_pointer(
    memory: &mut GuestMemory,
    object: u64,
    source: u64,
    element: Element,
) -> Result<u64, ExitReason> {
    if owned_pointer(memory, object)? == source {
        return Ok(object);
    }
    tidy(memory, object, element)?;
    if source != 0 {
        let owned = duplicate(memory, source, element)?;
        memory
            .write_u64(field(object, MYPTR)?, owned)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(object)
}

/// Register all eleven exported members of one `_Yarn` specialization.
pub(super) fn register(_registry: &mut ImportRegistry) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the Yarn string helper lifetimes, assignments and accessors
    // across the narrow and wide element families.
}

// ---- typed implementations, one per catalog handler ----

/// Default constructor (narrow elements): reset the object storage.
pub(super) fn yarn_default_ctor_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    reset(memory, object, Element::Narrow)?;
    Ok(object)
}

/// Pointer constructor (narrow elements): reset and copy the caller's string.
pub(super) fn yarn_pointer_ctor_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    reset(memory, object, Element::Narrow)?;
    assign_pointer(memory, object, source, Element::Narrow)
}

/// Copy constructor (narrow elements): duplicate the source object's string.
pub(super) fn yarn_copy_ctor_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
    source_object: u64,
) -> Result<u64, ExitReason> {
    if object == source_object {
        return Ok(object);
    }
    let source = owned_pointer(memory, source_object)?;
    reset(memory, object, Element::Narrow)?;
    assign_pointer(memory, object, source, Element::Narrow)
}

/// Destructor (narrow elements): release the owned copy.
pub(super) fn yarn_dtor_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    tidy(memory, object, Element::Narrow)?;
    Ok(object)
}

/// Copy assignment (narrow elements): replace the contents with the source object's string.
pub(super) fn yarn_copy_assign_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
    source_object: u64,
) -> Result<u64, ExitReason> {
    let source = owned_pointer(memory, source_object)?;
    assign_pointer(memory, object, source, Element::Narrow)
}

/// Pointer assignment (narrow elements): replace the contents with the caller's string.
pub(super) fn yarn_pointer_assign_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    assign_pointer(memory, object, source, Element::Narrow)
}

/// empty/_Empty (narrow elements): the documented emptiness query.
pub(super) fn yarn_empty_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    Ok(u64::from(owned_pointer(memory, object)? == 0))
}

/// c_str/_C_str (narrow elements): the owned string pointer, or the embedded terminator when empty.
pub(super) fn yarn_c_str_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let pointer = owned_pointer(memory, object)?;
    Ok(if pointer == 0 {
        field(object, NUL)?
    } else {
        pointer
    })
}

/// _Tidy (narrow elements): release the owned copy, answering the object.
pub(super) fn yarn_tidy_narrow_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    tidy(memory, object, Element::Narrow)?;
    Ok(object)
}

/// Default constructor (wide elements): reset the object storage.
pub(super) fn yarn_default_ctor_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    reset(memory, object, Element::Wide)?;
    Ok(object)
}

/// Pointer constructor (wide elements): reset and copy the caller's string.
pub(super) fn yarn_pointer_ctor_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    reset(memory, object, Element::Wide)?;
    assign_pointer(memory, object, source, Element::Wide)
}

/// Copy constructor (wide elements): duplicate the source object's string.
pub(super) fn yarn_copy_ctor_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
    source_object: u64,
) -> Result<u64, ExitReason> {
    if object == source_object {
        return Ok(object);
    }
    let source = owned_pointer(memory, source_object)?;
    reset(memory, object, Element::Wide)?;
    assign_pointer(memory, object, source, Element::Wide)
}

/// Destructor (wide elements): release the owned copy.
pub(super) fn yarn_dtor_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    tidy(memory, object, Element::Wide)?;
    Ok(object)
}

/// Copy assignment (wide elements): replace the contents with the source object's string.
pub(super) fn yarn_copy_assign_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
    source_object: u64,
) -> Result<u64, ExitReason> {
    let source = owned_pointer(memory, source_object)?;
    assign_pointer(memory, object, source, Element::Wide)
}

/// Pointer assignment (wide elements): replace the contents with the caller's string.
pub(super) fn yarn_pointer_assign_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
    source: u64,
) -> Result<u64, ExitReason> {
    assign_pointer(memory, object, source, Element::Wide)
}

/// empty/_Empty (wide elements): the documented emptiness query.
pub(super) fn yarn_empty_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    Ok(u64::from(owned_pointer(memory, object)? == 0))
}

/// c_str/_C_str (wide elements): the owned string pointer, or the embedded terminator when empty.
pub(super) fn yarn_c_str_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    let pointer = owned_pointer(memory, object)?;
    Ok(if pointer == 0 {
        field(object, NUL)?
    } else {
        pointer
    })
}

/// _Tidy (wide elements): release the owned copy, answering the object.
pub(super) fn yarn_tidy_wide_typed(
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    tidy(memory, object, Element::Wide)?;
    Ok(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, ServicesState, register_standard_services};
    use std::sync::Arc;

    const TEXT: u64 = 0x1000;
    const OBJECTS: u64 = 0x2000;
    const ALPHA: u64 = 0x1100;
    const SHORT: u64 = 0x1200;
    const EMPTY: u64 = 0x1300;
    const WIDE: u64 = 0x1400;
    const WIDE_ALT: u64 = 0x1450;
    const USHORT: u64 = 0x1500;
    const USHORT_ALT: u64 = 0x1550;
    const GAMMA: u64 = 0x1600;
    const DELTA: u64 = 0x1700;
    const EPSILON: u64 = 0x1800;
    const OMEGA: u64 = 0x1900;

    struct Rig {
        registry: ImportRegistry,
        cpu: CpuState,
        memory: GuestMemory,
    }

    impl Rig {
        fn new() -> Self {
            let mut registry = ImportRegistry::new();
            register_standard_services(
                &mut registry,
                Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
            );
            let mut memory = GuestMemory::new();
            memory
                .map_region(TEXT, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory
                .map_region(OBJECTS, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            for (address, text) in [
                (ALPHA, &b"alpha\0"[..]),
                (SHORT, &b"b\0"[..]),
                (EMPTY, &b"\0"[..]),
                (GAMMA, &b"gamma\0"[..]),
                (DELTA, &b"delta\0"[..]),
                (EPSILON, &b"epsil\0"[..]),
                (OMEGA, &b"omega\0"[..]),
            ] {
                memory.write_bytes(address, text).unwrap();
            }
            for (address, units) in [
                (WIDE, &[0x77_u16, 0x69, 0x64, 0x65, 0][..]),
                (WIDE_ALT, &[0x41_u16, 0x42, 0x43, 0x44, 0][..]),
                (USHORT, &[0x75_u16, 0x76, 0][..]),
                (USHORT_ALT, &[0x31_u16, 0x32, 0][..]),
            ] {
                for (index, unit) in units.iter().enumerate() {
                    memory.write_u16(address + index as u64 * 2, *unit).unwrap();
                }
            }
            Self {
                registry,
                cpu: CpuState::new(TEXT, 0x8000),
                memory,
            }
        }

        fn call(&mut self, symbol: &str, rcx: u64, rdx: u64) -> Result<u64, ExitReason> {
            let descriptor = self
                .registry
                .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
                .unwrap_or_else(|| panic!("missing {MODULE} import {symbol}"));
            let args = Win64Args {
                rcx,
                rdx,
                r8: 0,
                r9: 0,
                rsp: self.cpu.get(Register::Rsp),
            };
            (descriptor.handler)(&args, &mut self.cpu, &mut self.memory)
        }

        fn ok(&mut self, symbol: &str, rcx: u64, rdx: u64) -> u64 {
            self.call(symbol, rcx, rdx).unwrap()
        }
    }

    fn allocated(rig: &Rig, address: u64, bytes: usize) {
        assert_eq!(
            rig.memory.heap_allocation_size(PROCESS_HEAP, address),
            Some(bytes),
            "0x{address:x} is not a live {bytes}-byte process-heap block"
        );
    }

    /// A release must remove the live block. A second release attempt is
    /// rejected; this distinguishes a freed block from a later allocation
    /// that happens to reuse the same address.
    fn released(rig: &mut Rig, address: u64) {
        assert_eq!(
            rig.memory.heap_allocation_size(PROCESS_HEAP, address),
            None,
            "0x{address:x} still reports a live heap block"
        );
        assert!(
            !rig.memory.release_heap_allocation(PROCESS_HEAP, address),
            "0x{address:x} was freed twice"
        );
    }

    /// Committed heap bytes. Reassignment may legitimately reuse an address,
    /// so a stable total across equal-sized assignments is the leak check.
    fn heap_bytes(rig: &Rig) -> u64 {
        rig.memory.usage().2
    }

    #[test]
    fn yarn_char_owns_copies_and_releases_replaced_storage() {
        let mut rig = Rig::new();
        let object = OBJECTS;
        let other = OBJECTS + 0x100;
        let assign_pointer = "??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z";
        let assign_copy = "??4?$_Yarn@D@std@@QEAAAEAV01@AEBV01@@Z";
        let copy_ctor = "??0?$_Yarn@D@std@@QEAA@AEBV01@@Z";
        let dtor = "??1?$_Yarn@D@std@@QEAA@XZ";
        let tidy = "?_Tidy@?$_Yarn@D@std@@AEAAXXZ";
        let empty = "?empty@?$_Yarn@D@std@@QEBA_NXZ";
        let hidden_empty = "?_Empty@?$_Yarn@D@std@@QEBA_NXZ";
        let c_str = "?c_str@?$_Yarn@D@std@@QEBAPEBDXZ";
        let hidden_c_str = "?_C_str@?$_Yarn@D@std@@QEBAPEBDXZ";

        assert_eq!(rig.ok("??0?$_Yarn@D@std@@QEAA@XZ", object, 0), object);
        assert_eq!(rig.memory.read_u64(object).unwrap(), 0);
        assert_eq!(rig.memory.read_u8(object + 8).unwrap(), 0);
        assert_eq!(rig.ok(empty, object, 0), 1);
        assert_eq!(rig.ok(hidden_empty, object, 0), 1);
        assert_eq!(rig.ok(c_str, object, 0), object + 8);
        assert_eq!(rig.ok(hidden_c_str, object, 0), object + 8);

        assert_eq!(rig.ok(assign_pointer, object, ALPHA), object);
        let first = rig.memory.read_u64(object).unwrap();
        assert_ne!(first, 0);
        allocated(&rig, first, 6);
        let mut bytes = [0_u8; 6];
        rig.memory.read_bytes(first, &mut bytes).unwrap();
        assert_eq!(&bytes, b"alpha\0");
        assert_eq!(rig.ok(empty, object, 0), 0);
        assert_eq!(rig.ok(hidden_empty, object, 0), 0);
        assert_eq!(rig.ok(c_str, object, 0), first);
        assert_eq!(rig.ok(hidden_c_str, object, 0), first);
        let baseline = heap_bytes(&rig);

        assert_eq!(rig.ok(copy_ctor, other, object), other);
        let copy = rig.memory.read_u64(other).unwrap();
        assert_ne!(copy, first);
        allocated(&rig, copy, 6);
        let mut copied = [0_u8; 6];
        rig.memory.read_bytes(copy, &mut copied).unwrap();
        assert_eq!(copied, bytes);
        assert!(heap_bytes(&rig) > baseline);

        assert_eq!(rig.ok(assign_copy, object, object), object);
        assert_eq!(rig.memory.read_u64(object).unwrap(), first);
        assert_eq!(rig.ok(assign_pointer, object, first), object);
        assert_eq!(rig.memory.read_u64(object).unwrap(), first);

        // Reassignment frees the old block before installing the new copy.
        // The allocator may reuse that address, so the total live heap is the
        // ownership observation, not pointer identity.
        let before_reassign = heap_bytes(&rig);
        assert_eq!(rig.ok(assign_pointer, object, SHORT), object);
        let second = rig.memory.read_u64(object).unwrap();
        allocated(&rig, second, 2);
        let mut short_bytes = [0_u8; 2];
        rig.memory.read_bytes(second, &mut short_bytes).unwrap();
        assert_eq!(&short_bytes, b"b\0");
        assert_ne!(second, copy);
        assert_eq!(rig.ok(empty, object, 0), 0);
        assert_eq!(heap_bytes(&rig), before_reassign);

        assert_eq!(rig.ok(assign_copy, other, object), other);
        let copied_again = rig.memory.read_u64(other).unwrap();
        assert_ne!(copied_again, second);
        allocated(&rig, copied_again, 2);
        let mut assigned = [0_u8; 2];
        rig.memory.read_bytes(copied_again, &mut assigned).unwrap();
        assert_eq!(assigned, short_bytes);
        assert_eq!(heap_bytes(&rig), before_reassign);

        // Equal-size assignments must reuse one block. A missed free would
        // add a new live region on every iteration and grow the heap total.
        assert_eq!(rig.ok(assign_pointer, object, ALPHA), object);
        let repeat_baseline = heap_bytes(&rig);
        let mut repeated = 0;
        for (source, expected) in [
            (GAMMA, &b"gamma\0"[..]),
            (DELTA, &b"delta\0"[..]),
            (EPSILON, &b"epsil\0"[..]),
            (OMEGA, &b"omega\0"[..]),
            (ALPHA, &b"alpha\0"[..]),
        ] {
            assert_eq!(rig.ok(assign_pointer, object, source), object);
            repeated = rig.memory.read_u64(object).unwrap();
            allocated(&rig, repeated, 6);
            let mut text = [0_u8; 6];
            rig.memory.read_bytes(repeated, &mut text).unwrap();
            assert_eq!(&text, expected);
            assert_eq!(heap_bytes(&rig), repeat_baseline);
        }

        // Null assignment is an explicit release of the owned block.
        assert_eq!(rig.ok(assign_pointer, object, 0), object);
        released(&mut rig, repeated);
        assert_eq!(rig.memory.read_u64(object).unwrap(), 0);
        assert_eq!(rig.ok(empty, object, 0), 1);
        assert_eq!(rig.ok(hidden_empty, object, 0), 1);
        assert_eq!(rig.ok(c_str, object, 0), object + 8);
        assert_eq!(rig.ok(hidden_c_str, object, 0), object + 8);
        assert!(heap_bytes(&rig) < repeat_baseline);

        // _Tidy and destruction of another live object release their blocks.
        assert_eq!(rig.ok(tidy, other, 0), other);
        released(&mut rig, copied_again);
        assert_eq!(rig.memory.read_u64(other).unwrap(), 0);
        assert_eq!(rig.ok(dtor, other, 0), other);

        // An empty source still owns a one-unit block and is not empty():
        // the observers test the pointer, not the first character.
        assert_eq!(rig.ok(assign_pointer, object, EMPTY), object);
        let empty_owned = rig.memory.read_u64(object).unwrap();
        allocated(&rig, empty_owned, 1);
        assert_eq!(rig.memory.read_u8(empty_owned).unwrap(), 0);
        assert_eq!(rig.ok(empty, object, 0), 0);
        assert_eq!(rig.ok(c_str, object, 0), empty_owned);
        assert_eq!(rig.ok(tidy, object, 0), object);
        released(&mut rig, empty_owned);
        assert_eq!(rig.memory.read_u64(object).unwrap(), 0);
        assert_eq!(rig.ok(dtor, object, 0), object);

        assert_eq!(rig.ok("??0?$_Yarn@D@std@@QEAA@PEBD@Z", other, ALPHA), other);
        let constructed = rig.memory.read_u64(other).unwrap();
        allocated(&rig, constructed, 6);
        assert_eq!(rig.ok(dtor, other, 0), other);
        released(&mut rig, constructed);
    }

    #[test]
    fn yarn_wide_specializations_store_two_byte_units() {
        let mut rig = Rig::new();
        for (suffix, source, alternate, expected, alternate_expected, bytes) in [
            (
                "_W",
                WIDE,
                WIDE_ALT,
                &[0x77_u16, 0x69, 0x64, 0x65][..],
                &[0x41_u16, 0x42, 0x43, 0x44][..],
                10_usize,
            ),
            (
                "G",
                USHORT,
                USHORT_ALT,
                &[0x75_u16, 0x76][..],
                &[0x31_u16, 0x32][..],
                6,
            ),
        ] {
            let object = OBJECTS + 0x100;
            let ctor = format!("??0?$_Yarn@{suffix}@std@@QEAA@XZ");
            let assign = format!("??4?$_Yarn@{suffix}@std@@QEAAAEAV01@PEB{suffix}@Z");
            let empty = format!("?empty@?$_Yarn@{suffix}@std@@QEBA_NXZ");
            let hidden_empty = format!("?_Empty@?$_Yarn@{suffix}@std@@QEBA_NXZ");
            let c_str = format!("?c_str@?$_Yarn@{suffix}@std@@QEBAPEB{suffix}XZ");
            let hidden_c_str = format!("?_C_str@?$_Yarn@{suffix}@std@@QEBAPEB{suffix}XZ");
            let dtor = format!("??1?$_Yarn@{suffix}@std@@QEAA@XZ");

            assert_eq!(rig.ok(&ctor, object, 0), object);
            assert_eq!(rig.memory.read_u64(object).unwrap(), 0);
            assert_eq!(rig.memory.read_u16(object + 8).unwrap(), 0);
            assert_eq!(rig.ok(&empty, object, 0), 1);
            assert_eq!(rig.ok(&hidden_empty, object, 0), 1);
            assert_eq!(rig.ok(&c_str, object, 0), object + 8);
            assert_eq!(rig.ok(&hidden_c_str, object, 0), object + 8);

            assert_eq!(rig.ok(&assign, object, source), object);
            let owned = rig.memory.read_u64(object).unwrap();
            allocated(&rig, owned, bytes);
            assert_eq!(rig.ok(&empty, object, 0), 0);
            assert_eq!(rig.ok(&hidden_empty, object, 0), 0);
            assert_eq!(rig.ok(&c_str, object, 0), owned);
            assert_eq!(rig.ok(&hidden_c_str, object, 0), owned);
            let mut seen = Vec::new();
            for index in 0..expected.len() {
                seen.push(rig.memory.read_u16(owned + index as u64 * 2).unwrap());
            }
            assert_eq!(seen, expected);
            assert_eq!(
                rig.memory
                    .read_u16(owned + expected.len() as u64 * 2)
                    .unwrap(),
                0
            );
            let baseline = heap_bytes(&rig);

            let mut repeated = owned;
            for (address, want) in [(alternate, alternate_expected), (source, expected)] {
                assert_eq!(rig.ok(&assign, object, address), object);
                repeated = rig.memory.read_u64(object).unwrap();
                allocated(&rig, repeated, bytes);
                let mut got = Vec::new();
                for index in 0..want.len() {
                    got.push(rig.memory.read_u16(repeated + index as u64 * 2).unwrap());
                }
                assert_eq!(got, want);
                assert_eq!(
                    rig.memory
                        .read_u16(repeated + want.len() as u64 * 2)
                        .unwrap(),
                    0
                );
                assert_eq!(heap_bytes(&rig), baseline);
            }

            assert_eq!(rig.ok(&dtor, object, 0), object);
            released(&mut rig, repeated);
            assert_eq!(rig.memory.read_u64(object).unwrap(), 0);
            assert_eq!(rig.memory.read_u16(object + 8).unwrap(), 0);
            assert_eq!(rig.ok(&empty, object, 0), 1);
            assert_eq!(rig.ok(&hidden_empty, object, 0), 1);
            assert_eq!(rig.ok(&c_str, object, 0), object + 8);
            assert_eq!(rig.ok(&hidden_c_str, object, 0), object + 8);
        }
    }

    #[test]
    fn yarn_reports_invalid_object_and_unowned_pointer() {
        let mut rig = Rig::new();
        let object = OBJECTS;
        assert_eq!(
            rig.call("??0?$_Yarn@D@std@@QEAA@XZ", 0, 0),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)))
        );

        assert_eq!(rig.ok("??0?$_Yarn@D@std@@QEAA@XZ", object, 0), object);
        rig.memory.write_u64(object, ALPHA).unwrap();
        assert_eq!(
            rig.call("??1?$_Yarn@D@std@@QEAA@XZ", object, 0),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(ALPHA)))
        );
    }
}
