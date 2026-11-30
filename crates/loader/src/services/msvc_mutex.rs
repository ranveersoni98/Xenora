// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140 mutex services, following the public STL
//! `mutex.cpp` and `__msvc_threads_core.hpp` contracts. The mutex object is
//! the 80-byte `_Mtx_internal_imp_t`: type at offset 0, the critical-section
//! storage at offset 8 with the SRW lock cell at offset 16, the owning thread
//! identifier as a 32-bit Windows long at offset 72 and the recursion count
//! at offset 76. Exclusive admission shares the Win32 SRW machinery and the
//! cooperative scheduler, so a blocked guest worker never blocks the host.

use super::events::TICKS_PER_MILLI;
use super::msvc_xtime::{Timespec64, diff_to_millis2, timespec64_get_sys};
use super::threads::SrwMode;
use super::{ServicesState, synch};
use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

const MTX_TYPE: u64 = 0;
const MTX_CRITICAL_SECTION: u64 = 8;
pub(crate) const MTX_SRW_LOCK: u64 = 16;
const MTX_THREAD_ID: u64 = 72;
const MTX_COUNT: u64 = 76;
const MTX_SIZE: usize = 80;

const MTX_PLAIN: u32 = 0x01;
const MTX_RECURSIVE: u32 = 0x100;

const THRD_SUCCESS: u64 = 0;
const THRD_NOMEM: u64 = 1;
const THRD_BUSY: u64 = 3;
const THRD_TIMEDOUT: u64 = 4;

pub(crate) const UNOWNED: i32 = -1;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// Add a fixed field offset to a guest mutex address. A fuzzed or corrupt
/// object pointer near the top of the address space must fault instead of
/// wrapping into mapped low memory.
fn field_address(mtx: u64, offset: u64) -> Result<u64, ExitReason> {
    mtx.checked_add(offset)
        .ok_or_else(|| fault(MemoryError::Overflow))
}

/// Validate the whole documented object before any field is read or written.
/// Field-by-field access alone could accept an object whose last bytes spill
/// into unmapped or protected memory, which would let a partial operation
/// mutate an invalid object.
fn validate_object(
    memory: &GuestMemory,
    mtx: u64,
    required: &'static str,
) -> Result<(), ExitReason> {
    if mtx == 0 {
        return Err(fault(MemoryError::UnmappedAddress(0)));
    }
    field_address(mtx, MTX_SIZE as u64)?;
    memory
        .validate_access(mtx, MTX_SIZE, required)
        .map_err(fault)
}

fn read_type(memory: &GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    validate_object(memory, mtx, "read")?;
    memory
        .read_u32(field_address(mtx, MTX_TYPE)?)
        .map_err(fault)
}

fn read_thread_id(memory: &GuestMemory, mtx: u64) -> Result<i32, ExitReason> {
    validate_object(memory, mtx, "read")?;
    memory
        .read_u32(field_address(mtx, MTX_THREAD_ID)?)
        .map(|v| v as i32)
        .map_err(fault)
}

pub(crate) fn read_count(memory: &GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    validate_object(memory, mtx, "read")?;
    memory
        .read_u32(field_address(mtx, MTX_COUNT)?)
        .map_err(fault)
}

pub(crate) fn write_thread_id(
    memory: &mut GuestMemory,
    mtx: u64,
    id: i32,
) -> Result<(), ExitReason> {
    validate_object(memory, mtx, "write")?;
    memory
        .write_u32(field_address(mtx, MTX_THREAD_ID)?, id as u32)
        .map_err(fault)
}

pub(crate) fn write_count(
    memory: &mut GuestMemory,
    mtx: u64,
    count: u32,
) -> Result<(), ExitReason> {
    validate_object(memory, mtx, "write")?;
    memory
        .write_u32(field_address(mtx, MTX_COUNT)?, count)
        .map_err(fault)
}

fn increment_count(memory: &mut GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    let count = read_count(memory, mtx)?;
    let next = count
        .checked_add(1)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    write_count(memory, mtx, next)?;
    Ok(next)
}

fn decrement_count(memory: &mut GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    let count = read_count(memory, mtx)?;
    let next = count
        .checked_sub(1)
        .ok_or_else(|| fault(MemoryError::Overflow))?;
    write_count(memory, mtx, next)?;
    Ok(next)
}

fn init_in_situ(memory: &mut GuestMemory, mtx: u64, kind: u32) -> Result<(), ExitReason> {
    validate_object(memory, mtx, "write")?;
    // Placement-new of the sixteen-byte `_Stl_critical_section` clears the
    // unused word and the SRW cell; the rest of the 64-byte storage is
    // caller memory the constructor does not touch.
    memory
        .write_u64(field_address(mtx, MTX_CRITICAL_SECTION)?, 0)
        .map_err(fault)?;
    memory
        .write_u64(field_address(mtx, MTX_SRW_LOCK)?, 0)
        .map_err(fault)?;
    write_thread_id(memory, mtx, UNOWNED)?;
    memory
        .write_u32(field_address(mtx, MTX_TYPE)?, kind)
        .map_err(fault)?;
    write_count(memory, mtx, 0)
}

/// The blocking lock admission shared by the plain fast path and the
/// infinite slow path. Acquisition is retried whole after a wake, so no
/// mutex field is written before the SRW cell is owned.
fn admit(
    state: &ServicesState,
    memory: &mut GuestMemory,
    mtx: u64,
    teb: u64,
    current: i32,
) -> Result<(), ExitReason> {
    if read_thread_id(memory, mtx)? != current {
        synch::acquire_srw(
            state,
            memory,
            field_address(mtx, MTX_SRW_LOCK)?,
            teb,
            SrwMode::Exclusive,
        )?;
    }
    Ok(())
}

fn lock(
    state: &ServicesState,
    memory: &mut GuestMemory,
    mtx: u64,
    teb: u64,
) -> Result<u64, ExitReason> {
    let kind = read_type(memory, mtx)?;
    let current = state.thread_id_of(teb) as i32;
    if (kind & !MTX_RECURSIVE) == MTX_PLAIN {
        admit(state, memory, mtx, teb, current)?;
        if read_thread_id(memory, mtx)? != current {
            write_thread_id(memory, mtx, current)?;
        }
        increment_count(memory, mtx)?;
        return Ok(THRD_SUCCESS);
    }
    admit(state, memory, mtx, teb, current)?;
    let count = increment_count(memory, mtx)?;
    if count > 1 {
        if (kind & MTX_RECURSIVE) != MTX_RECURSIVE {
            write_count(memory, mtx, count - 1)?;
            return Ok(THRD_BUSY);
        }
    } else {
        write_thread_id(memory, mtx, current)?;
    }
    Ok(THRD_SUCCESS)
}

fn trylock(
    state: &ServicesState,
    memory: &mut GuestMemory,
    mtx: u64,
    teb: u64,
) -> Result<u64, ExitReason> {
    let kind = read_type(memory, mtx)?;
    let current = state.thread_id_of(teb) as i32;
    let acquired = if read_thread_id(memory, mtx)? != current {
        synch::try_acquire_srw(
            state,
            memory,
            field_address(mtx, MTX_SRW_LOCK)?,
            teb,
            SrwMode::Exclusive,
        )?
    } else {
        true
    };
    if !acquired {
        return Ok(THRD_BUSY);
    }
    let count = increment_count(memory, mtx)?;
    if count > 1 {
        if (kind & MTX_RECURSIVE) != MTX_RECURSIVE {
            write_count(memory, mtx, count - 1)?;
            return Ok(THRD_BUSY);
        }
    } else {
        write_thread_id(memory, mtx, current)?;
    }
    Ok(THRD_SUCCESS)
}

/// `_Mtx_timedlock`: one shared path for every kind, exactly as the public
/// `mtx_do_lock` does. A null target is the infinite wait — the plain lock
/// admission. A zero or already-expired target tries the acquisition once
/// without blocking; any other target parks the caller on the slim lock with
/// a wake deadline, so the cooperative scheduler retries the admission when
/// the mutex is released or when the deadline passes, whichever comes first.
/// The export maps the busy answer to timed-out, so the caller only ever
/// observes success or timed-out.
fn timedlock(
    state: &ServicesState,
    memory: &mut GuestMemory,
    mtx: u64,
    teb: u64,
    xt: u64,
) -> Result<u64, ExitReason> {
    if xt == 0 {
        return lock(state, memory, mtx, teb);
    }
    let kind = read_type(memory, mtx)?;
    let current = state.thread_id_of(teb) as i32;
    let target = Timespec64::read(memory, xt)?;
    if read_thread_id(memory, mtx)? != current {
        // An already-passed deadline never parks the caller, so the expired
        // and zero targets share the single-try path. The conversion rounds
        // the remaining time up to whole milliseconds, so the wake can never
        // precede the documented target.
        let zeroish = target.sec < 0 || (target.sec == 0 && target.nsec <= 0);
        let deadline = if zeroish {
            0
        } else {
            let now = timespec64_get_sys(state.clock.as_ref());
            let millis = diff_to_millis2(target, now);
            if millis <= 0 {
                0
            } else {
                state
                    .clock
                    .performance_count()
                    .saturating_add(millis as u64 * TICKS_PER_MILLI)
            }
        };
        match synch::acquire_srw_timed(
            state,
            memory,
            field_address(mtx, MTX_SRW_LOCK)?,
            teb,
            SrwMode::Exclusive,
            deadline,
        )? {
            synch::LockOutcome::Acquired => {}
            synch::LockOutcome::TimedOut => return Ok(THRD_TIMEDOUT),
        }
    }
    let count = increment_count(memory, mtx)?;
    if count > 1 {
        if (kind & MTX_RECURSIVE) != MTX_RECURSIVE {
            write_count(memory, mtx, count - 1)?;
            return Ok(THRD_TIMEDOUT);
        }
    } else {
        write_thread_id(memory, mtx, current)?;
    }
    Ok(THRD_SUCCESS)
}

pub(super) fn register(_registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the in-situ and allocating lifetime pairs, the admission
    // operations and the inspection accessors.
}

// ---- typed implementations, one per catalog handler ----

/// `_Mtx_init_in_situ`: initialize the caller-owned storage with the kind
/// the caller selects.
pub(super) fn mtx_init_in_situ_typed(
    memory: &mut GuestMemory,
    mtx: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    init_in_situ(memory, mtx, kind)?;
    Ok(0)
}

/// `_Mtx_destroy_in_situ`: release semantics — the assert is debug-only and
/// destruction is a no-op.
pub(super) fn mtx_destroy_in_situ_typed() -> Result<u64, ExitReason> {
    Ok(0)
}

/// `_Mtx_init`: allocate and initialize the object, answering the documented
/// thread-error codes.
pub(super) fn mtx_init_typed(
    memory: &mut GuestMemory,
    out: u64,
    kind: u32,
) -> Result<u64, ExitReason> {
    memory.write_u64(out, 0).map_err(fault)?;
    let result = memory.map_heap_allocation(PROCESS_HEAP, MTX_SIZE);
    let mtx = match result {
        Ok(mtx) => mtx,
        Err(_) => return Ok(THRD_NOMEM),
    };
    init_in_situ(memory, mtx, kind)?;
    memory.write_u64(out, mtx).map_err(fault)?;
    Ok(THRD_SUCCESS)
}

/// `_Mtx_destroy`: release the object, faulting on storage the heap does not
/// carry exactly as the handwritten service faulted.
pub(super) fn mtx_destroy_typed(memory: &mut GuestMemory, mtx: u64) -> Result<u64, ExitReason> {
    if mtx != 0 && !memory.release_heap_allocation(PROCESS_HEAP, mtx) {
        return Err(fault(MemoryError::UnmappedAddress(mtx)));
    }
    Ok(0)
}

/// `_Mtx_lock`: exclusive admission, parking through the cooperative
/// machinery when the mutex is contended.
pub(super) fn mtx_lock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mtx: u64,
) -> Result<u64, ExitReason> {
    lock(state, memory, mtx, teb)
}

/// `_Mtx_trylock`: admission without parking, the busy answer documented.
pub(super) fn mtx_trylock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mtx: u64,
) -> Result<u64, ExitReason> {
    trylock(state, memory, mtx, teb)
}

/// `_Mtx_timedlock`: admission with the deadline the caller computes.
pub(super) fn mtx_timedlock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mtx: u64,
    target: u64,
) -> Result<u64, ExitReason> {
    timedlock(state, memory, mtx, teb, target)
}

/// `_Mtx_unlock`: release one recursion level, freeing the mutex exactly
/// when the count reaches zero.
pub(super) fn mtx_unlock_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mtx: u64,
) -> Result<u64, ExitReason> {
    let count = decrement_count(memory, mtx)?;
    if count == 0 {
        write_thread_id(memory, mtx, UNOWNED)?;
        synch::release_srw(
            state,
            memory,
            field_address(mtx, MTX_SRW_LOCK)?,
            teb,
            SrwMode::Exclusive,
        )?;
    }
    Ok(THRD_SUCCESS)
}

/// `_Mtx_current_owns`: the documented ownership query.
pub(super) fn mtx_current_owns_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    mtx: u64,
) -> Result<u64, ExitReason> {
    let owns = read_count(memory, mtx)? != 0
        && read_thread_id(memory, mtx)? == state.thread_id_of(teb) as i32;
    Ok(u64::from(owns))
}

/// `_Mtx_getconcrtcs`: the address of the critical-section storage inside
/// the object, validated exactly as the handwritten service validated it.
pub(super) fn mtx_getconcrtcs_typed(memory: &mut GuestMemory, mtx: u64) -> Result<u64, ExitReason> {
    validate_object(memory, mtx, "read")?;
    field_address(mtx, MTX_CRITICAL_SECTION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const BASE: u64 = 0x5_0000;

    fn mapped(len: usize) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, len, MemoryPermissions::READ_WRITE)
            .expect("map mutex object storage");
        memory
    }

    #[test]
    fn field_address_refuses_to_wrap_around_the_address_space() {
        assert_eq!(
            field_address(u64::MAX, MTX_CRITICAL_SECTION),
            Err(fault(MemoryError::Overflow))
        );
        assert_eq!(
            field_address(u64::MAX - 7, MTX_THREAD_ID),
            Err(fault(MemoryError::Overflow))
        );
    }

    #[test]
    fn the_whole_object_must_be_backed_by_guest_memory() {
        let memory = mapped(MTX_SIZE - 1);
        assert!(matches!(
            validate_object(&memory, BASE, "read"),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(_)))
        ));
        assert!(validate_object(&memory, BASE, "read").is_err());
        assert!(validate_object(&memory, u64::MAX, "read").is_err());
    }

    #[test]
    fn recursion_count_overflow_and_unowned_release_fault_explicitly() {
        let mut memory = mapped(MTX_SIZE);
        init_in_situ(&mut memory, BASE, MTX_PLAIN).expect("initialize object");
        assert_eq!(
            decrement_count(&mut memory, BASE),
            Err(fault(MemoryError::Overflow))
        );

        write_count(&mut memory, BASE, u32::MAX).expect("set maximum count");
        assert_eq!(
            increment_count(&mut memory, BASE),
            Err(fault(MemoryError::Overflow))
        );
        assert_eq!(read_count(&memory, BASE).expect("count"), u32::MAX);
    }
}
