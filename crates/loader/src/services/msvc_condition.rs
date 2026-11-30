// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140 condition-variable services, following the public
//! STL `cond.cpp` and `primitives.hpp` contracts. The condition object is
//! the 72-byte `_Cnd_internal_imp_t` whose cell at offset 8 is the Win32
//! condition variable, and every wait sleeps on that cell while releasing
//! the SRW cell inside the mutex object at offset 16 — exactly the primitive
//! layer the compiled library uses, so Win32 and STL waiters share one queue.

use super::msvc_mutex;
use super::msvc_xtime::{Timespec64, diff_to_millis2, timespec64_get_sys};
use super::threads::{SleepLock, SrwMode};
use super::{ServicesState, synch};
use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

pub(crate) const CND_CV: u64 = 8;
const CND_SIZE: usize = 72;
const MTX_SRW_LOCK: u64 = 16;

const THRD_SUCCESS: u64 = 0;
const THRD_NOMEM: u64 = 1;
const THRD_TIMEDOUT: u64 = 2;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// A fixed guest offset added to a condition or mutex pointer must never wrap.
fn field_address(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or_else(|| fault(MemoryError::Overflow))
}

fn validate_condition(
    memory: &GuestMemory,
    cnd: u64,
    required: &'static str,
) -> Result<(), ExitReason> {
    if cnd == 0 {
        return Err(fault(MemoryError::UnmappedAddress(0)));
    }
    field_address(cnd, CND_SIZE as u64)?;
    memory
        .validate_access(cnd, CND_SIZE, required)
        .map_err(fault)
}

fn condition_variable(memory: &GuestMemory, cnd: u64) -> Result<u64, ExitReason> {
    validate_condition(memory, cnd, "condition read")?;
    field_address(cnd, CND_CV)
}

fn clear_owner(memory: &mut GuestMemory, mtx: u64) -> Result<(), ExitReason> {
    msvc_mutex::write_thread_id(memory, mtx, -1)?;
    let count = msvc_mutex::read_count(memory, mtx)?;
    msvc_mutex::write_count(memory, mtx, count.wrapping_sub(1))
}

fn reset_owner(memory: &mut GuestMemory, mtx: u64, current: i32) -> Result<(), ExitReason> {
    msvc_mutex::write_thread_id(memory, mtx, current)?;
    let count = msvc_mutex::read_count(memory, mtx)?;
    // The clear/reset pair is balanced even on the failure path where the
    // clear underflowed an unowned count: the wrap restores the exact value.
    msvc_mutex::write_count(memory, mtx, count.wrapping_add(1))
}

fn init_in_situ(memory: &mut GuestMemory, cnd: u64) -> Result<(), ExitReason> {
    validate_condition(memory, cnd, "condition write")?;
    // Placement-new of `_Stl_condition_variable` clears the unused word and
    // the Win32 condition cell; the rest of the 72-byte storage is untouched.
    memory.write_u64(cnd, 0).map_err(fault)?;
    memory
        .write_u64(field_address(cnd, CND_CV)?, 0)
        .map_err(fault)
}

/// The wait state machine: first entry clears the owner bookkeeping and
/// parks on the shared condition queue; retries continue the sleep; the
/// completing pass reacquires the mutex SRW inside the resume machinery and
/// only then restores ownership. Answers `None` while still blocked.
fn wait(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    cnd: u64,
    mtx: u64,
    timeout: Option<u32>,
) -> Result<Option<bool>, ExitReason> {
    if let Some(result) = synch::resume_sleep(state, memory, teb) {
        return match result {
            Err(ExitReason::GuestBlocked) => Ok(None),
            Err(reason) => Err(reason),
            Ok(value) => {
                let current = state.thread_id_of(teb) as i32;
                reset_owner(memory, mtx, current)?;
                Ok(Some(value == 1))
            }
        };
    }
    if timeout == Some(0) {
        // An already-expired deadline times out without a sleep; the owner
        // bookkeeping never changes because the lock never leaves the thread.
        return Ok(Some(false));
    }
    let cv = condition_variable(memory, cnd)?;
    let srw = field_address(mtx, MTX_SRW_LOCK)?;
    clear_owner(memory, mtx)?;
    let lock = SleepLock::Srw(srw, SrwMode::Exclusive);
    match synch::sleep_condition(state, memory, teb, cv, lock, timeout.unwrap_or(u32::MAX)) {
        Err(ExitReason::GuestBlocked) => Ok(None),
        other => {
            // The sleep never started: restore the bookkeeping before the
            // failure leaves the service, mirroring the abort-free contract.
            let current = state.thread_id_of(teb) as i32;
            reset_owner(memory, mtx, current)?;
            other.map(|_| Some(true))
        }
    }
}

pub(super) fn register(_registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the in-situ and allocating lifetime pairs, the waits and the
    // wake operations.
}

// ---- typed implementations, one per catalog handler ----

/// `_Cnd_init_in_situ`: initialize the caller-owned storage.
pub(super) fn cnd_init_in_situ_typed(
    memory: &mut GuestMemory,
    cnd: u64,
) -> Result<u64, ExitReason> {
    init_in_situ(memory, cnd)?;
    Ok(0)
}

/// `_Cnd_destroy_in_situ`: in-situ destruction is a no-op, exactly as the
/// object carries no owning resources.
pub(super) fn cnd_destroy_in_situ_typed() -> Result<u64, ExitReason> {
    Ok(0)
}

/// `_Cnd_init`: allocate and initialize the object, answering the documented
/// thread-error codes.
pub(super) fn cnd_init_typed(memory: &mut GuestMemory, out: u64) -> Result<u64, ExitReason> {
    memory.write_u64(out, 0).map_err(fault)?;
    let cnd = match memory.map_heap_allocation(PROCESS_HEAP, CND_SIZE) {
        Ok(cnd) => cnd,
        Err(_) => return Ok(THRD_NOMEM),
    };
    init_in_situ(memory, cnd)?;
    memory.write_u64(out, cnd).map_err(fault)?;
    Ok(THRD_SUCCESS)
}

/// `_Cnd_destroy`: release the object, faulting on storage the heap does not
/// carry exactly as the handwritten service faulted.
pub(super) fn cnd_destroy_typed(memory: &mut GuestMemory, cnd: u64) -> Result<u64, ExitReason> {
    if cnd != 0 && !memory.release_heap_allocation(PROCESS_HEAP, cnd) {
        return Err(fault(MemoryError::UnmappedAddress(cnd)));
    }
    Ok(0)
}

/// `_Cnd_wait`: sleep on the variable until a wake, blocking the guest
/// through the cooperative machinery when nothing is pending.
pub(super) fn cnd_wait_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    cnd: u64,
    mtx: u64,
) -> Result<u64, ExitReason> {
    match wait(state, memory, teb, cnd, mtx, None)? {
        None => Err(ExitReason::GuestBlocked),
        Some(_) => Ok(THRD_SUCCESS),
    }
}

/// `_Cnd_timedwait`: the deadline form, converting through `_Xtime` exactly
/// as the compiled library computes it and answering THRD_TIMEDOUT only when
/// the deadline really expired.
pub(super) fn cnd_timedwait_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    cnd: u64,
    mtx: u64,
    target: u64,
) -> Result<u64, ExitReason> {
    if target == 0 {
        return match wait(state, memory, teb, cnd, mtx, None)? {
            None => Err(ExitReason::GuestBlocked),
            Some(_) => Ok(THRD_SUCCESS),
        };
    }
    // The deadline converts to whole milliseconds exactly as the compiled
    // library computes it through `_Xtime_diff_to_millis2`; the rounding-up
    // conversion means a zero is already expired. On a retry the pending
    // sleep resumes inside `wait` before the freshly-computed milliseconds
    // matter.
    let target_ts = Timespec64::read(memory, target)?;
    let now = timespec64_get_sys(state.clock.as_ref());
    let millis = diff_to_millis2(target_ts, now).max(0) as u32;
    let outcome = wait(state, memory, teb, cnd, mtx, Some(millis))?;
    match outcome {
        None => Err(ExitReason::GuestBlocked),
        Some(true) => Ok(THRD_SUCCESS),
        Some(false) => {
            let target_ts = Timespec64::read(memory, target)?;
            let now = timespec64_get_sys(state.clock.as_ref());
            if diff_to_millis2(target_ts, now) == 0 {
                Ok(THRD_TIMEDOUT)
            } else {
                Ok(THRD_SUCCESS)
            }
        }
    }
}

/// `_Cnd_signal`: wake one sleeper.
pub(super) fn cnd_signal_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    cnd: u64,
) -> Result<u64, ExitReason> {
    let cv = condition_variable(memory, cnd)?;
    state.wake_condition(cv, false);
    Ok(THRD_SUCCESS)
}

/// `_Cnd_broadcast`: wake every sleeper.
pub(super) fn cnd_broadcast_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    cnd: u64,
) -> Result<u64, ExitReason> {
    let cv = condition_variable(memory, cnd)?;
    state.wake_condition(cv, true);
    Ok(THRD_SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x6_0000;

    #[test]
    fn condition_offsets_refuse_to_wrap() {
        let err = field_address(u64::MAX, CND_CV).unwrap_err();
        assert!(matches!(
            err,
            ExitReason::MemoryFault(MemoryError::Overflow)
        ));
        let err = field_address(u64::MAX, MTX_SRW_LOCK).unwrap_err();
        assert!(matches!(
            err,
            ExitReason::MemoryFault(MemoryError::Overflow)
        ));
        assert_eq!(field_address(BASE, CND_CV).unwrap(), BASE + CND_CV);
        assert_eq!(
            field_address(BASE, MTX_SRW_LOCK).unwrap(),
            BASE + MTX_SRW_LOCK
        );
    }
}
