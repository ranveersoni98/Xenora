// SPDX-License-Identifier: GPL-3.0-or-later
//! Public GameInput v0 interface and bounded gamepad readings.
//! See microsoftconnect/GameInput include/v0/GameInput.h.
use super::xinput::{XInputConnection, XInputHistoryError, XInputPublication};
use super::{ServicesState, XInputControllerState};
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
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
const DEVICE: [u8; 16] = [
    0xfb, 0x86, 0xdd, 0x31, 0x1b, 0x4c, 0x8a, 0x40, 0x86, 0x8f, 0x43, 0x9b, 0x3c, 0xd4, 0x71, 0x25,
];
const DEVICE_CONNECTED: u64 = 0x01;
const DEVICE_INPUT_ENABLED: u64 = 0x02;
const GAMEPAD: u32 = 0x0004_0000;
/// Keyboard input kind bit (GameInput v0 `GameInputKeyboard`).
const KEYBOARD: u32 = 0x10;
/// One keyboard reading key record: scan code (u32), code point (u32),
/// virtual key (u8), dead-key flag (u8), padding — 12 bytes total.
const KEY_STATE_BYTES: usize = 12;
const GAMEPAD_STATE_BYTES: usize = 28;
const MAX_LIVE_READINGS: usize = 128;
const MAX_LIVE_DEVICES: usize = 128;
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const NOINTERFACE: u64 = 0x80004002;
const NOTIMPL: u64 = 0x80004001;
const OOM: u64 = 0x8007000e;
const DISCONNECTED: u64 = 0x838a0001;
const DEVICE_NOT_FOUND: u64 = 0x838a0002;
const READING_NOT_FOUND: u64 = 0x838a0003;
const REFERENCE_TOO_OLD: u64 = 0x838a0004;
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
const DEVICE_NAMES: [&str; 22] = [
    "DeviceQueryInterface",
    "DeviceAddRef",
    "DeviceRelease",
    "DeviceGetDeviceInfo",
    "DeviceGetDeviceStatus",
    "DeviceGetBatteryState",
    "DeviceCreateForceFeedbackEffect",
    "DeviceIsForceFeedbackMotorPoweredOn",
    "DeviceSetForceFeedbackMotorGain",
    "DeviceSetHapticMotorState",
    "DeviceSetRumbleState",
    "DeviceSetInputSynchronizationState",
    "DeviceSendInputSynchronizationHint",
    "DevicePowerOff",
    "DeviceCreateRawDeviceReport",
    "DeviceGetRawDeviceFeature",
    "DeviceSetRawDeviceFeature",
    "DeviceSendRawDeviceOutput",
    "DeviceSendRawDeviceOutputWithResponse",
    "DeviceExecuteRawDeviceIoControl",
    "DeviceAcquireExclusiveRawDeviceAccess",
    "DeviceReleaseExclusiveRawDeviceAccess",
];
const DEVICE_SIZE: usize = 8 + 8 * DEVICE_NAMES.len();

#[derive(Clone, Copy)]
struct Vtables {
    reading: [u64; READING_NAMES.len()],
    device: [u64; DEVICE_NAMES.len()],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceKind {
    Gamepad(XInputConnection),
    /// The always-connected keyboard stand-in device (kind `KEYBOARD`).
    /// The reference model preallocates one and the title may walk only
    /// keyboard readings from it; its state is derived from the host pad
    /// publication (see [`keyboard_keys`]).
    Keyboard,
}

struct Device {
    kind: DeviceKind,
    refs: u32,
    // A guest cannot use Release to consume the reading's internal reference.
    guest_refs: u32,
    // Guest address of this device's info block (0 = not allocated yet);
    // allocated lazily by DeviceGetDeviceInfo.
    info: u64,
    // Stable 32-byte device identity (DeviceInfo.id at +0x20), assigned
    // once at creation; FindDeviceFromId searches by these bytes.
    id: [u8; 32],
}

/// Size of the guest DeviceInfo block returned by DeviceGetDeviceInfo
/// (public GameInput v0 layout: size/vendor/product/revision/interface/
/// collection/usage/versions, then the 32-byte id at offset 0x20).
const DEVICE_INFO_BYTES: usize = 0x140;

fn device_info_block(
    m: &mut GuestMemory,
    id: &[u8; 32],
    kind: DeviceKind,
) -> Result<u64, ExitReason> {
    let Ok(address) = m.map_heap_allocation(PROCESS_HEAP, DEVICE_INFO_BYTES) else {
        return Ok(0);
    };
    let mut bytes = vec![0u8; DEVICE_INFO_BYTES];
    bytes[0..4].copy_from_slice(&(DEVICE_INFO_BYTES as u32).to_le_bytes());
    // supported_input at 0x68: the device's kind bits.
    let supported = match kind {
        DeviceKind::Gamepad(_) => GAMEPAD,
        DeviceKind::Keyboard => KEYBOARD,
    };
    bytes[0x68..0x6c].copy_from_slice(&supported.to_le_bytes());
    // rumble_motors at 0x6c: low+high frequency motors on a gamepad, none
    // on the keyboard device.
    let rumble = match kind {
        DeviceKind::Gamepad(_) => 0x3u32,
        DeviceKind::Keyboard => 0,
    };
    bytes[0x6c..0x70].copy_from_slice(&rumble.to_le_bytes());
    bytes[0x20..0x40].copy_from_slice(id);
    bytes[0x40..0x60].copy_from_slice(id);
    if let Err(error) = m.write_bytes(address, &bytes) {
        m.release_heap_allocation(PROCESS_HEAP, address);
        return Err(fault(error));
    }
    Ok(address)
}

struct Reading {
    refs: u32,
    /// Gamepad publication this reading snapshots; `None` for keyboard
    /// readings, which carry `keys` instead.
    publication: Option<XInputPublication>,
    device: u64,
    kind: u32,
    keys: Vec<[u8; KEY_STATE_BYTES]>,
    seq: u64,
    timestamp: u64,
}

/// One entry in the keyboard device's bounded reading history.
#[derive(Clone)]
struct KeyboardSnapshot {
    seq: u64,
    timestamp: u64,
    keys: Vec<[u8; KEY_STATE_BYTES]>,
}

/// One registered GameInput callback (slots 8-11). Only device callbacks
/// (slot 9) are ever delivered; reading/guide/layout callbacks are stored
/// for token bookkeeping and never invoked, mirroring the measured
/// consumer pattern (titles poll readings).
struct CallbackReg {
    callback: u64,
    context: u64,
    stopped: bool,
    /// Specific-device filter from registration (`rdx`): 0 = any device.
    device: u64,
}

#[derive(Default)]
struct InputState {
    address: u64,
    refs: u32,
    next: u64,
    callbacks: BTreeMap<u64, CallbackReg>,
    focus: u32,
    next_device_tag: u64,
    readings: BTreeMap<u64, Reading>,
    devices: BTreeMap<u64, Device>,
    keyboard_history: std::collections::VecDeque<KeyboardSnapshot>,
    keyboard_seq: u64,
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
            || self
                .devices
                .keys()
                .any(|&address| overlaps(p, size, address, DEVICE_SIZE))
        {
            return Err(LIMIT);
        }
        m.validate_access(p, size, "write").map_err(fault)
    }

    fn clear_output(&self, m: &mut GuestMemory, p: u64) -> Result<(), ExitReason> {
        self.validate_output(m, p, 8)?;
        m.write_u64(p, 0).map_err(fault)
    }

    fn retain_reading_device(
        &mut self,
        m: &mut GuestMemory,
        connection: XInputConnection,
        entries: &[u64; DEVICE_NAMES.len()],
    ) -> Result<Option<u64>, ExitReason> {
        if let Some((&address, device)) = self.devices.iter_mut().find(|(_, device)| {
            matches!(device.kind, DeviceKind::Gamepad(c) if c.slot() == connection.slot())
        }) {
            device.refs = device.refs.checked_add(1).ok_or(LIMIT)?;
            return Ok(Some(address));
        }
        if self.devices.len() >= MAX_LIVE_DEVICES {
            return Ok(None);
        }
        let Some(address) = allocate_object(m, entries)? else {
            return Ok(None);
        };
        self.next_device_tag = self.next_device_tag.saturating_add(1);
        let tag = self.next_device_tag;
        let mut id = [0u8; 32];
        id[..6].copy_from_slice(b"xenora");
        id[6..14].copy_from_slice(&tag.to_le_bytes());
        id[31] = tag as u8;
        self.devices.insert(
            address,
            Device {
                kind: DeviceKind::Gamepad(connection),
                refs: 1,
                guest_refs: 0,
                info: 0,
                id,
            },
        );
        Ok(Some(address))
    }

    /// The single always-connected keyboard device, created on first use.
    fn retain_keyboard_device(
        &mut self,
        m: &mut GuestMemory,
        entries: &[u64; DEVICE_NAMES.len()],
    ) -> Result<Option<u64>, ExitReason> {
        if let Some((&address, device)) = self
            .devices
            .iter_mut()
            .find(|(_, device)| device.kind == DeviceKind::Keyboard)
        {
            device.refs = device.refs.checked_add(1).ok_or(LIMIT)?;
            return Ok(Some(address));
        }
        if self.devices.len() >= MAX_LIVE_DEVICES {
            return Ok(None);
        }
        let Some(address) = allocate_object(m, entries)? else {
            return Ok(None);
        };
        self.next_device_tag = self.next_device_tag.saturating_add(1);
        let tag = self.next_device_tag;
        let mut id = [0u8; 32];
        id[..6].copy_from_slice(b"xenora");
        id[6..14].copy_from_slice(&tag.to_le_bytes());
        id[31] = tag as u8;
        self.devices.insert(
            address,
            Device {
                kind: DeviceKind::Keyboard,
                refs: 1,
                guest_refs: 0,
                info: 0,
                id,
            },
        );
        Ok(Some(address))
    }

    /// Current keyboard snapshot, appended to the bounded history when
    /// the derived key set changes (the reference model sequences a new
    /// reading per state change, history 32).
    fn keyboard_snapshot(&mut self, host: &ServicesState) -> KeyboardSnapshot {
        let keys = keyboard_keys(host);
        let unchanged = self
            .keyboard_history
            .back()
            .is_some_and(|last| last.keys == keys);
        if !unchanged {
            self.keyboard_seq = self.keyboard_seq.saturating_add(1).max(1);
            self.keyboard_history.push_back(KeyboardSnapshot {
                seq: self.keyboard_seq,
                timestamp: host.clock.performance_count() / 10,
                keys,
            });
            while self.keyboard_history.len() > 32 {
                self.keyboard_history.pop_front();
            }
        }
        self.keyboard_history
            .back()
            .expect("keyboard history")
            .clone()
    }

    fn release_device(
        &mut self,
        _m: &mut GuestMemory,
        address: u64,
        guest: bool,
    ) -> Result<u64, ExitReason> {
        // Devices are immortal per connection: a guest Release (even a
        // final one from a probe callback) never frees the object, so a
        // stored device pointer stays valid for later readings. Counts
        // saturate instead of faulting on over-release.
        let device = self.devices.get_mut(&address).ok_or(LIMIT)?;
        if guest {
            device.guest_refs = device.guest_refs.saturating_sub(1);
        }
        device.refs = device.refs.saturating_sub(1);
        Ok(u64::from(device.refs))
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

fn allocate_object<const SLOTS: usize>(
    m: &mut GuestMemory,
    entries: &[u64; SLOTS],
) -> Result<Option<u64>, ExitReason> {
    let size = 8 + 8 * SLOTS;
    let Ok(address) = m.map_heap_allocation(PROCESS_HEAP, size) else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(size);
    bytes.extend_from_slice(&(address + 8).to_le_bytes());
    for entry in entries {
        bytes.extend_from_slice(&entry.to_le_bytes());
    }
    if let Err(error) = m.write_bytes(address, &bytes) {
        m.release_heap_allocation(PROCESS_HEAP, address);
        return Err(fault(error));
    }
    Ok(Some(address))
}

fn return_device(
    s: &mut InputState,
    m: &mut GuestMemory,
    address: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    s.validate_output(m, output, 8)?;
    let device = s.devices.get_mut(&address).ok_or(LIMIT)?;
    let refs = device.refs.checked_add(1).ok_or(LIMIT)?;
    m.write_u64(output, address).map_err(fault)?;
    device.refs = refs;
    device.guest_refs += 1;
    Ok(0)
}

fn register_devices(
    registry: &mut ImportRegistry,
    shared: &Arc<Mutex<InputState>>,
    host: &Arc<ServicesState>,
) -> [u64; DEVICE_NAMES.len()] {
    for (slot, name) in DEVICE_NAMES.iter().enumerate() {
        let shared = Arc::clone(shared);
        let host = Arc::clone(host);
        let status = match slot {
            0..=4 => ServiceStatus::Implemented,
            _ => ServiceStatus::Stub,
        };
        registry.register_with_status(PRIVATE, name, status, move |a, _, m| {
            if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                eprintln!(
                    "[gameinput-trace] DeviceSlot slot={slot} name={name} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                    a.rcx, a.rdx, a.r8, a.r9
                );
            }
            let mut s = shared.lock().expect("GameInput state");
            let address = a.rcx;
            let device = s.devices.get_mut(&address).ok_or(LIMIT)?;
            match slot {
                0 => {
                    let p = a.r8;
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.validate_output(m, p, 8)?;
                    if a.rdx == 0 {
                        s.clear_output(m, p)?;
                        return Ok(INVALID);
                    }
                    let mut iid = [0; 16];
                    m.read_bytes(a.rdx, &mut iid).map_err(fault)?;
                    if iid != DEVICE && iid != UNKNOWN {
                        s.clear_output(m, p)?;
                        return Ok(NOINTERFACE);
                    }
                    return_device(&mut s, m, address, p)
                }
                1 => {
                    device.refs = device.refs.checked_add(1).ok_or(LIMIT)?;
                    device.guest_refs += 1;
                    // Immortal devices: AddRef/Release report 1 (the
                    // reference model returns a constant 1 here).
                    Ok(1)
                }
                2 => {
                    s.release_device(m, address, true)?;
                    Ok(1)
                }
                // DeviceSetRumbleState (slot 10) is a void no-op here: no
                // host rumble is driven, and a correct guest ignores the
                // return either way.
                10 => Ok(0),
                5.. => Ok(NOTIMPL),
                3 => {
                    // DeviceGetDeviceInfo: returns a guest pointer to the
                    // device's info block (allocated lazily, owned by the
                    // immortal device object).
                    if device.info == 0 {
                        let id = device.id;
                        let kind = device.kind;
                        device.info = device_info_block(m, &id, kind)?;
                        if device.info == 0 {
                            return Ok(OOM);
                        }
                    }
                    Ok(device.info)
                }
                4 => Ok(
                    match device.kind {
                        // The keyboard device is always connected.
                        DeviceKind::Keyboard => DEVICE_CONNECTED | DEVICE_INPUT_ENABLED,
                        DeviceKind::Gamepad(c)
                            if host.xinput_publication_slot(c.slot()).is_some() =>
                        {
                            DEVICE_CONNECTED | DEVICE_INPUT_ENABLED
                        }
                        DeviceKind::Gamepad(_) => 0,
                    },
                ),
            }
        });
    }
    DEVICE_NAMES.map(|name| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, name)
                .expect("GameInput device slot"),
        )
    })
}

fn key_record(scan_code: u32, virtual_key: u8) -> [u8; KEY_STATE_BYTES] {
    let mut bytes = [0u8; KEY_STATE_BYTES];
    bytes[0..4].copy_from_slice(&scan_code.to_le_bytes());
    // code_point stays 0: the title reads scan codes and virtual keys.
    bytes[8] = virtual_key;
    bytes
}

/// The keyboard device's currently-down keys, derived by inverting the
/// latest pad publication (the same stand-in mapping the user32 key-state
/// services use): a held A reads as both Return and Space, Start as both
/// Escape and Tab, stick deflection past half travel as WASD/IJKL, and
/// either trigger past half as Z/C. Scan codes are the extended
/// PS/2-style codes `MapVirtualKey(MAPVK_VK_TO_VSC_EX)` returns.
fn keyboard_keys(host: &ServicesState) -> Vec<[u8; KEY_STATE_BYTES]> {
    let Some(publication) = host.xinput_publication(None) else {
        return Vec::new();
    };
    let pad = publication.gamepad;
    const DPAD_UP: u16 = 0x0001;
    const DPAD_DOWN: u16 = 0x0002;
    const DPAD_LEFT: u16 = 0x0004;
    const DPAD_RIGHT: u16 = 0x0008;
    const START: u16 = 0x0010;
    const BACK: u16 = 0x0020;
    const LEFT_THUMB: u16 = 0x0040;
    const RIGHT_THUMB: u16 = 0x0080;
    const LEFT_SHOULDER: u16 = 0x0100;
    const RIGHT_SHOULDER: u16 = 0x0200;
    const A: u16 = 0x1000;
    const B: u16 = 0x2000;
    const X: u16 = 0x4000;
    const Y: u16 = 0x8000;
    let mut keys = Vec::new();
    let mut held = |bit: u16, scan: u32, vk: u8, keys: &mut Vec<[u8; KEY_STATE_BYTES]>| {
        if pad.buttons & bit != 0 {
            keys.push(key_record(scan, vk));
        }
    };
    // (button bit, scan code, virtual key); A and Start appear twice.
    for (bit, scan, vk) in [
        (A, 0x1c, 0x0d),     // Return
        (A, 0x39, 0x20),     // Space
        (START, 0x01, 0x1b), // Escape
        (START, 0x0f, 0x09), // Tab
        (B, 0x0e, 0x08),     // Backspace
        (BACK, 0x2f, b'V'),
        (LEFT_SHOULDER, 0x10, b'Q'),
        (RIGHT_SHOULDER, 0x12, b'E'),
        (X, 0x2d, b'X'),
        (Y, 0x15, b'Y'),
        (LEFT_THUMB, 0x2a, 0xa0),
        (RIGHT_THUMB, 0x36, 0xa1),
        (DPAD_UP, 0xe048, 0x26),
        (DPAD_DOWN, 0xe050, 0x28),
        (DPAD_LEFT, 0xe04b, 0x25),
        (DPAD_RIGHT, 0xe04d, 0x27),
    ] {
        held(bit, scan, vk, &mut keys);
    }
    if pad.left_trigger >= 128 {
        keys.push(key_record(0x2c, b'Z'));
    }
    if pad.right_trigger >= 128 {
        keys.push(key_record(0x2e, b'C'));
    }
    const HALF: i16 = 16384;
    if pad.left_x > HALF {
        keys.push(key_record(0x20, b'D'));
    } else if pad.left_x < -HALF {
        keys.push(key_record(0x1e, b'A'));
    }
    if pad.left_y > HALF {
        keys.push(key_record(0x11, b'W'));
    } else if pad.left_y < -HALF {
        keys.push(key_record(0x1f, b'S'));
    }
    if pad.right_x > HALF {
        keys.push(key_record(0x26, b'L'));
    } else if pad.right_x < -HALF {
        keys.push(key_record(0x24, b'J'));
    }
    if pad.right_y > HALF {
        keys.push(key_record(0x17, b'I'));
    } else if pad.right_y < -HALF {
        keys.push(key_record(0x25, b'K'));
    }
    keys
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
            0..=6 | 14 | 15 | 22 => ServiceStatus::Implemented,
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
                        let device = reading.device;
                        s.readings.remove(&address);
                        m.release_heap_allocation(PROCESS_HEAP, address);
                        s.release_device(m, device, false)?;
                    }
                    Ok(u64::from(refs))
                }
                3 => Ok(u64::from(s.readings[&address].kind)),
                4 => Ok(s.readings[&address].seq),
                5 => Ok(s.readings[&address].timestamp),
                6 => {
                    let device = s.readings[&address].device;
                    return_device(&mut s, m, device, a.rdx)
                }
                14 => Ok(u64::from(s.readings[&address].keys.len() as u32)),
                15 => {
                    // ReadingGetKeyState(this, count=rdx, out=r8): copy up
                    // to `count` key records, return how many were copied
                    // (0 for a gamepad reading).
                    let count = a.rdx as u32;
                    if a.r8 == 0 || count == 0 {
                        return Ok(0);
                    }
                    let reading = &s.readings[&address];
                    let n = reading.keys.len().min(count as usize);
                    if n == 0 {
                        return Ok(0);
                    }
                    s.validate_output(m, a.r8, n * KEY_STATE_BYTES)?;
                    let mut bytes = Vec::with_capacity(n * KEY_STATE_BYTES);
                    for key in &reading.keys[..n] {
                        bytes.extend_from_slice(key);
                    }
                    m.write_bytes(a.r8, &bytes).map_err(fault)?;
                    Ok(n as u64)
                }
                22 => {
                    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                        eprintln!(
                            "[gameinput-trace] ReadingGetGamepadState rcx={:#x} rdx={:#x}",
                            a.rcx, a.rdx
                        );
                    }
                    if a.rdx == 0 {
                        return Ok(0);
                    }
                    s.validate_output(m, a.rdx, GAMEPAD_STATE_BYTES)?;
                    let reading = &s.readings[&address];
                    let Some(publication) = &reading.publication else {
                        return Ok(0);
                    };
                    m.write_bytes(a.rdx, &gamepad_bytes(publication.gamepad))
                        .map_err(fault)?;
                    Ok(1)
                }
                // Unsupported reading kinds report "nothing" (0) rather
                // than faulting the guest, matching the reference model
                // for count/state probes on a gamepad reading.
                _ => Ok(0),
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
    entries: &Vtables,
) -> Result<u64, ExitReason> {
    if p == 0 {
        return Ok(POINTER);
    }
    s.clear_output(m, p)?;
    let Ok(target) = device_filter(s, device) else {
        return Ok(DISCONNECTED);
    };
    if filter == 0 {
        return Ok(INVALID);
    }
    // Keyboard path: the caller named the keyboard device, or asked for
    // keyboard readings only with no specific device. The keyboard
    // device is always connected, so this succeeds even with no pad.
    let keyboard_wanted = (filter & KEYBOARD != 0)
        && (target == DeviceTarget::Keyboard
            || (target == DeviceTarget::Any && filter & GAMEPAD == 0));
    if keyboard_wanted {
        let snapshot = s.keyboard_snapshot(host);
        if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
            static GI_KB_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = GI_KB_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !snapshot.keys.is_empty() || n % 600 == 0 {
                eprintln!(
                    "[gameinput-trace] GetCurrentReading(keyboard) n={n} device={device:#x} keys={} seq={}",
                    snapshot.keys.len(),
                    snapshot.seq
                );
            }
        }
        return publish_keyboard_reading(s, m, p, snapshot, entries);
    }
    let connection = match target {
        DeviceTarget::Gamepad(c) => Some(c),
        DeviceTarget::Any => None,
        DeviceTarget::Keyboard => return Ok(READING_NOT_FOUND),
    };
    let publication = match connection {
        Some(c) => host.xinput_publication_slot(c.slot()),
        None => host.xinput_publication(None),
    };
    if connection.is_some() && publication.is_none() {
        return Ok(DISCONNECTED);
    }
    let Some(publication) = publication.filter(|_| filter & GAMEPAD != 0) else {
        return Ok(READING_NOT_FOUND);
    };
    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
        static GI_POLL_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = GI_POLL_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if publication.gamepad.buttons != 0 || n % 600 == 0 {
            eprintln!(
                "[gameinput-trace] GetCurrentReading n={n} device={device:#x} filter={filter:#x} buttons={:#x} ts={}",
                publication.gamepad.buttons, publication.timestamp
            );
        }
    }
    publish_reading(s, m, p, publication, entries)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceTarget {
    Any,
    Gamepad(XInputConnection),
    Keyboard,
}

fn device_filter(s: &InputState, device: u64) -> Result<DeviceTarget, ()> {
    if device == 0 {
        return Ok(DeviceTarget::Any);
    }
    match s.devices.get(&device).map(|device| device.kind) {
        Some(DeviceKind::Keyboard) => Ok(DeviceTarget::Keyboard),
        Some(DeviceKind::Gamepad(c)) => Ok(DeviceTarget::Gamepad(c)),
        None => Err(()),
    }
}

fn adjacent_reading(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    args: &crate::imports::Win64Args,
    next: bool,
    entries: &Vtables,
) -> Result<u64, ExitReason> {
    let output = args.get(4, m).map_err(fault)?;
    if output == 0 {
        return Ok(POINTER);
    }
    s.clear_output(m, output)?;
    let Some(reference) = s.readings.get(&args.rdx) else {
        return Ok(INVALID);
    };
    let filter = args.r8 as u32;
    if filter == 0 {
        return Ok(INVALID);
    }
    let Ok(target) = device_filter(s, args.r9) else {
        return Ok(DISCONNECTED);
    };
    // Keyboard reference: walk the bounded keyboard history by sequence.
    if reference.kind == KEYBOARD {
        if filter & KEYBOARD == 0 {
            return Ok(READING_NOT_FOUND);
        }
        let seq = reference.seq;
        let history: Vec<KeyboardSnapshot> = s.keyboard_history.iter().cloned().collect();
        let at = history.iter().position(|snap| snap.seq == seq);
        let neighbor = at.and_then(|index| {
            if next {
                history.get(index + 1)
            } else if index > 0 {
                history.get(index - 1)
            } else {
                None
            }
        });
        return match neighbor {
            Some(snapshot) => {
                let snapshot = snapshot.clone();
                publish_keyboard_reading(s, m, output, snapshot, entries)
            }
            None if at.is_none() => Ok(REFERENCE_TOO_OLD),
            None => Ok(READING_NOT_FOUND),
        };
    }
    let (connection, publication_ref) = match (target, &reference.publication) {
        (DeviceTarget::Gamepad(c), _) => (Some(c), reference.publication),
        (DeviceTarget::Any, _) => (None, reference.publication),
        (DeviceTarget::Keyboard, _) => return Ok(READING_NOT_FOUND),
    };
    let Some(publication_ref) = publication_ref else {
        return Ok(READING_NOT_FOUND);
    };
    match host.xinput_adjacent_publication(publication_ref, connection, next) {
        Err(XInputHistoryError::Disconnected) => Ok(DISCONNECTED),
        Err(XInputHistoryError::ReferenceTooOld) => Ok(REFERENCE_TOO_OLD),
        Ok(Some(publication)) if filter & GAMEPAD != 0 => {
            publish_reading(s, m, output, publication, entries)
        }
        Ok(_) => Ok(READING_NOT_FOUND),
    }
}

fn publish_reading(
    s: &mut InputState,
    m: &mut GuestMemory,
    p: u64,
    publication: XInputPublication,
    entries: &Vtables,
) -> Result<u64, ExitReason> {
    if s.readings.len() >= MAX_LIVE_READINGS {
        return Ok(OOM);
    }
    let Some(device) = s.retain_reading_device(m, publication.connection, &entries.device)? else {
        return Ok(OOM);
    };
    let reading = allocate_object(m, &entries.reading).and_then(|address| {
        let Some(address) = address else {
            return Ok(None);
        };
        if let Err(error) = m.write_u64(p, address) {
            m.release_heap_allocation(PROCESS_HEAP, address);
            return Err(fault(error));
        }
        Ok(Some(address))
    });
    let address = match reading {
        Ok(Some(address)) => address,
        result => {
            s.release_device(m, device, false)?;
            return result.map(|_| OOM);
        }
    };
    let seq = publication.ordinal;
    let timestamp = publication.timestamp;
    s.readings.insert(
        address,
        Reading {
            refs: 1,
            publication: Some(publication),
            device,
            kind: GAMEPAD,
            keys: Vec::new(),
            seq,
            timestamp,
        },
    );
    Ok(0)
}

/// Publish one keyboard reading from a history snapshot.
fn publish_keyboard_reading(
    s: &mut InputState,
    m: &mut GuestMemory,
    p: u64,
    snapshot: KeyboardSnapshot,
    entries: &Vtables,
) -> Result<u64, ExitReason> {
    if s.readings.len() >= MAX_LIVE_READINGS {
        return Ok(OOM);
    }
    let Some(device) = s.retain_keyboard_device(m, &entries.device)? else {
        return Ok(OOM);
    };
    let reading = allocate_object(m, &entries.reading).and_then(|address| {
        let Some(address) = address else {
            return Ok(None);
        };
        if let Err(error) = m.write_u64(p, address) {
            m.release_heap_allocation(PROCESS_HEAP, address);
            return Err(fault(error));
        }
        Ok(Some(address))
    });
    let address = match reading {
        Ok(Some(address)) => address,
        result => {
            s.release_device(m, device, false)?;
            return result.map(|_| OOM);
        }
    };
    s.readings.insert(
        address,
        Reading {
            refs: 1,
            publication: None,
            device,
            kind: KEYBOARD,
            keys: snapshot.keys,
            seq: snapshot.seq,
            timestamp: snapshot.timestamp,
        },
    );
    Ok(0)
}

/// A device-connect delivery computed at callback registration: invoke
/// the guest callback once with (token, context, device, timestamp,
/// current=CONNECTED, previous=0) — the measured guest dereferences the
/// device argument in r8 (see attach site).
struct DeviceDelivery {
    callback: u64,
    token: u64,
    context: u64,
    device: u64,
    timestamp: u64,
}

struct GameInputDeviceCallbackTask {
    stack: [u64; 2],
}

impl CallbackTask for GameInputDeviceCallbackTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        _memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        Ok(CallbackStep::Return(0))
    }
}

const STATUS_CONNECTED_BOTH: u64 = 0x3;

/// Shared registration logic for slots 8-11. Returns the HRESULT-shaped
/// result plus, for device callbacks (slot 9) with enumeration requested
/// and a matching connected publication, one enumeration delivery.
/// Reading/guide/layout callbacks are stored but never delivered (the
/// measured consumer pattern polls readings instead).
fn register_callback_inner(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    slot: usize,
    a: &crate::imports::Win64Args,
    vtables: &Vtables,
) -> Result<(u64, Option<DeviceDelivery>), ExitReason> {
    let (callback, token) = match slot {
        8 => (a.get(5, m).map_err(fault)?, a.get(6, m).map_err(fault)?),
        9 => (a.get(6, m).map_err(fault)?, a.get(7, m).map_err(fault)?),
        _ => (a.r9, a.get(4, m).map_err(fault)?),
    };
    let context = match slot {
        8 => a.get(4, m).map_err(fault)?,
        9 => a.get(5, m).map_err(fault)?,
        _ => a.r8,
    };
    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
        eprintln!(
            "[gameinput-trace] RegisterCallback slot={slot} callback={callback:#x} token_arg={token:#x} enum_or_ctx={:#x} ctx_or_dev={:#x} rdx={:#x} r8={:#x} r9={:#x}",
            a.get(4, m).unwrap_or(0),
            a.get(5, m).unwrap_or(0),
            a.rdx,
            a.r8,
            a.r9
        );
    }
    if token != 0 {
        s.clear_output(m, token)?;
    }
    // `rdx` is a specific-device filter for slots 8-11 (0 = any device):
    // accept and store it rather than failing the registration. The
    // reference model treats it exactly that way; failing here aborted
    // guest input init sequences that register per-device callbacks.
    if callback == 0 || m.fetch_instruction_byte(callback).is_err() {
        return Ok((INVALID, None));
    }
    if (slot == 8 || slot == 9) && a.r8 as u32 == 0 {
        return Ok((INVALID, None));
    }
    let enumeration = if slot == 9 {
        a.get(4, m).map_err(fault)? as u32
    } else {
        0
    };
    // Enumeration modes: 0 = none, 1 = async, any other nonzero = call
    // synchronously (all delivered synchronously here). No upper bound.
    if s.callbacks.len() >= 128 {
        return Ok((OOM, None));
    }
    let next = s.next.checked_add(1).ok_or(LIMIT)?;
    if token != 0 {
        m.write_u64(token, next).map_err(fault)?;
    }
    s.next = next;
    s.callbacks.insert(
        next,
        CallbackReg {
            callback,
            context,
            stopped: false,
            device: a.rdx,
        },
    );
    let mut delivery = None;
    // Enumeration delivery: one event for the first matching connected
    // device — a gamepad if the kind filter admits one and a publication
    // exists, else the always-connected keyboard device. A specific-device
    // filter (`rdx`) restricts delivery to that exact device.
    let enumerated_device = if slot == 9 && enumeration != 0 && (a.r9 as u32) & 0x3 != 0 {
        let want_gamepad = (a.r8 as u32) & GAMEPAD != 0;
        let want_keyboard = (a.r8 as u32) & KEYBOARD != 0;
        let specified = a.rdx;
        let mut found = None;
        if want_gamepad
            && let Some(publication) = host.xinput_publication(None)
            && (specified == 0
                || s.devices
                    .get(&specified)
                    .is_some_and(|d| matches!(d.kind, DeviceKind::Gamepad(c) if c.slot() == publication.connection.slot())))
        {
            found = s.retain_reading_device(m, publication.connection, &vtables.device)?;
        }
        if found.is_none() && want_keyboard {
            let keyboard_ok = specified == 0
                || s.devices
                    .get(&specified)
                    .is_some_and(|d| d.kind == DeviceKind::Keyboard);
            if keyboard_ok {
                found = s.retain_keyboard_device(m, &vtables.device)?;
            }
        }
        found
    } else {
        None
    };
    if slot == 9
        && enumeration != 0
        && (a.r9 as u32) & 0x3 != 0
        && let Some(device) = enumerated_device
    {
        // Delivery transfers one guest reference (the guest releases it
        // via DeviceRelease); without it the device gate rejects the
        // guest's own AddRef call inside the callback.
        if let Some(dev) = s.devices.get_mut(&device) {
            dev.guest_refs = dev.guest_refs.saturating_add(1);
        }
        delivery = Some(DeviceDelivery {
            callback,
            token: next,
            context,
            device,
            timestamp: host.clock.performance_count() / 10,
        });
        if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
            eprintln!(
                "[gameinput-trace] DeviceCallback enumeration delivery device={device:#x} callback={callback:#x}"
            );
        }
    }
    Ok((0, delivery))
}

pub(super) fn register(registry: &mut ImportRegistry, host: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(InputState::default()));
    let vtables = Vtables {
        reading: register_readings(registry, &shared),
        device: register_devices(registry, &shared, host),
    };
    for (slot, name) in NAMES.iter().enumerate() {
        let shared = Arc::clone(&shared);
        let host = Arc::clone(host);
        let vtables = vtables;
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                static GI_ALL_N: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = GI_ALL_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 5000 {
                    eprintln!(
                        "[gameinput-trace] slot={slot} {name} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                        a.rcx, a.rdx, a.r8, a.r9
                    );
                }
            }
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
                4 => {
                    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                        static GI_ENTRY_N: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let n = GI_ENTRY_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n % 600 == 0 {
                            eprintln!(
                                "[gameinput-trace] GetCurrentReading entry n={n} filter={:#x} device={:#x} out={:#x}",
                                a.rdx, a.r8, a.r9
                            );
                        }
                    }
                    current_reading(&mut s, &host, m, a.r9, a.rdx as u32, a.r8, &vtables)
                }
                5 | 6 => adjacent_reading(&mut s, &host, m, a, slot == 5, &vtables),
                7 => {
                    // InputGetTemporalReading(timestamp=rdx, device=r8,
                    // out=r9): the device's reading at or before the
                    // given GameInput timestamp (100ns units).
                    let p = a.r9;
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, p)?;
                    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                        static GI_TEMP_ENTRY_N: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let n =
                            GI_TEMP_ENTRY_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n % 600 == 0 {
                            eprintln!(
                                "[gameinput-trace] GetTemporalReading entry n={n} time={:#x} device={:#x} out={p:#x}",
                                a.rdx, a.r8
                            );
                        }
                    }
                    let Ok(target) = device_filter(&s, a.r8) else {
                        return Ok(DISCONNECTED);
                    };
                    // Guest timestamps are the µs values slot 3 returns;
                    // publication timestamps are µs too — no conversion.
                    let time_us = a.rdx;
                    if target == DeviceTarget::Keyboard {
                        // Newest keyboard snapshot at or before the time
                        // (refreshing the live snapshot first).
                        let _ = s.keyboard_snapshot(&host);
                        let snapshot = s
                            .keyboard_history
                            .iter()
                            .rev()
                            .find(|snap| snap.timestamp <= time_us)
                            .cloned();
                        return match snapshot {
                            Some(snapshot) => {
                                publish_keyboard_reading(&mut s, m, p, snapshot, &vtables)
                            }
                            None => Ok(READING_NOT_FOUND),
                        };
                    }
                    let connection = match target {
                        DeviceTarget::Gamepad(c) => Some(c),
                        _ => None,
                    };
                    match host.xinput_temporal_publication(connection, time_us) {
                        Some(publication) => {
                            if std::env::var_os("XENORA_GAMEINPUT_TRACE")
                                .is_some_and(|v| v == "1")
                            {
                                static GI_TEMP_N: std::sync::atomic::AtomicU64 =
                                    std::sync::atomic::AtomicU64::new(0);
                                let n = GI_TEMP_N
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if publication.gamepad.buttons != 0 || n % 600 == 0 {
                                    eprintln!(
                                        "[gameinput-trace] GetTemporalReading n={n} device={:#x} time_us={time_us} buttons={:#x} ts={}",
                                        a.r8, publication.gamepad.buttons, publication.timestamp
                                    );
                                }
                            }
                            publish_reading(&mut s, m, p, publication, &vtables)
                        }
                        None => Ok(READING_NOT_FOUND),
                    }
                }
                8..=11 => {
                    let (hr, _) = register_callback_inner(&mut s, &host, m, slot, a, &vtables)?;
                    Ok(hr)
                }
                12 => {
                    if let Some(reg) = s.callbacks.get_mut(&a.rdx) {
                        reg.stopped = true;
                    }
                    Ok(0)
                }
                13 => Ok(u64::from(s.callbacks.remove(&a.rdx).is_some())),
                14 => {
                    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                        eprintln!(
                            "[gameinput-trace] CreateDispatcher rdx={:#x} r8={:#x} r9={:#x}",
                            a.rdx, a.r8, a.r9
                        );
                    }
                    if a.rdx == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, a.rdx)?;
                    Ok(NOTIMPL)
                }
                16 => {
                    // InputFindDeviceFromId(id=rdx, out=r8): search live
                    // devices by their stable 32-byte DeviceInfo id.
                    let p = a.r8;
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, p)?;
                    if a.rdx == 0 {
                        return Ok(INVALID);
                    }
                    let mut wanted = [0u8; 32];
                    m.read_bytes(a.rdx, &mut wanted).map_err(fault)?;
                    match s
                        .devices
                        .iter()
                        .find(|(_, d)| d.id == wanted)
                        .map(|(&addr, _)| addr)
                    {
                        Some(addr) => return_device(&mut s, m, addr, p),
                        None => Ok(DEVICE_NOT_FOUND),
                    }
                }
                15 => {
                    // InputCreateAggregateDevice(kind=rdx, out=r8): hand
                    // back the existing device for the requested kind
                    // when one is connected (the aggregate of one), so
                    // consumers polling the aggregate device can poll.
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, a.r8)?;
                    let kind = a.rdx as u32;
                    if kind & GAMEPAD != 0
                        && let Some(publication) = host.xinput_publication(None)
                        && let Some(device) =
                            s.retain_reading_device(m, publication.connection, &vtables.device)?
                    {
                        return return_device(&mut s, m, device, a.r8);
                    }
                    if kind & KEYBOARD != 0
                        && let Some(device) = s.retain_keyboard_device(m, &vtables.device)?
                    {
                        return return_device(&mut s, m, device, a.r8);
                    }
                    Ok(NOTIMPL)
                }
                17..=19 => {
                    if a.r8 == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, a.r8)?;
                    Ok(if a.rdx == 0 {
                        INVALID
                    } else {
                        DEVICE_NOT_FOUND
                    })
                }
                20 => Ok(0),
                21 => {
                    // InputSetFocusPolicy: accept any policy word (the
                    // reference model treats it as a no-op store).
                    s.focus = a.rdx as u32;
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
    // Device callbacks: deliver the enumeration event synchronously at
    // registration when a matching device is already published (the
    // measured title registers after its virtual pad is connected and
    // waits for this callback before polling readings). Enumeration
    // mode 1 (async in the reference model) is delivered synchronously
    // here as well; connect/disconnect transitions after registration
    // are not yet delivered.
    {
        let shared = Arc::clone(&shared);
        let host = Arc::clone(host);
        registry.attach_phoenix_callback(
            PRIVATE,
            "InputRegisterDeviceCallback",
            move |a, _teb, m, _scratch| {
                let mut s = shared.lock().expect("GameInput state");
                let (hr, delivery) = register_callback_inner(&mut s, &host, m, 9, a, &vtables)?;
                match delivery {
                    // Measured guest expectation (fault at the callback's
                    // first device dereference when device was passed in
                    // rdx): (token, context, device, timestamp,
                    // current, previous) — device in r8, statuses on the
                    // stack. Mirrors the reference emulator's delivery.
                    Some(d) => Ok(CallbackStart::Call {
                        task: Box::new(GameInputDeviceCallbackTask {
                            stack: [STATUS_CONNECTED_BOTH, 0],
                        }),
                        entry: d.callback,
                        args: [d.token, d.context, d.device, d.timestamp],
                    }),
                    None => Ok(CallbackStart::Return(hr)),
                }
            },
        );
    }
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
