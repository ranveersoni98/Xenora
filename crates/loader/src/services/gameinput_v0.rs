// SPDX-License-Identifier: GPL-3.0-or-later
//! Public GameInput v0 interface, with an empty device set. No host input
//! interception or simulated device connection. See microsoftconnect/GameInput
//! include/v0/GameInput.h and Microsoft Learn GameInputCreate.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "gameinput.dll";
const PRIVATE: &str = "xenora_gameinput_v0.dll";
const UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const INPUT: [u8; 16] = [
    0x7e, 0x2a, 0xbe, 0x11, 0x54, 0x42, 0x5a, 0x44, 0x9c, 0x09, 0xff, 0xc4, 0x0f, 0x00, 0x69, 0x18,
];
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const NOINTERFACE: u64 = 0x80004002;
const NOTIMPL: u64 = 0x80004001;
const OOM: u64 = 0x8007000e;
const DISCONNECTED: u64 = 0x838a0001;
const DEVICE_NOT_FOUND: u64 = 0x838a0002;
const READING_NOT_FOUND: u64 = 0x838a0003;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const NAMES: [&str; 22] = [
    "InputQueryInterface",
    "InputAddRef",
    "InputRelease",
    "InputGetCurrentTimestamp",
    "InputGetCurrentReading",
    "InputGetNextReading",
    "InputGetPreviousReading",
    "InputGetTemporalReading",
    "InputRegisterReadingCallback",
    "InputRegisterDeviceCallback",
    "InputRegisterGuideButtonCallback",
    "InputRegisterKeyboardLayoutCallback",
    "InputStopCallback",
    "InputUnregisterCallback",
    "InputCreateDispatcher",
    "InputCreateAggregateDevice",
    "InputFindDeviceFromId",
    "InputFindDeviceFromObject",
    "InputFindDeviceFromPlatformHandle",
    "InputFindDeviceFromPlatformString",
    "InputEnableOemDeviceSupport",
    "InputSetFocusPolicy",
];
const OBJECT_SIZE: usize = 8 + 8 * NAMES.len();
#[derive(Default)]
struct InputState {
    address: u64,
    refs: u32,
    next: u64,
    callbacks: BTreeMap<u64, bool>,
    focus: u32,
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn out(m: &GuestMemory, p: u64, object: u64) -> Result<(), ExitReason> {
    if p == 0
        || object != 0
            && p < object.saturating_add(OBJECT_SIZE as u64)
            && p.saturating_add(8) > object
    {
        return Err(LIMIT);
    }
    m.validate_access(p, 8, "write").map_err(fault)
}
fn zero(m: &mut GuestMemory, p: u64, object: u64) -> Result<(), ExitReason> {
    out(m, p, object)?;
    m.write_u64(p, 0).map_err(fault)
}
fn live(s: &InputState, p: u64) -> Result<(), ExitReason> {
    if p == 0 || p != s.address || s.refs == 0 {
        Err(LIMIT)
    } else {
        Ok(())
    }
}
fn reference(s: &mut InputState) -> Result<u64, ExitReason> {
    s.refs = s.refs.checked_add(1).ok_or(LIMIT)?;
    Ok(u64::from(s.refs))
}

pub(super) fn register(registry: &mut ImportRegistry, host: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(InputState::default()));
    for (slot, name) in NAMES.iter().enumerate() {
        let shared = Arc::clone(&shared);
        let host = Arc::clone(host);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().expect("GameInput state");
            live(&s, a.rcx)?;
            let object = s.address;
            match slot {
                0 => {
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    out(m, a.r8, object)?;
                    if a.rdx == 0 {
                        zero(m, a.r8, object)?;
                        return Ok(INVALID);
                    }
                    let mut iid = [0; 16];
                    m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
                    if iid != INPUT && iid != UNKNOWN {
                        zero(m, a.r8, object)?;
                        return Ok(NOINTERFACE);
                    }
                    reference(&mut s)?;
                    m.write_u64(a.r8, object).map_err(fault)?;
                    Ok(0)
                }
                1 => reference(&mut s),
                2 => {
                    s.refs -= 1;
                    if s.refs == 0 {
                        s.callbacks.clear();
                        s.focus = 0;
                    }
                    Ok(u64::from(s.refs))
                }
                3 => Ok(host.clock.performance_count() / 10),
                4..=7 => {
                    let p = if slot == 5 || slot == 6 {
                        a.get(4, m).map_err(fault)?
                    } else {
                        a.r9
                    };
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    zero(m, p, object)?;
                    let device = match slot {
                        4 | 7 => a.r8,
                        5 | 6 => a.r9,
                        _ => 0,
                    };
                    if device != 0 {
                        return Ok(DISCONNECTED);
                    }
                    if slot == 5 || slot == 6 || slot == 7 || a.rdx == 0 {
                        return Ok(INVALID);
                    }
                    Ok(READING_NOT_FOUND)
                }
                8..=11 => {
                    let (callback, token) = match slot {
                        8 => (a.get(5, m).map_err(fault)?, a.get(6, m).map_err(fault)?),
                        9 => (a.get(6, m).map_err(fault)?, a.get(7, m).map_err(fault)?),
                        _ => (a.r9, a.get(4, m).map_err(fault)?),
                    };
                    if token != 0 {
                        zero(m, token, object)?;
                    }
                    if a.rdx != 0 {
                        return Ok(DISCONNECTED);
                    }
                    if callback == 0 || m.fetch_instruction_byte(callback).is_err() {
                        return Ok(INVALID);
                    }
                    if (slot == 8 || slot == 9) && a.r8 as u32 == 0 {
                        return Ok(INVALID);
                    }
                    if slot == 9 && a.get(4, m).map_err(fault)? as u32 > 2 {
                        return Ok(INVALID);
                    }
                    if s.callbacks.len() >= 128 {
                        return Ok(OOM);
                    }
                    let next = s.next.checked_add(1).ok_or(LIMIT)?;
                    if token != 0 {
                        m.write_u64(token, next).map_err(fault)?;
                    }
                    s.next = next;
                    s.callbacks.insert(next, false);
                    Ok(0)
                }
                12 => {
                    if let Some(stopped) = s.callbacks.get_mut(&a.rdx) {
                        *stopped = true;
                    }
                    Ok(0)
                }
                13 => Ok(u64::from(s.callbacks.remove(&a.rdx).is_some())),
                14 => {
                    if a.rdx == 0 {
                        return Ok(POINTER);
                    }
                    zero(m, a.rdx, object)?;
                    Ok(NOTIMPL)
                }
                15..=19 => {
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    zero(m, a.r8, object)?;
                    Ok(if slot == 15 {
                        NOTIMPL
                    } else if a.rdx == 0 {
                        INVALID
                    } else {
                        DEVICE_NOT_FOUND
                    })
                }
                20 => Ok(NOTIMPL),
                21 => {
                    let policy = a.rdx as u32;
                    if policy & !3 != 0 {
                        return Err(LIMIT);
                    }
                    s.focus = policy;
                    Ok(0)
                }
                _ => Err(LIMIT),
            }
        });
    }
    let entries = NAMES.map(|name| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, name)
                .expect("GameInput slot"),
        )
    });
    registry.register_with_status(
        DLL,
        "GameInputCreate",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 {
                return Ok(POINTER);
            }
            let mut s = shared.lock().expect("GameInput state");
            out(m, a.rcx, s.address)?;
            if s.address == 0 {
                let address = match m.map_heap_allocation(PROCESS_HEAP, OBJECT_SIZE) {
                    Ok(p) => p,
                    Err(_) => {
                        zero(m, a.rcx, 0)?;
                        return Ok(OOM);
                    }
                };
                if out(m, a.rcx, address).is_err() {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                    return Err(LIMIT);
                }
                let mut bytes = Vec::with_capacity(OBJECT_SIZE);
                bytes.extend_from_slice(&(address + 8).to_le_bytes());
                for entry in entries {
                    bytes.extend_from_slice(&entry.to_le_bytes());
                }
                if let Err(e) = m.write_bytes(address, &bytes) {
                    m.release_heap_allocation(PROCESS_HEAP, address);
                    return Err(fault(e));
                }
                s.address = address;
            }
            reference(&mut s)?;
            m.write_u64(a.rcx, s.address).map_err(fault)?;
            Ok(0)
        },
    );
    // Public Windows export inventory supports ordinal 1; console ABI remains experimental.
    registry
        .try_ordinal_alias(DLL, "GameInputCreate", 1)
        .expect("GameInput ordinal 1");
}
