// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 MSVCP140 condition-variable services, following the public
//! STL `cond.cpp` and `primitives.hpp` contracts. The condition object is
//! the 72-byte `_Cnd_internal_imp_t` whose cell at offset 8 is the Win32
//! condition variable, and every wait sleeps on that cell while releasing
//! the SRW cell inside the mutex object at offset 16 — exactly the primitive
//! layer the compiled library uses, so Win32 and STL waiters share one queue.

use super::msvc_xtime::{Timespec64, diff_to_millis2, timespec64_get_sys};
use super::threads::{SleepLock, SrwMode};
use super::{ServicesState, synch};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

pub(crate) const CND_CV: u64 = 8;
const CND_SIZE: usize = 72;
const MTX_SRW_LOCK: u64 = 16;
const MTX_THREAD_ID: u64 = 72;
const MTX_COUNT: u64 = 76;

const THRD_SUCCESS: u64 = 0;
const THRD_NOMEM: u64 = 1;
const THRD_TIMEDOUT: u64 = 2;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn clear_owner(memory: &mut GuestMemory, mtx: u64) -> Result<(), ExitReason> {
    memory
        .write_u32(mtx + MTX_THREAD_ID, -1i32 as u32)
        .map_err(fault)?;
    let count = memory.read_u32(mtx + MTX_COUNT).map_err(fault)?;
    memory
        .write_u32(mtx + MTX_COUNT, count.wrapping_sub(1))
        .map_err(fault)
}

fn reset_owner(memory: &mut GuestMemory, mtx: u64, current: i32) -> Result<(), ExitReason> {
    memory
        .write_u32(mtx + MTX_THREAD_ID, current as u32)
        .map_err(fault)?;
    let count = memory.read_u32(mtx + MTX_COUNT).map_err(fault)?;
    // The clear/reset pair is balanced even on the failure path where the
    // clear underflowed an unowned count: the wrap restores the exact value.
    memory
        .write_u32(mtx + MTX_COUNT, count.wrapping_add(1))
        .map_err(fault)
}

fn init_in_situ(memory: &mut GuestMemory, cnd: u64) -> Result<(), ExitReason> {
    // Placement-new of `_Stl_condition_variable` clears the unused word and
    // the Win32 condition cell; the rest of the 72-byte storage is untouched.
    memory.write_u64(cnd, 0).map_err(fault)?;
    memory.write_u64(cnd + CND_CV, 0).map_err(fault)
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
    clear_owner(memory, mtx)?;
    let lock = SleepLock::Srw(mtx + MTX_SRW_LOCK, SrwMode::Exclusive);
    match synch::sleep_condition(
        state,
        memory,
        teb,
        cnd + CND_CV,
        lock,
        timeout.unwrap_or(u32::MAX),
    ) {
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    registry.register_with_status(
        MODULE,
        "_Cnd_init_in_situ",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            init_in_situ(memory, args.rcx)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Cnd_destroy_in_situ",
        ServiceStatus::Implemented,
        move |_, _, _| Ok(0),
    );

    registry.register_with_status(
        MODULE,
        "_Cnd_init",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let out = args.rcx;
            memory.write_u64(out, 0).map_err(fault)?;
            let cnd = match memory.map_heap_allocation(PROCESS_HEAP, CND_SIZE) {
                Ok(cnd) => cnd,
                Err(_) => return Ok(THRD_NOMEM),
            };
            init_in_situ(memory, cnd)?;
            memory.write_u64(out, cnd).map_err(fault)?;
            Ok(THRD_SUCCESS)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Cnd_destroy",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let cnd = args.rcx;
            if cnd != 0 && !memory.release_heap_allocation(PROCESS_HEAP, cnd) {
                return Err(fault(MemoryError::UnmappedAddress(cnd)));
            }
            Ok(0)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Cnd_wait",
        ServiceStatus::Implemented,
        move |args, cpu, memory| match wait(&s, memory, cpu.gs_base, args.rcx, args.rdx, None)? {
            None => Err(ExitReason::GuestBlocked),
            Some(_) => Ok(THRD_SUCCESS),
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Cnd_timedwait",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let (cnd, mtx, target) = (args.rcx, args.rdx, args.r8);
            if target == 0 {
                return match wait(&s, memory, cpu.gs_base, cnd, mtx, None)? {
                    None => Err(ExitReason::GuestBlocked),
                    Some(_) => Ok(THRD_SUCCESS),
                };
            }
            // The deadline converts to whole milliseconds exactly as the
            // compiled library computes it through `_Xtime_diff_to_millis2`;
            // the rounding-up conversion means a zero is already expired. On
            // a retry the pending sleep resumes inside `wait` before the
            // freshly-computed milliseconds matter.
            let target_ts = Timespec64::read(memory, target)?;
            let now = timespec64_get_sys(s.clock.as_ref());
            let millis = diff_to_millis2(target_ts, now).max(0) as u32;
            let outcome = wait(&s, memory, cpu.gs_base, cnd, mtx, Some(millis))?;
            match outcome {
                None => Err(ExitReason::GuestBlocked),
                Some(true) => Ok(THRD_SUCCESS),
                Some(false) => {
                    let target_ts = Timespec64::read(memory, target)?;
                    let now = timespec64_get_sys(s.clock.as_ref());
                    if diff_to_millis2(target_ts, now) == 0 {
                        Ok(THRD_TIMEDOUT)
                    } else {
                        Ok(THRD_SUCCESS)
                    }
                }
            }
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Cnd_signal",
        ServiceStatus::Implemented,
        move |args, _, _| {
            s.wake_condition(args.rcx + CND_CV, false);
            Ok(THRD_SUCCESS)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Cnd_broadcast",
        ServiceStatus::Implemented,
        move |args, _, _| {
            s.wake_condition(args.rcx + CND_CV, true);
            Ok(THRD_SUCCESS)
        },
    );
}
