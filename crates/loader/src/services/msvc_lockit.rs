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
use super::synch::{self, CS_SIZE, blocked, enter_section, initialize_section, leave_section};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::sync::{Arc, Mutex};

const MODULE: &str = "msvcp140.dll";
const UCRT: &str = "ucrtbase.dll";
const LOCALE_APISET: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const SPIN: u64 = 4000;
const SLOTS: u64 = 8;
const LOCALE_SLOT: u64 = SLOTS; // hidden section index 8 of the shared block
const GUARD_OFFSET: u64 = 0;

/// Hidden critical-section storage for the eight raw slots plus the shared
/// locale lock, lazily initialized inside the guest heap.
type Hidden = Mutex<Option<u64>>;

fn hidden_base(
    hidden: &Hidden,
    state: &ServicesState,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let mut slot = hidden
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
    hidden: &Hidden,
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u64,
) -> Result<u64, ExitReason> {
    let base = hidden_base(hidden, state, memory)?;
    if !enter_section(state, memory, base + index * CS_SIZE as u64, teb)? {
        return blocked(state);
    }
    Ok(0)
}

fn unlock_slot(
    hidden: &Hidden,
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    index: u64,
) -> Result<u64, ExitReason> {
    let base = hidden_base(hidden, state, memory)?;
    leave_section(state, memory, base + index * CS_SIZE as u64, teb)?;
    Ok(0)
}

/// The documented member behavior: write the raw kind into the four-byte
/// guard, then take the locale lock for kind zero, a raw slot for kinds one
/// to seven and nothing beyond. Negative kinds index before the array in
/// the native runtime, which is undefined; report explicitly.
fn guard_ctor(
    hidden: &Hidden,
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
        return lock_slot(hidden, state, memory, teb, LOCALE_SLOT);
    }
    if kind < 8 {
        return lock_slot(hidden, state, memory, teb, kind as u64);
    }
    Ok(0)
}

fn guard_dtor(
    hidden: &Hidden,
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
        return unlock_slot(hidden, state, memory, teb, LOCALE_SLOT);
    }
    if kind < 8 {
        return unlock_slot(hidden, state, memory, teb, kind as u64);
    }
    Ok(0)
}

/// The legacy static helpers: kind zero takes the locale lock and every
/// other kind selects a raw slot through the documented mask.
fn legacy_lock(
    hidden: &Hidden,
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
        lock_slot(hidden, state, memory, teb, slot)
    } else {
        unlock_slot(hidden, state, memory, teb, slot)
    }
}

macro_rules! svc {
    ($registry:expr, $state:expr, $hidden:expr, $name:expr, $body:expr) => {{
        let s = Arc::clone($state);
        let h = Arc::clone($hidden);
        $registry.register_with_status(
            MODULE,
            $name,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let body: fn(
                    &Hidden,
                    &ServicesState,
                    &mut GuestMemory,
                    u64,
                    u64,
                    u64,
                ) -> Result<u64, ExitReason> = $body;
                body(&h, &s, memory, args.rcx, args.rdx, cpu.gs_base)
            },
        );
    }};
}

const LOCINFO_CTOR: &str = "??0_Locinfo@std@@QEAA@HPEBD@Z";
const LOCINFO_DTOR: &str = "??1_Locinfo@std@@QEAA@XZ";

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

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let hidden = Arc::new(Hidden::new(None));

    // _Mtxinit/_Mtxdst/_Mtxlock/_Mtxunlock operate on guest-owned storage.
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtxinit",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if !initialize_section(&s, memory, args.rcx, SPIN)? {
                return synch::unsupported();
            }
            Ok(0)
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtxdst",
        ServiceStatus::Partial,
        move |args, _, _| {
            synch::delete_section(&s, args.rcx)?;
            Ok(0)
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtxlock",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            if !enter_section(&s, memory, args.rcx, cpu.gs_base)? {
                return blocked(&s);
            }
            Ok(0)
        },
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_Mtxunlock",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            leave_section(&s, memory, args.rcx, cpu.gs_base)?;
            Ok(0)
        },
    );

    // The shared CRT locale lock under every import spelling.
    for module in [MODULE, UCRT, LOCALE_APISET] {
        for (symbol, lock) in [("_lock_locales", true), ("_unlock_locales", false)] {
            let s = Arc::clone(state);
            let h = Arc::clone(&hidden);
            registry.register_with_status(
                module,
                symbol,
                ServiceStatus::Partial,
                move |_, cpu, memory| {
                    let slot = if lock { lock_slot } else { unlock_slot };
                    slot(&h, &s, memory, cpu.gs_base, LOCALE_SLOT)
                },
            );
        }
    }

    // The thiscall members write the raw kind into the borrowed four-byte
    // guard and follow the documented selection.
    svc!(
        registry,
        state,
        &hidden,
        "??0_Lockit@std@@QEAA@XZ",
        |h, s, m, object, _, teb| { guard_ctor(h, s, m, object, 0, teb) }
    );
    svc!(
        registry,
        state,
        &hidden,
        "??0_Lockit@std@@QEAA@H@Z",
        |h, s, m, object, kind, teb| { guard_ctor(h, s, m, object, kind as u32 as i32, teb) }
    );
    svc!(
        registry,
        state,
        &hidden,
        "??1_Lockit@std@@QEAA@XZ",
        |h, s, m, object, _, teb| { guard_dtor(h, s, m, object, teb) }
    );

    // The legacy static helper overloads.
    svc!(
        registry,
        state,
        &hidden,
        "?_Lockit_ctor@_Lockit@std@@SAXH@Z",
        |h, s, m, kind, _, teb| { legacy_lock(h, s, m, teb, kind as u32 as i32, true) }
    );
    svc!(
        registry,
        state,
        &hidden,
        "?_Lockit_dtor@_Lockit@std@@SAXH@Z",
        |h, s, m, kind, _, teb| { legacy_lock(h, s, m, teb, kind as u32 as i32, false) }
    );
    svc!(
        registry,
        state,
        &hidden,
        "?_Lockit_ctor@_Lockit@std@@SAXPEAV12@@Z",
        |h, s, m, _, _, teb| { lock_slot(h, s, m, teb, 0) }
    );
    svc!(
        registry,
        state,
        &hidden,
        "?_Lockit_ctor@_Lockit@std@@SAXPEAV12@H@Z",
        |h, s, m, object, kind, teb| {
            let kind = kind as u32 as i32;
            if kind == 0 {
                lock_slot(h, s, m, teb, LOCALE_SLOT)
            } else {
                let masked = (kind & 7) as u32;
                memory_write(m, object, masked)?;
                lock_slot(h, s, m, teb, u64::from(masked))
            }
        }
    );
    svc!(
        registry,
        state,
        &hidden,
        "?_Lockit_dtor@_Lockit@std@@SAXPEAV12@@Z",
        |h, s, m, object, _, teb| {
            let index = m.read_u32(object).map_err(ExitReason::MemoryFault)?;
            if index >= 8 {
                return synch::unsupported();
            }
            unlock_slot(h, s, m, teb, u64::from(index))
        }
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
