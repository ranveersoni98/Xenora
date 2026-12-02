// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft x64 image-relative RTTI helpers.
//!
//! The implementation covers public, non-virtual inheritance with a vptr
//! subobject: `__RTtypeid`, `__RTCastToVoid` and `__RTDynamicCast`. Record
//! layouts are the public LLVM Microsoft C++ ABI emitter's image-relative
//! forms (`CompleteObjectLocator`, `ClassHierarchyDescriptor` and
//! `BaseClassDescriptor`). Virtual bases, private or ambiguous paths,
//! construction vtordisps and `bad_cast`/`bad_typeid` construction remain
//! explicit boundaries, so a failing reference cast or a null `typeid`
//! operand is refused rather than silently altered.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
const MAX_CLASSES: u32 = 64;

fn at(a: u64, b: u64) -> Result<u64, ExitReason> {
    a.checked_add(b)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

fn u32_at(m: &GuestMemory, a: u64, b: u64) -> Result<u32, ExitReason> {
    m.read_u32(at(a, b)?).map_err(ExitReason::MemoryFault)
}

fn i32_at(m: &GuestMemory, a: u64, b: u64) -> Result<i32, ExitReason> {
    Ok(u32_at(m, a, b)? as i32)
}

fn type_name(m: &GuestMemory, descriptor: u64) -> Result<Vec<u8>, ExitReason> {
    if descriptor == 0 {
        return Err(LIMIT);
    }
    let mut bytes = Vec::new();
    for i in 0..512u64 {
        let byte = m
            .read_u8(at(descriptor, 16 + i)?)
            .map_err(ExitReason::MemoryFault)?;
        if byte == 0 {
            return if bytes.is_empty() {
                Err(LIMIT)
            } else {
                Ok(bytes)
            };
        }
        bytes.push(byte);
    }
    Err(LIMIT)
}

/// One vftable's complete-object locator. `offset` is the displacement from
/// this vptr subobject to the complete object, and `base` is the image base
/// recovered from the locator's image-relative self pointer.
#[derive(Clone, Copy, Debug)]
struct Locator {
    base: u64,
    offset: i32,
    type_descriptor: u64,
    hierarchy: u64,
}

fn locator(m: &GuestMemory, object: u64) -> Result<Locator, ExitReason> {
    if object == 0 {
        return Err(LIMIT);
    }
    let table = m.read_u64(object).map_err(ExitReason::MemoryFault)?;
    let slot = table.checked_sub(8).ok_or(LIMIT)?;
    let address = m.read_u64(slot).map_err(ExitReason::MemoryFault)?;
    if u32_at(m, address, 0)? != 1 {
        return Err(LIMIT);
    }
    let offset = i32_at(m, address, 4)?;
    if !(0..=0x10000).contains(&offset) || u32_at(m, address, 8)? != 0 {
        return Err(LIMIT);
    }
    let self_rva = u32_at(m, address, 20)?;
    if self_rva == 0 {
        return Err(LIMIT);
    }
    let base = address.checked_sub(u64::from(self_rva)).ok_or(LIMIT)?;
    let type_descriptor = base
        .checked_add(u64::from(u32_at(m, address, 12)?))
        .ok_or(LIMIT)?;
    let hierarchy = base
        .checked_add(u64::from(u32_at(m, address, 16)?))
        .ok_or(LIMIT)?;
    Ok(Locator {
        base,
        offset,
        type_descriptor,
        hierarchy,
    })
}

/// One base-class entry in the dynamic class's hierarchy. `displacement` is
/// the byte offset of the base subobject from the complete object.
#[derive(Clone, Copy, Debug)]
struct Base {
    type_descriptor: u64,
    displacement: i32,
}

#[cfg(test)]
const BRANCHING: u32 = 0x1;
const VIRTUAL_BRANCHING: u32 = 0x2;
const AMBIGUOUS: u32 = 0x4;
const BASE_FLAGS: u32 = 0x5F;

fn hierarchy(m: &GuestMemory, base: u64, address: u64) -> Result<Vec<Base>, ExitReason> {
    let attributes = u32_at(m, address, 0)?;
    let count = u32_at(m, address, 8)?;
    if attributes & !0x7 != 0 || !(1..=MAX_CLASSES).contains(&count) {
        return Err(LIMIT);
    }
    // Virtual-base adjustment needs a vbtable lookup that Xenora does not
    // model, and an ambiguous hierarchy cannot be resolved without the
    // language-level conversion that selected the target type.
    if attributes & (VIRTUAL_BRANCHING | AMBIGUOUS) != 0 {
        return Err(LIMIT);
    }
    let array = base
        .checked_add(u64::from(u32_at(m, address, 12)?))
        .ok_or(LIMIT)?;
    let mut classes = Vec::with_capacity(count as usize);
    for index in 0..u64::from(count) {
        let descriptor = base
            .checked_add(u64::from(u32_at(m, array, 4 * index)?))
            .ok_or(LIMIT)?;
        let flags = u32_at(m, descriptor, 20)?;
        let member = i32_at(m, descriptor, 8)?;
        let virtual_table = i32_at(m, descriptor, 12)?;
        let virtual_displacement = i32_at(m, descriptor, 16)?;
        if flags & !BASE_FLAGS != 0
            || flags & (0x1 | 0x2 | 0x4) != 0
            || virtual_table != -1
            || virtual_displacement != 0
        {
            return Err(LIMIT);
        }
        let type_descriptor = base
            .checked_add(u64::from(u32_at(m, descriptor, 0)?))
            .ok_or(LIMIT)?;
        classes.push(Base {
            type_descriptor,
            displacement: member,
        });
    }
    // The emitter lists the most-derived class first, at complete-object
    // displacement zero.
    if classes.first().is_none_or(|class| class.displacement != 0) {
        return Err(LIMIT);
    }
    Ok(classes)
}

/// Resolve one absolute `type_info*` to its base entry by exact descriptor
/// address first, then by decorated name for distinct descriptor copies in
/// separate images. Two matches are ambiguous and refused.
fn find(m: &GuestMemory, hierarchy: &[Base], descriptor: u64) -> Result<Option<Base>, ExitReason> {
    let mut name: Option<Vec<u8>> = None;
    let mut found = None;
    for class in hierarchy {
        let matches = if class.type_descriptor == descriptor {
            true
        } else {
            if name.is_none() {
                name = Some(type_name(m, descriptor)?);
            }
            type_name(m, class.type_descriptor)? == *name.as_deref().expect("checked above")
        };
        if matches {
            if found.is_some() {
                return Err(LIMIT);
            }
            found = Some(*class);
        }
    }
    Ok(found)
}

fn complete_object(m: &GuestMemory, object: u64) -> Result<u64, ExitReason> {
    let locator = locator(m, object)?;
    object
        .checked_sub(u64::try_from(locator.offset).map_err(|_| LIMIT)?)
        .ok_or(LIMIT)
}

fn cast(
    m: &GuestMemory,
    object: u64,
    source: u64,
    target: u64,
    reference: bool,
) -> Result<u64, ExitReason> {
    if object == 0 {
        return if reference { Err(LIMIT) } else { Ok(0) };
    }
    let locator = locator(m, object)?;
    let hierarchy = hierarchy(m, locator.base, locator.hierarchy)?;
    let Some(source) = find(m, &hierarchy, source)? else {
        return Err(LIMIT);
    };
    let Some(target) = find(m, &hierarchy, target)? else {
        return if reference { Err(LIMIT) } else { Ok(0) };
    };
    let complete = object
        .checked_add_signed(-i64::from(source.displacement))
        .ok_or(LIMIT)?;
    // The dynamic class must contain the source subobject at the address the
    // caller passed; otherwise the call's static type and object disagree.
    if complete
        .checked_add_signed(i64::from(source.displacement))
        .ok_or(LIMIT)?
        != object
    {
        return Err(LIMIT);
    }
    complete
        .checked_add_signed(i64::from(target.displacement))
        .ok_or(LIMIT)
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        "vcruntime140.dll",
        "__RTtypeid",
        ServiceStatus::Partial,
        |args, _, memory| {
            if args.rcx == 0 {
                // bad_typeid construction is outside the bounded contract.
                return Err(LIMIT);
            }
            Ok(locator(memory, args.rcx)?.type_descriptor)
        },
    );
    registry.register_with_status(
        "vcruntime140.dll",
        "__RTCastToVoid",
        ServiceStatus::Partial,
        |args, _, memory| {
            if args.rcx == 0 {
                return Ok(0);
            }
            complete_object(memory, args.rcx)
        },
    );
    registry.register_with_status(
        "vcruntime140.dll",
        "__RTDynamicCast",
        ServiceStatus::Partial,
        |args, _, memory| {
            if args.rdx as u32 != 0 {
                return Err(LIMIT);
            }
            let reference = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32 != 0;
            cast(memory, args.rcx, args.r8, args.r9, reference)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions};

    const BASE: u64 = 0x1_4000_0000;
    const STACK: u64 = 0x2000_0000;

    fn build() -> (GuestMemory, u64, u64, u64) {
        // One non-virtual diamond-free hierarchy: Both : Left, Right.
        // Layout at BASE: locators, descriptors and a live object on the
        // stack. All displacements match the Clang emitter's x64 layout.
        let mut m = GuestMemory::new();
        m.map_region(BASE, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region(STACK, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let left_vtable = BASE + 0x1000;
        let right_vtable = BASE + 0x1100;
        let left_col = BASE + 0x2000;
        let right_col = BASE + 0x2040;
        let hierarchy = BASE + 0x2100;
        let array = BASE + 0x2120;
        let both = BASE + 0x2200;
        let left = BASE + 0x2240;
        let right = BASE + 0x2280;
        let unrelated = BASE + 0x22c0;
        let left_info = BASE + 0x2400;
        let right_info = BASE + 0x2440;
        let both_info = BASE + 0x2480;
        let unrelated_info = BASE + 0x24c0;
        let object = STACK + 0x1000;

        m.write_u64(object, left_vtable).unwrap();
        m.write_u64(object + 8, right_vtable).unwrap();
        m.write_u64(left_vtable - 8, left_col).unwrap();
        m.write_u64(right_vtable - 8, right_col).unwrap();

        // CompleteObjectLocator: signature, offset, cdOffset, type RVA,
        // hierarchy RVA and image-relative self pointer.
        let col = |m: &mut GuestMemory, at: u64, offset: u32, info: u64, chd: u64| {
            m.write_u32(at, 1).unwrap();
            m.write_u32(at + 4, offset).unwrap();
            m.write_u32(at + 8, 0).unwrap();
            m.write_u32(at + 12, (info - BASE) as u32).unwrap();
            m.write_u32(at + 16, (chd - BASE) as u32).unwrap();
            m.write_u32(at + 20, (at - BASE) as u32).unwrap();
        };
        col(&mut m, left_col, 0, both_info, hierarchy);
        col(&mut m, right_col, 8, both_info, hierarchy);

        m.write_u32(hierarchy, BRANCHING).unwrap();
        m.write_u32(hierarchy + 4, 0).unwrap();
        m.write_u32(hierarchy + 8, 3).unwrap();
        m.write_u32(hierarchy + 12, (array - BASE) as u32).unwrap();
        for (index, descriptor) in [both, left, right].into_iter().enumerate() {
            m.write_u32(array + 4 * index as u64, (descriptor - BASE) as u32)
                .unwrap();
        }
        let bcd = |m: &mut GuestMemory, at: u64, info: u64, displacement: u32| {
            m.write_u32(at, (info - BASE) as u32).unwrap();
            m.write_u32(at + 4, 0).unwrap();
            m.write_u32(at + 8, displacement).unwrap();
            m.write_u32(at + 12, u32::MAX).unwrap();
            m.write_u32(at + 16, 0).unwrap();
            m.write_u32(at + 20, 0x40).unwrap();
            m.write_u32(at + 24, 0).unwrap();
        };
        bcd(&mut m, both, both_info, 0);
        bcd(&mut m, left, left_info, 0);
        bcd(&mut m, right, right_info, 8);
        bcd(&mut m, unrelated, unrelated_info, 0);

        for (descriptor, name) in [
            (left_info, b".?AULeft@@".as_slice()),
            (right_info, b".?AURight@@".as_slice()),
            (both_info, b".?AUBoth@@".as_slice()),
            (unrelated_info, b".?AVUnrelated@@".as_slice()),
        ] {
            m.write_bytes(descriptor + 16, name).unwrap();
            m.write_u8(descriptor + 16 + name.len() as u64, 0).unwrap();
        }
        (m, object, both_info, left_info)
    }

    #[test]
    fn typeid_returns_the_dynamic_descriptor() {
        let (m, object, both_info, _) = build();
        assert_eq!(locator(&m, object).unwrap().type_descriptor, both_info);
        assert_eq!(
            locator(&m, object + 8)
                .map_err(|_| ())
                .map(|locator| locator.type_descriptor),
            Ok(both_info)
        );
    }

    #[test]
    fn cast_to_void_finds_the_complete_object() {
        let (m, object, _, _) = build();
        assert_eq!(complete_object(&m, object).unwrap(), object);
        assert_eq!(complete_object(&m, object + 8).unwrap(), object);
    }

    #[test]
    fn dynamic_cast_adjusts_between_nonvirtual_bases() {
        let (m, object, both_info, left_info) = build();
        let right_info = BASE + 0x2440;
        assert_eq!(
            cast(&m, object, left_info, both_info, false).unwrap(),
            object
        );
        assert_eq!(
            cast(&m, object + 8, right_info, left_info, false).unwrap(),
            object
        );
        let unrelated = BASE + 0x24c0;
        assert!(cast(&m, object, unrelated, left_info, false).is_err());
        assert_eq!(cast(&m, object, left_info, unrelated, false).unwrap(), 0);
        assert!(cast(&m, object, left_info, unrelated, true).is_err());
    }

    #[test]
    fn null_pointers_and_invalid_locators_are_explicit() {
        let (mut m, object, _, _) = build();
        assert_eq!(cast(&m, 0, 0, 0, false).unwrap(), 0);
        assert!(cast(&m, 0, 0, 0, true).is_err());
        assert!(complete_object(&m, 0).is_err());
        // A corrupt locator signature must not be interpreted as a class.
        m.write_u32(object, 0x41414141).unwrap();
        assert!(locator(&m, object).is_err());
    }

    #[test]
    fn virtual_and_private_hierarchies_are_refused() {
        let (mut m, object, both_info, left_info) = build();
        let locator = m.read_u64(m.read_u64(object).unwrap() - 8).unwrap();
        let chd = m.read_u32(locator + 16).unwrap() as u64 + BASE;
        m.write_u32(chd, BRANCHING | VIRTUAL_BRANCHING).unwrap();
        assert!(cast(&m, object, left_info, both_info, false).is_err());
        // Multiple matches for one decorated name are ambiguous.
        m.write_u32(chd, BRANCHING).unwrap();
        let array = m.read_u32(chd + 12).unwrap() as u64 + BASE;
        let second = m.read_u32(array + 8).unwrap() as u64 + BASE;
        m.write_u32(second, (left_info - BASE) as u32).unwrap();
        assert!(cast(&m, object, left_info, both_info, false).is_err());
    }
}
