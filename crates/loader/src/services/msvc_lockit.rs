// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 `std::_Lockit` and `std::_Locinfo` lifecycle services.
//!
//! The pinned public Microsoft STL headers at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` describe the contracts:
//! `stl/inc/yvals.h` declares `_Lockit` as a small lock object with ctor/dtor
//! taking an optional lock kind, and `_Locinfo` as a locale-name holder used by
//! classic locale/collation/ctype paths. `stl/inc/xlocinfo` exposes
//! `_Locinfo::_Locinfo(int, const char*)` and its destructor.
//!
//! This module provides a bounded synthetic implementation for startup/import
//! resolution: constructors initialize documented fields to safe deterministic
//! values, destructors release owned storage when present, and no host threading
//! or full locale database behavior is claimed. Unsupported/non-classic locale
//! names are treated as explicit boundaries where behavior would be ambiguous.
//!
//! All handlers only touch guest memory and argument registers.

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

const MODULE: &str = "msvcp140.dll";
const LOCKIT_CTOR: &str = "??0_Lockit@std@@QEAA@H@Z";
const LOCKIT_DTOR: &str = "??1_Lockit@std@@QEAA@XZ";
const LOCINFO_CTOR: &str = "??0_Locinfo@std@@QEAA@HPEBD@Z";
const LOCINFO_DTOR: &str = "??1_Locinfo@std@@QEAA@XZ";

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

fn field(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

fn read_c_string(memory: &GuestMemory, ptr: u64, max: usize) -> Result<Vec<u8>, ExitReason> {
    if ptr == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for i in 0..max {
        let b = memory
            .read_u8(field(ptr, i as u64)?)
            .map_err(ExitReason::MemoryFault)?;
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err(LIMIT)
}

fn write_owned_string(memory: &mut GuestMemory, bytes: &[u8]) -> Result<u64, ExitReason> {
    let size = bytes.len().saturating_add(1);
    let addr = memory
        .map_heap_allocation(PROCESS_HEAP, size)
        .map_err(ExitReason::MemoryFault)?;
    if !bytes.is_empty() {
        memory
            .write_bytes(addr, bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u8(field(addr, bytes.len() as u64)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(addr)
}

fn lockit_ctor(memory: &mut GuestMemory, this: u64, _kind: u32) -> Result<u64, ExitReason> {
    // Bounded synthetic lock object: zero 8-byte payload; no host lock state.
    memory
        .write_u64(field(this, 0)?, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(this)
}

fn lockit_dtor(_memory: &mut GuestMemory, this: u64) -> Result<u64, ExitReason> {
    Ok(this)
}

fn locinfo_ctor(
    memory: &mut GuestMemory,
    this: u64,
    _category: u32,
    name_ptr: u64,
) -> Result<u64, ExitReason> {
    // Bounded layout:
    // +0: name pointer (owned heap copy or 0 for classic/null)
    // +8: days/months/etc. pointers zeroed
    // ... up to +56 zeroed for safety.
    for off in (0..64).step_by(8) {
        memory
            .write_u64(field(this, off)?, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let name = read_c_string(memory, name_ptr, 256)?;
    if name.is_empty() || name == b"C" {
        return Ok(this);
    }
    // Non-classic names are an explicit boundary in this bounded slice.
    // Store the name for diagnostics/lifetime, but do not claim locale DB support.
    let owned = write_owned_string(memory, &name)?;
    memory
        .write_u64(field(this, 0)?, owned)
        .map_err(ExitReason::MemoryFault)?;
    Err(LIMIT)
}

fn locinfo_dtor(memory: &mut GuestMemory, this: u64) -> Result<u64, ExitReason> {
    let name = memory
        .read_u64(field(this, 0)?)
        .map_err(ExitReason::MemoryFault)?;
    if name != 0 {
        let _ = memory.release_heap_allocation(PROCESS_HEAP, name);
        memory
            .write_u64(field(this, 0)?, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(this)
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        MODULE,
        LOCKIT_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| lockit_ctor(memory, args.rcx, args.rdx as u32),
    );
    registry.register_with_status(
        MODULE,
        LOCKIT_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| lockit_dtor(memory, args.rcx),
    );
    registry.register_with_status(
        MODULE,
        LOCINFO_CTOR,
        ServiceStatus::Partial,
        move |args, _, memory| locinfo_ctor(memory, args.rcx, args.rdx as u32, args.r8),
    );
    registry.register_with_status(
        MODULE,
        LOCINFO_DTOR,
        ServiceStatus::Partial,
        move |args, _, memory| locinfo_dtor(memory, args.rcx),
    );
}
