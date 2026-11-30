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
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};
use std::sync::Arc;

const MODULE: &str = "msvcp140.dll";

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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_start",
        ServiceStatus::Implemented,
        move |args, cpu, memory| thrd_start(&s, memory, cpu.gs_base, args.rcx, args.rdx, args.r8),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_join",
        ServiceStatus::Implemented,
        move |args, cpu, memory| thrd_join(&s, memory, cpu.gs_base, args.rcx, args.rdx),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_detach",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let (handle, _) = read_descriptor(memory, args.rcx)?;
            Ok(if s.close_thread_waitable(handle) {
                THRD_SUCCESS
            } else {
                THRD_ERROR
            })
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_exit",
        ServiceStatus::Implemented,
        move |args, cpu, _| {
            let mut table = s.threads.lock().expect("guest thread table");
            let Some(id) = table.id_of(cpu.gs_base) else {
                return Err(ExitReason::IllegalInstruction(0xFE));
            };
            table.threads.get_mut(&id).expect("thread found above").exit = Some(args.rcx as u32);
            Err(ExitReason::GuestThreadExited)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Thrd_equal",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let (_, left) = read_descriptor(memory, args.rcx)?;
            let (_, right) = read_descriptor(memory, args.rdx)?;
            Ok(u64::from(left == right))
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_current",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            // The aggregate return goes through the hidden return slot the
            // Microsoft x64 ABI reserves for records wider than one word.
            memory.write_u64(args.rcx, 0).map_err(fault)?;
            memory
                .write_u32(args.rcx + THRD_ID, s.thread_id_of(cpu.gs_base))
                .map_err(fault)?;
            Ok(args.rcx)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_id",
        ServiceStatus::Implemented,
        move |_, cpu, _| Ok(u64::from(s.thread_id_of(cpu.gs_base))),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_yield",
        ServiceStatus::Implemented,
        move |_, cpu, _| {
            let table = s.threads.lock().expect("guest thread table");
            let current = table.id_of(cpu.gs_base);
            let other = table.threads.iter().any(|(&id, thread)| {
                Some(id) != current && thread.run == RunState::Ready && thread.suspend == 0
            });
            drop(table);
            if other {
                s.hooks.yield_turn();
            }
            Ok(0)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_sleep",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let target = Timespec64::read(memory, args.rcx)?;
            let remaining = || sleep_chunk_ms(target, timespec64_get_sys(s.clock.as_ref()));
            // Retry the current wait even if its target is now due. If a
            // finite chunk ended before the target, install the next one.
            s.sleep_thread(cpu.gs_base, remaining())?;
            let millis = remaining();
            if millis != 0 {
                s.sleep_thread(cpu.gs_base, millis)?;
            }
            Ok(0)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_abort",
        ServiceStatus::Partial,
        move |_, _, _| Err(ExitReason::ProcessExit(s.exit_process(ABORT_STATUS))),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Thrd_hardware_concurrency",
        ServiceStatus::Partial,
        move |_, _, _| Ok(u64::from(s.guest_profile.processors.clamp(1, 64))),
    );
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
