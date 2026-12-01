// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft STL thread services, following the pinned `cthread.cpp`
//! implementation. `_Thrd_start` is the raw CRT creation filling the
//! sixteen-byte descriptor, `_Thrd_join` the blocking wait consuming it,
//! `_Thrd_detach` the bare close, `_Thrd_exit` the CRT thread exit.
//! `_Thrd_current` and `_Thrd_equal` pass the sixteen-byte aggregate the
//! way the Microsoft x64 ABI does — by value through hidden pointers, and
//! back through the hidden return slot. `_Thrd_id`, `_Thrd_yield` and
//! `_Thrd_sleep` complete the contract; `_Thrd_sleep` shares the documented
//! wall clock with the xtime services and keeps long waits in finite chunks.
//!
//! `_Thrd_abort` and `_Thrd_hardware_concurrency` are the compatibility
//! exports: the abort follows the guest C runtime abort path with its
//! legacy diagnostic argument unused, and the topology reports the
//! configured guest processor count of the bounded single-group model.

use super::events::{INFINITE, WAIT_FAILED, Waitable, wait_for_objects};
use super::msvc_xtime::{Timespec64, timespec64_get_sys};
use super::threads::{RunState, ThreadRequest};
use super::{ServicesState, THREAD_QUERY_RIGHTS, process::ABORT_STATUS};
use crate::cpu::ExitReason;
use crate::imports::ImportRegistry;
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;

const THRD_SUCCESS: u64 = 0;
const THRD_ERROR: u64 = 4;

/// `_Thrd_t` offsets inside the sixteen-byte aggregate: the handle in the
/// first word, the identifier at offset eight.
const THRD_HANDLE: u64 = 0;
const THRD_ID: u64 = 8;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

fn read_descriptor(memory: &GuestMemory, address: u64) -> Result<(u64, u32), ExitReason> {
    let handle = memory.read_u64(address + THRD_HANDLE).map_err(fault)?;
    let id = memory.read_u32(address + THRD_ID).map_err(fault)?;
    Ok((handle, id))
}

/// `_Thrd_start`: the raw creation `_beginthreadex` performs, filling the
/// descriptor without any handshake — the Microsoft binder handshake is a
/// `_Thrd_create` detail, not part of this contract.
fn thrd_start(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    thr: u64,
    start: u64,
    parameter: u64,
) -> Result<u64, ExitReason> {
    if thr == 0 || start == 0 || !state.hooks.is_attached() {
        return Ok(THRD_ERROR);
    }
    // Thread creation writes the ID and publishes a live handle. Check the
    // other output first so that a fault cannot leave a partially started
    // thread, and the addition of the ID offset is already in range.
    if let Err(error) = memory.check_write(thr, size_of::<u64>()) {
        if let MemoryError::UnmappedAddress(address) = error {
            memory.write_fault = Some(address);
        }
        return Err(fault(error));
    }
    let request = ThreadRequest {
        stack: 0,
        start,
        parameter,
        suspended: false,
        reservation: false,
        id_output: thr + THRD_ID,
    };
    let handle = state.create_thread(teb, memory, &request)?;
    if handle == 0 {
        return Ok(THRD_ERROR);
    }
    memory.write_u64(thr, handle).map_err(fault)?;
    Ok(THRD_SUCCESS)
}

/// `_Thrd_join`: wait the thread out, copy its signed exit code and close
/// the handle. The wait is retried whole after the object signals, so the
/// sequence runs exactly once.
fn thrd_join(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    thr: u64,
    code_out: u64,
) -> Result<u64, ExitReason> {
    let (handle, _) = read_descriptor(memory, thr)?;
    if wait_for_objects(state, teb, &[handle], false, INFINITE)? == WAIT_FAILED {
        return Ok(THRD_ERROR);
    }
    if code_out != 0 {
        let (object, access) = match state.thread_handle(teb, handle) {
            Ok(found) => found,
            Err(_) => return Ok(THRD_ERROR),
        };
        if access & THREAD_QUERY_RIGHTS == 0 {
            return Ok(THRD_ERROR);
        }
        let code = match &*object.lock().expect("guest waitable state") {
            Waitable::Thread { exit_code, .. } => exit_code.unwrap_or(259),
            _ => return Ok(THRD_ERROR),
        };
        memory.write_u32(code_out, code).map_err(fault)?;
    }
    if state.close_thread_waitable(handle) {
        Ok(THRD_SUCCESS)
    } else {
        Ok(THRD_ERROR)
    }
}

/// Round up to a finite scheduler delay without narrowing the full deadline.
fn sleep_chunk_ms(target: Timespec64, now: Timespec64) -> u32 {
    let seconds = i128::from(target.sec) - i128::from(now.sec);
    let nanos = seconds * 1_000_000_000 + i128::from(target.nsec) - i128::from(now.nsec);
    (nanos.max(0) as u128)
        .div_ceil(1_000_000)
        .min(i32::MAX as u128) as u32
}

pub(super) fn register(_registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    // Every service in this module lives in the typed runtime-service
    // catalog: the thread lifetime operations, the identification queries
    // and the scheduling cooperation surface.
}

// ---- typed implementations, one per catalog handler ----

/// `_Thrd_start`: launch the guest thread, publishing its descriptor exactly
/// as the documented handoff requires.
pub(super) fn thrd_start_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    out: u64,
    function: u64,
    argument: u64,
) -> Result<u64, ExitReason> {
    thrd_start(state, memory, teb, out, function, argument)
}

/// `_Thrd_join`: wait for the thread and collect its exit code.
pub(super) fn thrd_join_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    descriptor: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    thrd_join(state, memory, teb, descriptor, out)
}

/// `_Thrd_detach`: close the waitable handle without joining.
pub(super) fn thrd_detach_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    descriptor: u64,
) -> Result<u64, ExitReason> {
    let (handle, _) = read_descriptor(memory, descriptor)?;
    Ok(if state.close_thread_waitable(handle) {
        THRD_SUCCESS
    } else {
        THRD_ERROR
    })
}

/// `_Thrd_exit`: record the exit code and unwind the guest thread, exactly
/// as the documented never-returning contract requires.
pub(super) fn thrd_exit_typed(
    state: &ServicesState,
    teb: u64,
    code: u32,
) -> Result<u64, ExitReason> {
    let mut table = state.threads.lock().expect("guest thread table");
    let Some(id) = table.id_of(teb) else {
        return Err(ExitReason::IllegalInstruction(0xFE));
    };
    table.threads.get_mut(&id).expect("thread found above").exit = Some(code);
    Err(ExitReason::GuestThreadExited)
}

/// `_Thrd_equal`: the documented thread-identity comparison.
pub(super) fn thrd_equal_typed(
    memory: &mut GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    let (_, left_id) = read_descriptor(memory, left)?;
    let (_, right_id) = read_descriptor(memory, right)?;
    Ok(u64::from(left_id == right_id))
}

/// `_Thrd_current`: write the calling thread's descriptor.
pub(super) fn thrd_current_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    out: u64,
) -> Result<u64, ExitReason> {
    memory.write_u64(out, 0).map_err(fault)?;
    memory
        .write_u32(out + THRD_ID, state.thread_id_of(teb))
        .map_err(fault)?;
    Ok(out)
}

/// `_Thrd_id`: the calling thread's identifier.
pub(super) fn thrd_id_typed(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    Ok(u64::from(state.thread_id_of(teb)))
}

/// `_Thrd_yield`: offer the turn when another thread is ready, exactly as
/// the documented cooperation hint behaves.
pub(super) fn thrd_yield_typed(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    let table = state.threads.lock().expect("guest thread table");
    let current = table.id_of(teb);
    let other = table.threads.iter().any(|(&id, thread)| {
        Some(id) != current && thread.run == RunState::Ready && thread.suspend == 0
    });
    drop(table);
    if other {
        state.hooks.yield_turn();
    }
    Ok(0)
}

/// `_Thrd_sleep`: park the calling thread for the requested duration.
pub(super) fn thrd_sleep_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    duration: u64,
) -> Result<u64, ExitReason> {
    let target = Timespec64::read(memory, duration)?;
    let remaining = || sleep_chunk_ms(target, timespec64_get_sys(state.clock.as_ref()));
    state.sleep_thread(teb, remaining())?;
    let millis = remaining();
    if millis != 0 {
        state.sleep_thread(teb, millis)?;
    }
    Ok(0)
}

/// `_Thrd_abort`: terminate the process with the documented abort status.
pub(super) fn thrd_abort_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    Err(ExitReason::ProcessExit(state.exit_process(ABORT_STATUS)))
}

/// `_Thrd_hardware_concurrency`: the documented processor-count answer.
pub(super) fn thrd_hardware_concurrency_typed(state: &ServicesState) -> Result<u64, ExitReason> {
    Ok(u64::from(state.guest_profile.processors.clamp(1, 64)))
}

#[cfg(test)]
mod tests {
    use super::thrd_start;
    use crate::cpu::{CpuState, ExitReason};
    use crate::dbt::DbtEngine;
    use crate::memory::{GuestMemory, MemoryError, MemoryPermissions};
    use crate::scheduler::{Outcome, Scheduler};
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    #[test]
    fn unwritable_start_handle_does_not_publish_a_thread_id() {
        const DESCRIPTOR: u64 = 0x8000;
        const ID_SENTINEL: u32 = 0x1234;
        const SERVICE: u64 = 0x1000;
        const WORKER: u64 = 0x2000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(DESCRIPTOR, 8, MemoryPermissions::READ_ONLY)
            .unwrap();
        memory
            .map_region_with_data(
                DESCRIPTOR + 8,
                4,
                MemoryPermissions::READ_WRITE,
                &ID_SENTINEL.to_le_bytes(),
            )
            .unwrap();
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let services = Arc::clone(&state);
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.register_service(SERVICE, move |cpu, memory| {
            thrd_start(&services, memory, cpu.gs_base, DESCRIPTOR, WORKER, 0).map(|_| ())
        });
        let report = Scheduler::new(Arc::clone(&state), 64)
            .run(&mut engine, &mut memory, &CpuState::new(SERVICE, 0), 256)
            .unwrap();
        assert!(
            matches!(
                report.outcome,
                Outcome::Fault {
                    reason: ExitReason::MemoryFault(MemoryError::PermissionViolation {
                        address: DESCRIPTOR,
                        required: "write",
                    }),
                    ..
                }
            ),
            "{:?}",
            report.outcome
        );
        assert_eq!(memory.read_u32(DESCRIPTOR + 8).unwrap(), ID_SENTINEL);
        assert_eq!(state.open_handle_count(), 0);
    }
}
