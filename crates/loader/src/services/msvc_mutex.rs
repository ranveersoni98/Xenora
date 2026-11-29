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
use crate::imports::{ImportRegistry, ServiceStatus};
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

fn read_type(memory: &GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    memory.read_u32(mtx + MTX_TYPE).map_err(fault)
}

fn read_thread_id(memory: &GuestMemory, mtx: u64) -> Result<i32, ExitReason> {
    memory
        .read_u32(mtx + MTX_THREAD_ID)
        .map(|v| v as i32)
        .map_err(fault)
}

pub(crate) fn read_count(memory: &GuestMemory, mtx: u64) -> Result<u32, ExitReason> {
    memory.read_u32(mtx + MTX_COUNT).map_err(fault)
}

pub(crate) fn write_thread_id(
    memory: &mut GuestMemory,
    mtx: u64,
    id: i32,
) -> Result<(), ExitReason> {
    memory
        .write_u32(mtx + MTX_THREAD_ID, id as u32)
        .map_err(fault)
}

pub(crate) fn write_count(
    memory: &mut GuestMemory,
    mtx: u64,
    count: u32,
) -> Result<(), ExitReason> {
    memory.write_u32(mtx + MTX_COUNT, count).map_err(fault)
}

fn init_in_situ(memory: &mut GuestMemory, mtx: u64, kind: u32) -> Result<(), ExitReason> {
    // Placement-new of the sixteen-byte `_Stl_critical_section` clears the
    // unused word and the SRW cell; the rest of the 64-byte storage is
    // caller memory the constructor does not touch.
    memory
        .write_u64(mtx + MTX_CRITICAL_SECTION, 0)
        .map_err(fault)?;
    memory.write_u64(mtx + MTX_SRW_LOCK, 0).map_err(fault)?;
    write_thread_id(memory, mtx, UNOWNED)?;
    memory.write_u32(mtx + MTX_TYPE, kind).map_err(fault)?;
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
        synch::acquire_srw(state, memory, mtx + MTX_SRW_LOCK, teb, SrwMode::Exclusive)?;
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
        let count = read_count(memory, mtx)?;
        write_count(memory, mtx, count + 1)?;
        return Ok(THRD_SUCCESS);
    }
    admit(state, memory, mtx, teb, current)?;
    let count = read_count(memory, mtx)? + 1;
    write_count(memory, mtx, count)?;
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
        synch::try_acquire_srw(state, memory, mtx + MTX_SRW_LOCK, teb, SrwMode::Exclusive)?
    } else {
        true
    };
    if !acquired {
        return Ok(THRD_BUSY);
    }
    let count = read_count(memory, mtx)? + 1;
    write_count(memory, mtx, count)?;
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
            mtx + MTX_SRW_LOCK,
            teb,
            SrwMode::Exclusive,
            deadline,
        )? {
            synch::LockOutcome::Acquired => {}
            synch::LockOutcome::TimedOut => return Ok(THRD_TIMEDOUT),
        }
    }
    let count = read_count(memory, mtx)? + 1;
    write_count(memory, mtx, count)?;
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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    registry.register_with_status(
        MODULE,
        "_Mtx_init_in_situ",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            init_in_situ(memory, args.rcx, args.rdx as u32)?;
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Mtx_destroy_in_situ",
        ServiceStatus::Implemented,
        move |_, _, _| {
            // Release semantics: the assert is debug-only, destruction is a no-op.
            Ok(0)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Mtx_init",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let out = args.rcx;
            memory.write_u64(out, 0).map_err(fault)?;
            let kind = args.rdx as u32;
            let result = memory.map_heap_allocation(PROCESS_HEAP, MTX_SIZE);
            let mtx = match result {
                Ok(mtx) => mtx,
                Err(_) => return Ok(THRD_NOMEM),
            };
            init_in_situ(memory, mtx, kind)?;
            memory.write_u64(out, mtx).map_err(fault)?;
            Ok(THRD_SUCCESS)
        },
    );

    registry.register_with_status(
        MODULE,
        "_Mtx_destroy",
        ServiceStatus::Implemented,
        move |args, _, memory| {
            let mtx = args.rcx;
            if mtx != 0 && !memory.release_heap_allocation(PROCESS_HEAP, mtx) {
                return Err(fault(MemoryError::UnmappedAddress(mtx)));
            }
            Ok(0)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtx_lock",
        ServiceStatus::Implemented,
        move |args, cpu, memory| lock(&s, memory, args.rcx, cpu.gs_base),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtx_trylock",
        ServiceStatus::Implemented,
        move |args, cpu, memory| trylock(&s, memory, args.rcx, cpu.gs_base),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtx_timedlock",
        ServiceStatus::Implemented,
        move |args, cpu, memory| timedlock(&s, memory, args.rcx, cpu.gs_base, args.rdx),
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtx_unlock",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let mtx = args.rcx;
            let count = read_count(memory, mtx)?.wrapping_sub(1);
            write_count(memory, mtx, count)?;
            if count == 0 {
                write_thread_id(memory, mtx, UNOWNED)?;
                synch::release_srw(
                    &s,
                    memory,
                    mtx + MTX_SRW_LOCK,
                    cpu.gs_base,
                    SrwMode::Exclusive,
                )?;
            }
            Ok(THRD_SUCCESS)
        },
    );

    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtx_current_owns",
        ServiceStatus::Implemented,
        move |args, cpu, memory| {
            let mtx = args.rcx;
            let owns = read_count(memory, mtx)? != 0
                && read_thread_id(memory, mtx)? == s.thread_id_of(cpu.gs_base) as i32;
            Ok(u64::from(owns))
        },
    );

    registry.register_with_status(
        MODULE,
        "_Mtx_getconcrtcs",
        ServiceStatus::Implemented,
        move |args, _, _| Ok(args.rcx + MTX_CRITICAL_SECTION),
    );
}
