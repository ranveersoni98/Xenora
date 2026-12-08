// SPDX-License-Identifier: GPL-3.0-or-later
//! Public GameInput v0 interface and bounded current gamepad readings.
//! See microsoftconnect/GameInput include/v0/GameInput.h.
use super::{ServicesState, XInputControllerState};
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
const READING: [u8; 16] = [
    0x7a, 0x94, 0x56, 0x21, 0xfa, 0xe1, 0xe0, 0x4d, 0xa3, 0x0b, 0xd8, 0x12, 0x93, 0x1d, 0xbd, 0x8d,
];
const GAMEPAD: u32 = 0x0004_0000;
const GAMEPAD_STATE_BYTES: usize = 28;
const MAX_LIVE_READINGS: usize = 128;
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
const READING_NAMES: [&str; 25] = [
    "ReadingQueryInterface",
    "ReadingAddRef",
    "ReadingRelease",
    "ReadingGetInputKind",
    "ReadingGetSequenceNumber",
    "ReadingGetTimestamp",
    "ReadingGetDevice",
    "ReadingGetRawReport",
    "ReadingGetControllerAxisCount",
    "ReadingGetControllerAxisState",
    "ReadingGetControllerButtonCount",
    "ReadingGetControllerButtonState",
    "ReadingGetControllerSwitchCount",
    "ReadingGetControllerSwitchState",
    "ReadingGetKeyCount",
    "ReadingGetKeyState",
    "ReadingGetMouseState",
    "ReadingGetTouchCount",
    "ReadingGetTouchState",
    "ReadingGetMotionState",
    "ReadingGetArcadeStickState",
    "ReadingGetFlightStickState",
    "ReadingGetGamepadState",
    "ReadingGetRacingWheelState",
    "ReadingGetUiNavigationState",
];
const READING_SIZE: usize = 8 + 8 * READING_NAMES.len();

struct Reading {
    refs: u32,
    timestamp: u64,
    gamepad: XInputControllerState,
}

#[derive(Default)]
struct InputState {
    address: u64,
    refs: u32,
    next: u64,
    callbacks: BTreeMap<u64, bool>,
    focus: u32,
    readings: BTreeMap<u64, Reading>,
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn overlaps(p: u64, size: usize, object: u64, object_size: usize) -> bool {
    object != 0
        && p < object.saturating_add(object_size as u64)
        && p.saturating_add(size as u64) > object
}

impl InputState {
    fn validate_output(&self, m: &GuestMemory, p: u64, size: usize) -> Result<(), ExitReason> {
        if p == 0
            || overlaps(p, size, self.address, OBJECT_SIZE)
            || self
                .readings
                .keys()
                .any(|&address| overlaps(p, size, address, READING_SIZE))
        {
            return Err(LIMIT);
        }
        m.validate_access(p, size, "write").map_err(fault)
    }

    fn clear_output(&self, m: &mut GuestMemory, p: u64) -> Result<(), ExitReason> {
        self.validate_output(m, p, 8)?;
        m.write_u64(p, 0).map_err(fault)
    }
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

fn gamepad_bytes(state: XInputControllerState) -> [u8; GAMEPAD_STATE_BYTES] {
    // The public v0 button enum orders Menu/View and A/B/X/Y before the D-pad.
    // XInput orders the D-pad first and has a Guide bit without a v0 counterpart.
    let xinput = u32::from(state.buttons);
    let buttons = ((xinput & 0x0030) >> 4)
        | ((xinput & 0xf000) >> 10)
        | ((xinput & 0x000f) << 6)
        | ((xinput & 0x0300) << 2)
        | ((xinput & 0x00c0) << 6);
    let axis = |value: i16| f32::from(value) / if value < 0 { 32768.0 } else { 32767.0 };
    let values = [
        f32::from(state.left_trigger) / 255.0,
        f32::from(state.right_trigger) / 255.0,
        axis(state.left_x),
        axis(state.left_y),
        axis(state.right_x),
        axis(state.right_y),
    ];
    let mut bytes = [0; GAMEPAD_STATE_BYTES];
    bytes[..4].copy_from_slice(&buttons.to_le_bytes());
    for (out, value) in bytes[4..].chunks_exact_mut(4).zip(values) {
        out.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn register_readings(
    registry: &mut ImportRegistry,
    shared: &Arc<Mutex<InputState>>,
) -> [u64; READING_NAMES.len()] {
    for (slot, name) in READING_NAMES.iter().enumerate() {
        let shared = Arc::clone(shared);
        // Return a guest execution error for unsupported methods with no
        // HRESULT failure channel instead of reporting invented data.
        let status = match slot {
            0..=3 | 5 | 22 => ServiceStatus::Implemented,
            _ => ServiceStatus::Stub,
        };
        registry.register_with_status(PRIVATE, name, status, move |a, _, m| {
            let mut s = shared.lock().expect("GameInput state");
            let address = a.rcx;
            if !s.readings.contains_key(&address) {
                return Err(LIMIT);
            }
            match slot {
                0 => {
                    let p = a.r8;
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.validate_output(m, p, 8)?;
                    if a.rdx == 0 {
                        m.write_u64(p, 0).map_err(fault)?;
                        return Ok(INVALID);
                    }
                    let mut iid = [0; 16];
                    m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
                    if iid != READING && iid != UNKNOWN {
                        m.write_u64(p, 0).map_err(fault)?;
                        return Ok(NOINTERFACE);
                    }
                    let reading = s.readings.get_mut(&address).ok_or(LIMIT)?;
                    let refs = reading.refs.checked_add(1).ok_or(LIMIT)?;
                    m.write_u64(p, address).map_err(fault)?;
                    reading.refs = refs;
                    Ok(0)
                }
                1 => {
                    let reading = s.readings.get_mut(&address).ok_or(LIMIT)?;
                    reading.refs = reading.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(u64::from(reading.refs))
                }
                2 => {
                    let reading = s.readings.get_mut(&address).ok_or(LIMIT)?;
                    reading.refs -= 1;
                    let refs = reading.refs;
                    if refs == 0 {
                        s.readings.remove(&address);
                        m.release_heap_allocation(PROCESS_HEAP, address);
                    }
                    Ok(u64::from(refs))
                }
                3 => Ok(u64::from(GAMEPAD)),
                5 => Ok(s.readings[&address].timestamp),
                22 => {
                    if a.rdx == 0 {
                        return Ok(0);
                    }
                    s.validate_output(m, a.rdx, GAMEPAD_STATE_BYTES)?;
                    let reading = &s.readings[&address];
                    m.write_bytes(a.rdx, &gamepad_bytes(reading.gamepad))
                        .map_err(fault)?;
                    Ok(1)
                }
                _ => Err(LIMIT),
            }
        });
    }
    READING_NAMES.map(|name| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, name)
                .expect("GameInput reading slot"),
        )
    })
}

fn current_reading(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    p: u64,
    filter: u32,
    device: u64,
    entries: &[u64; READING_NAMES.len()],
) -> Result<u64, ExitReason> {
    if p == 0 {
        return Ok(POINTER);
    }
    s.validate_output(m, p, 8)?;
    m.write_u64(p, 0).map_err(fault)?;
    if device != 0 {
        return Ok(DISCONNECTED);
    }
    if filter == 0 {
        return Ok(INVALID);
    }
    let Some(gamepad) = (filter & GAMEPAD != 0)
        .then(|| host.first_xinput_controller())
        .flatten()
    else {
        return Ok(READING_NOT_FOUND);
    };
    if s.readings.len() >= MAX_LIVE_READINGS {
        return Ok(OOM);
    }
    let Ok(address) = m.map_heap_allocation(PROCESS_HEAP, READING_SIZE) else {
        return Ok(OOM);
    };
    let mut bytes = [0; READING_SIZE];
    bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
    for (field, entry) in bytes[8..].chunks_exact_mut(8).zip(entries) {
        field.copy_from_slice(&entry.to_le_bytes());
    }
    if let Err(e) = m
        .write_bytes(address, &bytes)
        .and_then(|()| m.write_u64(p, address))
    {
        m.release_heap_allocation(PROCESS_HEAP, address);
        return Err(fault(e));
    }
    s.readings.insert(
        address,
        Reading {
            refs: 1,
            timestamp: host.clock.performance_count() / 10,
            gamepad,
        },
    );
    Ok(0)
}

pub(super) fn register(registry: &mut ImportRegistry, host: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(InputState::default()));
    let reading_entries = register_readings(registry, &shared);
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
                    s.validate_output(m, a.r8, 8)?;
                    if a.rdx == 0 {
                        s.clear_output(m, a.r8)?;
                        return Ok(INVALID);
                    }
                    let mut iid = [0; 16];
                    m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
                    if iid != INPUT && iid != UNKNOWN {
                        s.clear_output(m, a.r8)?;
                        return Ok(NOINTERFACE);
                    }
                    let refs = s.refs.checked_add(1).ok_or(LIMIT)?;
                    m.write_u64(a.r8, object).map_err(fault)?;
                    s.refs = refs;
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
                4 => current_reading(&mut s, &host, m, a.r9, a.rdx as u32, a.r8, &reading_entries),
                5..=7 => {
                    let p = if slot == 5 || slot == 6 {
                        a.get(4, m).map_err(fault)?
                    } else {
                        a.r9
                    };
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, p)?;
                    let device = if slot == 7 { a.r8 } else { a.r9 };
                    if device != 0 {
                        return Ok(DISCONNECTED);
                    }
                    Ok(INVALID)
                }
                8..=11 => {
                    let (callback, token) = match slot {
                        8 => (a.get(5, m).map_err(fault)?, a.get(6, m).map_err(fault)?),
                        9 => (a.get(6, m).map_err(fault)?, a.get(7, m).map_err(fault)?),
                        _ => (a.r9, a.get(4, m).map_err(fault)?),
                    };
                    if token != 0 {
                        s.clear_output(m, token)?;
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
                    s.clear_output(m, a.rdx)?;
                    Ok(NOTIMPL)
                }
                15..=19 => {
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, a.r8)?;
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
            s.validate_output(m, a.rcx, 8)?;
            if s.address == 0 {
                let address = match m.map_heap_allocation(PROCESS_HEAP, OBJECT_SIZE) {
                    Ok(p) => p,
                    Err(_) => {
                        s.clear_output(m, a.rcx)?;
                        return Ok(OOM);
                    }
                };
                if overlaps(a.rcx, 8, address, OBJECT_SIZE) {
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
            let refs = s.refs.checked_add(1).ok_or(LIMIT)?;
            m.write_u64(a.rcx, s.address).map_err(fault)?;
            s.refs = refs;
            Ok(0)
        },
    );
    // Public Windows export inventory supports ordinal 1; console ABI remains experimental.
    registry
        .try_ordinal_alias(DLL, "GameInputCreate", 1)
        .expect("GameInput ordinal 1");
}
