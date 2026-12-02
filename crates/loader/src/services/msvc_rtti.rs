// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft x64 image-relative RTTI, restricted to public, non-virtual,
//! single inheritance with a primary vptr at offset zero. No bad_cast
//! construction, construction displacement or multiple inheritance.
//! Layout reference: clang/lib/CodeGen/MicrosoftCXXABI.cpp.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
fn at(a: u64, b: u64) -> Result<u64, ExitReason> {
    a.checked_add(b)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}
fn u32_at(m: &GuestMemory, a: u64, b: u64) -> Result<u32, ExitReason> {
    m.read_u32(at(a, b)?).map_err(ExitReason::MemoryFault)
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
fn cast(
    m: &GuestMemory,
    object: u64,
    src: u64,
    dst: u64,
    reference: bool,
) -> Result<u64, ExitReason> {
    if object == 0 {
        return if reference { Err(LIMIT) } else { Ok(0) };
    }
    let source = type_name(m, src)?;
    let target = type_name(m, dst)?;
    let table = m.read_u64(object).map_err(ExitReason::MemoryFault)?;
    let locator = m
        .read_u64(table.checked_sub(8).ok_or(LIMIT)?)
        .map_err(ExitReason::MemoryFault)?;
    if u32_at(m, locator, 0)? != 1 || u32_at(m, locator, 4)? != 0 || u32_at(m, locator, 8)? != 0 {
        return Err(LIMIT);
    }
    let base = locator
        .checked_sub(u64::from(u32_at(m, locator, 20)?))
        .ok_or(LIMIT)?;
    let derived = type_name(m, at(base, u64::from(u32_at(m, locator, 12)?))?)?;
    let hierarchy = at(base, u64::from(u32_at(m, locator, 16)?))?;
    if u32_at(m, hierarchy, 0)? != 0 || u32_at(m, hierarchy, 4)? != 0 {
        return Err(LIMIT);
    }
    let count = u32_at(m, hierarchy, 8)?;
    if !(1..=64).contains(&count) {
        return Err(LIMIT);
    }
    let array = at(base, u64::from(u32_at(m, hierarchy, 12)?))?;
    let mut names = Vec::new();
    for i in 0..count {
        let desc = at(base, u64::from(u32_at(m, array, u64::from(i) * 4)?))?;
        // A public primary single-inheritance chain has zero member/vbase
        // displacement, no virtual-base table, and no private/ambiguous flags.
        if u32_at(m, desc, 4)? != count - i - 1
            || u32_at(m, desc, 8)? != 0
            || u32_at(m, desc, 12)? != u32::MAX
            || u32_at(m, desc, 16)? != 0
            || u32_at(m, desc, 20)? & !0x40 != 0
        {
            return Err(LIMIT);
        }
        let name = type_name(m, at(base, u64::from(u32_at(m, desc, 0)?))?)?;
        if names.contains(&name) {
            return Err(LIMIT);
        }
        names.push(name);
    }
    if names.first() != Some(&derived) || !names.contains(&source) {
        return Err(LIMIT);
    }
    if names.contains(&target) {
        Ok(object)
    } else if reference {
        Err(LIMIT)
    } else {
        Ok(0)
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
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
