// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 `_Lockit` guards, mutex helpers and the shared CRT
//! locale lock.
//!
//! The public Microsoft STL `stl/src/xlock.cpp` and `stl/src/xmtx.cpp` at
//! commit `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` define the operations.
//! `_Mtxinit` initializes guest-owned critical-section storage with the
//! documented 4000 spin count; `_Mtxlock`/`_Mtxunlock` enter and leave it
//! through the existing guest critical-section and scheduler paths, so a
//! competing guest thread blocks and resumes exactly as a kernel32 critical
//! section user does. The eight raw lock slots and the CRT locale lock are
//! hidden critical sections shared by every import spelling: the locale
//! lock taken through `msvcp140.dll`, `ucrtbase.dll` or the pinned locale
//! API-set is one lock. `_Lockit` members follow the thiscall contract: the
//! four-byte guard records the raw kind, kind zero is the locale lock,
//! kinds one to seven select the raw slots and kinds outside are documented
//! no-ops, while a negative index is undefined in the runtime and reported
//! explicitly here. The legacy static helpers apply the documented
//! mask-to-slot rule instead. Releasing an unowned lock is an explicit
//! boundary, matching the critical-section primitive.

use super::ServicesState;
use super::synch::{self, CS_SIZE, initialize_section, leave_section};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, PROCESS_HEAP};

const SPIN: u64 = 4000;
const SLOTS: u64 = 8;
const LOCALE_SLOT: u64 = SLOTS; // hidden section index 8 of the shared block
const GUARD_OFFSET: u64 = 0;

/// Hidden critical-section storage for the eight raw slots plus the shared
/// locale lock, lazily initialized inside the guest heap.
fn hidden_base(state: &ServicesState, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    let mut slot = state
        .msvc_lockit_slots
        .lock()
        .map_err(|_| synch::unsupported::<u64>().unwrap_err())?;
    if let Some(base) = *slot {
        return Ok(base);
    }
    let bytes = (CS_SIZE as u64) * (SLOTS + 1);
    let base = memory
        .map_heap_allocation(PROCESS_HEAP, bytes as usize)
        .map_err(ExitReason::MemoryFault)?;
    for index in 0..=SLOTS {
        initialize_section(state, memory, base + index * CS_SIZE as u64, SPIN)?;
    }
    *slot = Some(base);
    Ok(base)
}

fn lock_slot(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u64,
) -> Result<u64, ExitReason> {
    let base = hidden_base(state, memory)?;
    // The blocking enter registers the scheduler-visible park: parking
    // through the bare `enter_section` + `blocked` pair left the waiter
    // probe-invisible and starvable by a spinning third thread.
    synch::enter_section_blocking(state, memory, teb, base + index * CS_SIZE as u64)?;
    Ok(0)
}

fn unlock_slot(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u64,
) -> Result<u64, ExitReason> {
    let base = hidden_base(state, memory)?;
    leave_section(state, memory, base + index * CS_SIZE as u64, teb)?;
    Ok(0)
}

/// The documented member behavior: write the raw kind into the four-byte
/// guard, then take the locale lock for kind zero, a raw slot for kinds one
/// to seven and nothing beyond. Negative kinds index before the array in
/// the native runtime, which is undefined; report explicitly.
fn guard_ctor(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    kind: i32,
    teb: u64,
) -> Result<u64, ExitReason> {
    if object == 0 {
        return Err(ExitReason::MemoryFault(
            crate::memory::MemoryError::UnmappedAddress(0),
        ));
    }
    memory
        .write_u32(object + GUARD_OFFSET, kind as u32)
        .map_err(ExitReason::MemoryFault)?;
    if kind < 0 {
        return synch::unsupported();
    }
    if kind == 0 {
        return lock_slot(state, memory, teb, LOCALE_SLOT);
    }
    if kind < 8 {
        return lock_slot(state, memory, teb, kind as u64);
    }
    Ok(0)
}

fn guard_dtor(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    teb: u64,
) -> Result<u64, ExitReason> {
    let kind = memory
        .read_u32(object + GUARD_OFFSET)
        .map_err(ExitReason::MemoryFault)? as i32;
    if kind < 0 {
        return synch::unsupported();
    }
    if kind == 0 {
        return unlock_slot(state, memory, teb, LOCALE_SLOT);
    }
    if kind < 8 {
        return unlock_slot(state, memory, teb, kind as u64);
    }
    Ok(0)
}

/// The legacy static helpers: kind zero takes the locale lock and every
/// other kind selects a raw slot through the documented mask.
fn legacy_lock(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    kind: i32,
    lock: bool,
) -> Result<u64, ExitReason> {
    let slot = if kind == 0 {
        LOCALE_SLOT
    } else {
        (kind & 7) as u64
    };
    if lock {
        lock_slot(state, memory, teb, slot)
    } else {
        unlock_slot(state, memory, teb, slot)
    }
}

fn read_c_string(memory: &GuestMemory, ptr: u64, max: usize) -> Result<Vec<u8>, ExitReason> {
    if ptr == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for i in 0..max {
        let b = memory
            .read_u8(ptr.checked_add(i as u64).ok_or(ExitReason::MemoryFault(
                crate::memory::MemoryError::Overflow,
            ))?)
            .map_err(ExitReason::MemoryFault)?;
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err(synch::unsupported::<u64>().unwrap_err())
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
        .write_u8(addr + bytes.len() as u64, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(addr)
}

fn locinfo_ctor(
    memory: &mut GuestMemory,
    this: u64,
    _category: u32,
    name_ptr: u64,
) -> Result<u64, ExitReason> {
    for off in (0..64).step_by(8) {
        memory
            .write_u64(this + off, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    let name = read_c_string(memory, name_ptr, 256)?;
    if name.is_empty() || name == b"C" {
        return Ok(this);
    }
    let owned = write_owned_string(memory, &name)?;
    memory
        .write_u64(this, owned)
        .map_err(ExitReason::MemoryFault)?;
    synch::unsupported()
}

fn locinfo_dtor(memory: &mut GuestMemory, this: u64) -> Result<u64, ExitReason> {
    let name = memory.read_u64(this).map_err(ExitReason::MemoryFault)?;
    if name != 0 {
        let _ = memory.release_heap_allocation(PROCESS_HEAP, name);
        memory.write_u64(this, 0).map_err(ExitReason::MemoryFault)?;
    }
    Ok(this)
}

// ---- typed implementations, one per catalog handler ----

/// `_Mtxinit`: initialize the guest-owned critical-section storage.
pub(super) fn mtx_init_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
) -> Result<u64, ExitReason> {
    if !initialize_section(state, memory, object, SPIN)? {
        return synch::unsupported();
    }
    Ok(0)
}

/// `_Mtxdst`: delete the guest-owned critical-section storage.
pub(super) fn mtx_dst_typed(state: &ServicesState, object: u64) -> Result<u64, ExitReason> {
    synch::delete_section(state, object)?;
    Ok(0)
}

/// `_Mtxlock`: enter the section, parking through the cooperative machinery
/// when it is contended.
pub(super) fn mtx_lock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<u64, ExitReason> {
    // As in `lock_slot`: the blocking enter owns the contended park so
    // the scheduler probe can confirm readiness at release time.
    synch::enter_section_blocking(state, memory, teb, object)?;
    Ok(0)
}

/// `_Mtxunlock`: leave the section.
pub(super) fn mtx_unlock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<u64, ExitReason> {
    leave_section(state, memory, object, teb)?;
    Ok(0)
}

/// `_lock_locales`: the shared CRT locale lock, one slot in the lazily
/// allocated array.
pub(super) fn lock_locales_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    lock_slot(state, memory, teb, LOCALE_SLOT)
}

/// `_unlock_locales`: release the shared CRT locale lock.
pub(super) fn unlock_locales_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    unlock_slot(state, memory, teb, LOCALE_SLOT)
}

/// `??0_Lockit@std@@QEAA@XZ`: the default guard constructor takes the locale
/// lock, as the documented member behavior selects for kind zero.
pub(super) fn lockit_ctor_default_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<u64, ExitReason> {
    guard_ctor(state, memory, object, 0, teb)
}

/// `??0_Lockit@std@@QEAA@H@Z`: the kind constructor, selecting the slot the
/// documented mask selects.
pub(super) fn lockit_ctor_kind_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    guard_ctor(state, memory, object, kind as i32, teb)
}

/// `??1_Lockit@std@@QEAA@XZ`: the guard destructor releases the slot the
/// constructor took.
pub(super) fn lockit_dtor_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<u64, ExitReason> {
    guard_dtor(state, memory, object, teb)
}

/// `?_Lockit_ctor@_Lockit@std@@SAXH@Z`: the legacy static lock by kind.
pub(super) fn lockit_legacy_ctor_kind_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    legacy_lock(state, memory, teb, kind as i32, true)
}

/// `?_Lockit_dtor@_Lockit@std@@SAXH@Z`: the legacy static unlock by kind.
pub(super) fn lockit_legacy_dtor_kind_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    legacy_lock(state, memory, teb, kind as i32, false)
}

/// `?_Lockit_ctor@_Lockit@std@@SAXPEAV12@@Z`: the object form, slot zero.
pub(super) fn lockit_static_ctor_object_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
) -> Result<u64, ExitReason> {
    lock_slot(state, memory, teb, 0)
}

/// `?_Lockit_ctor@_Lockit@std@@SAXPEAV12@H@Z`: the object-and-kind form
/// writes the masked kind into the object and takes the slot it selects.
pub(super) fn lockit_static_ctor_object_kind_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    let kind = kind as i32;
    if kind == 0 {
        lock_slot(state, memory, teb, LOCALE_SLOT)
    } else {
        let masked = (kind & 7) as u32;
        memory_write(memory, object, masked)?;
        lock_slot(state, memory, teb, u64::from(masked))
    }
}

/// `?_Lockit_dtor@_Lockit@std@@SAXPEAV12@@Z`: the object form reads the slot
/// the constructor wrote and releases it.
pub(super) fn lockit_static_dtor_object_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    object: u64,
) -> Result<u64, ExitReason> {
    let index = memory.read_u32(object).map_err(ExitReason::MemoryFault)?;
    if index >= 8 {
        return synch::unsupported();
    }
    unlock_slot(state, memory, teb, u64::from(index))
}

/// `??0_Locinfo@std@@QEAA@HPEBD@Z`: the locale object constructor.
pub(super) fn locinfo_ctor_typed(
    memory: &mut GuestMemory,
    this: u64,
    category: u32,
    name: u64,
) -> Result<u64, ExitReason> {
    locinfo_ctor(memory, this, category, name)
}

/// `??1_Locinfo@std@@QEAA@XZ`: the locale object destructor.
pub(super) fn locinfo_dtor_typed(memory: &mut GuestMemory, this: u64) -> Result<u64, ExitReason> {
    locinfo_dtor(memory, this)
}

fn memory_write(memory: &mut GuestMemory, object: u64, value: u32) -> Result<(), ExitReason> {
    if object == 0 {
        return Err(ExitReason::MemoryFault(
            crate::memory::MemoryError::UnmappedAddress(0),
        ));
    }
    memory
        .write_u32(object, value)
        .map_err(ExitReason::MemoryFault)
}
