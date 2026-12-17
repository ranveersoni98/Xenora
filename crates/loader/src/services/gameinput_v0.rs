// SPDX-License-Identifier: GPL-3.0-or-later
//! Public GameInput v0 interface and bounded gamepad readings.
//! See microsoftconnect/GameInput include/v0/GameInput.h.
use super::events::Waitable;
use super::threads::ThreadRequest;
use super::xinput::{XInputConnection, XInputHistoryError, XInputPublication};
use super::{ServicesState, XInputControllerState};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
/// XInput guide-button bit in a publication's raw buttons (the guide
/// has no v0 gamepad-button counterpart; it drives slot-10 guide
/// callbacks instead).
const GUIDE_BUTTON_BIT: u16 = 0x0400;
/// The keyboard stand-in's layout identifier (en-US KLID), reported
/// as the current layout by slot-11 layout callbacks. Xenora has no
/// host layout-change source, so this never changes after the
/// initial registration notification.
const KEYBOARD_LAYOUT: u32 = 0x0409_0409;

/// Whether pad input is echoed as synthetic keyboard state (the
/// stand-in keyboard device's readings and the user32 key-state
/// services, both derived by inverting the latest pad publication).
/// On by default: titles that poll the keyboard advance from pad
/// input. `XENORA_KEYBOARD_STANDIN=0` suppresses the echo and the
/// keyboard device's enumeration/layout/aggregate presentation, so
/// the guest sees a gamepad only — the Xbox-only presentation a
/// title keying its prompt icons off keyboard activity (Return
/// edges, keyboard connect/layout events) must not latch onto.
/// Shared with the user32 stand-in in `services_parts/registration.rs`.
pub(crate) fn keyboard_standin_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_KEYBOARD_STANDIN").map_or(true, |value| value != "0")
    })
}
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

/// One registered GameInput callback (slots 8-11). Delivery follows
/// the public v0 callback signatures (microsoftconnect/GameInput
/// `include/v0/GameInput.h`): device (slot 9), reading (slot 8),
/// guide (slot 10) and layout (slot 11) callbacks are all invoked
/// through the shared queued-delivery machinery on state changes
/// observed by transition collection.
struct CallbackReg {
    /// Registration slot: 8 = reading, 9 = device, 10 = guide button,
    /// 11 = keyboard layout.
    slot: u8,
    callback: u64,
    context: u64,
    stopped: bool,
    /// Specific-device filter from registration (`rdx`): 0 = any device.
    device: u64,
    /// Input-kind mask from registration (`r8`, slots 8-9; 0 for the
    /// guide/layout slots, whose registrations carry no kind mask).
    kind: u32,
    /// Desired-status mask from registration (`r9`, slot 9 only).
    status: u32,
    /// Slot-8 reading dedup: last publication ordinal delivered per
    /// slot (ordinals start at 1, so 0 = nothing delivered yet).
    last_reading_ordinal: [u64; 4],
    /// Slot-8 keyboard dedup: last keyboard snapshot sequence
    /// delivered (sequences start at 1).
    last_keyboard_seq: u64,
}

#[derive(Default)]
struct InputState {
    address: u64,
    refs: u32,
    next: u64,
    callbacks: BTreeMap<u64, CallbackReg>,
    /// Deliveries queued for lazy flush at the next GameInput service
    /// entry: async/sync-extra enumeration events and connect/disconnect
    /// transitions, in the order they were produced.
    pending: VecDeque<DeviceDelivery>,
    /// The fallback stand-in mode has been adopted at a hub hand-out
    /// (`GameInputCreate`, the slot-0 input QueryInterface, a slot-9
    /// registration, or a polling reading): whenever no real pad
    /// publication exists, a neutral fallback pad is kept published
    /// (unless slot 0 is host-driven; see
    /// `xinput_ensure_fallback_publication`).
    fallback_standin: bool,
    /// `ensure_fallback_standin`'s slow path has settled the stand-in
    /// lifecycle against the host snapshot transition collection
    /// last observed. While true, the per-poll publish check
    /// (`ensure_fallback_standin`, reached from every reading poll
    /// and hub hand-out) is a single bool test — no host lock, scan,
    /// clone, or allocation. Transition collection clears it
    /// whenever the observed publication set or a slot-0 source
    /// changes; the next publish check then re-settles once.
    standin_settled: bool,
    /// Connected-set snapshot from the last transition poll:
    /// key (slot 0..4; the fallback stand-in shares slot 0's key — one
    /// merged slot-0 device, see `FALLBACK_KEY`) -> device address.
    /// Updated only when a transition is materialized on a guest thread
    /// (device allocation needs guest memory).
    known_connected: BTreeMap<usize, u64>,
    /// Connected set last *observed* by transition collection:
    /// key -> source connection. Collection is memory-free, so the
    /// host poll thread can run it; materialization turns the queued
    /// transitions into device objects and deliveries on a guest
    /// thread. The keys here and in `known_connected` advance together
    /// except while a connect waits for materialization (or rolls back
    /// after an allocation failure, which removes the observed key so
    /// collection re-reports it).
    observed_connected: BTreeMap<usize, XInputConnection>,
    /// Observed connect/disconnect transitions awaiting
    /// materialization on a guest thread, in observation order.
    pending_transitions: VecDeque<ObservedTransition>,
    /// Last publication ordinal observed per slot by transition
    /// collection (0 = none/disconnected). An ordinal advance is a
    /// pad state change and queues a slot-8 reading notification.
    last_ordinal: [u64; 4],
    /// Latest undelivered reading publication per slot, coalesced:
    /// a newer state change replaces an undelivered one and marks
    /// an overrun, instead of queueing unboundedly while no guest
    /// thread materializes. Drained by materialization.
    pending_readings: [Option<XInputPublication>; 4],
    reading_overrun: [bool; 4],
    /// Latest undelivered keyboard snapshot (coalesced like
    /// `pending_readings`), queued by `keyboard_snapshot` when the
    /// derived key set changes.
    pending_keyboard: Option<KeyboardSnapshot>,
    keyboard_overrun: bool,
    /// Last guide-button state observed per slot.
    guide_pressed: [bool; 4],
    /// Undelivered guide press/release edges, in observation order
    /// (bounded at materialization: oldest dropped beyond the cap).
    pending_guide: VecDeque<GuideEvent>,
    /// Dynamic-trampoline VA of the private delivery-worker callback
    /// task (`GameInputDeliver`), recorded at registration; 0 until
    /// then (delivery stays on the entry-flush path).
    deliver_trampoline: u64,
    /// A delivery worker is claimed (spawned directly, or queued on
    /// the GDK process queue for the scheduler pump to spawn) and has
    /// not finished draining. Claims serialize workers: at most one
    /// drains GameInput deliveries at a time.
    delivery_worker_active: bool,
    /// Guest thread id of the directly spawned worker, when it could
    /// be tracked; `None` is also the state for workers spawned by
    /// the GDK pump (their finish clears the claim unconditionally).
    delivery_worker: Option<u32>,
    /// The 8 ms host poll thread for this state has been spawned.
    poll_thread_started: bool,
    /// Reading/device vtable trampolines recorded at registration,
    /// for the delivery worker's transition materialization.
    worker_vtables: Option<Vtables>,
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

    /// The device object for a publication's connection. Reuse is
    /// slot-scoped for slot 0 only: the merged slot-0 device (fallback
    /// stand-in and real pad are the *same* device — same address, same
    /// DeviceInfo id — across source swaps and generation changes), so
    /// a pad merging into an adopted stand-in never swaps the device a
    /// title latched onto, and reuse there refreshes the stored
    /// connection to the latest generation. Every other slot is
    /// generation-exact: a reconnected pad is a new device object, and
    /// the old slot's device stays a disconnected identity.
    fn retain_reading_device(
        &mut self,
        m: &mut GuestMemory,
        connection: XInputConnection,
        entries: &[u64; DEVICE_NAMES.len()],
    ) -> Result<Option<u64>, ExitReason> {
        if let Some((&address, device)) = self.devices.iter_mut().find(|(_, device)| {
            matches!(device.kind, DeviceKind::Gamepad(c) if c.slot() == connection.slot()
                && (c.slot() == 0 || c == connection))
        }) {
            if connection.slot() == 0 {
                device.kind = DeviceKind::Gamepad(connection);
            }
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
            // State change (only on this branch — unchanged polls
            // queue nothing): coalesce the latest snapshot for
            // slot-8 keyboard reading callbacks, marking an overrun
            // if an earlier snapshot is still undelivered.
            if self.pending_keyboard.is_some() {
                self.keyboard_overrun = true;
            }
            self.pending_keyboard = Some(
                self.keyboard_history
                    .back()
                    .expect("keyboard history")
                    .clone(),
            );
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
                // DeviceGetDeviceStatus: a connected device reports
                // Connected|InputEnabled (0x3), a disconnected one 0.
                // Verified against the reference emulator's device
                // status, which returns exactly those bits — it sets
                // no input-synchronized bit, and neither do we.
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
    if !keyboard_standin_enabled() {
        return Vec::new();
    }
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
    let held = |bit: u16, scan: u32, vk: u8, keys: &mut Vec<[u8; KEY_STATE_BYTES]>| {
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
                        drop_reading_object(&mut s, m, address)?;
                    }
                    Ok(u64::from(refs))
                }
                3 => Ok(u64::from(s.readings[&address].kind)),
                // SequenceNumber(kind): the reference model answers 0
                // when the reading's kind does not include the asked
                // kind (macbox gameinput sequence_number); Xenora
                // returned the sequence for every kind.
                4 => Ok({
                    let reading = &s.readings[&address];
                    if reading.kind & a.rdx as u32 != 0 {
                        reading.seq
                    } else {
                        0
                    }
                }),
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
    // An unknown device pointer is an invalid argument, not a
    // disconnect: the reference model answers E_INVALIDARG for a
    // device it never handed out (macbox gameinput current_reading),
    // while a known-but-disconnected device keeps DISCONNECTED below.
    let Ok(target) = device_filter(s, device) else {
        if gi_log() {
            static GI_READ_INVALID_N: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = GI_READ_INVALID_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 32 {
                eprintln!(
                    "[gameinput-log] GetCurrentReading INVALID unknown-device n={n} device={device:#x} filter={filter:#x}"
                );
            }
        }
        return Ok(INVALID);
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
    // The reference model polls from GameInputCreate on, so its
    // stand-in pad is connected whenever no real pad is — a title
    // that only polls GetCurrentReading (never registering a device
    // callback) still sees that pad and its scripted Enter=A press.
    // The stand-in is published synchronously at GameInputCreate /
    // the slot-0 QueryInterface hand-out (see
    // `publish_standin_on_hub_handout`); this allocation-free
    // refresh is the safety net for entries that bypass the
    // hand-out, for any-device and merged slot-0 queries. A
    // specific other slot stays generation-exact and reports
    // DISCONNECTED below.
    let adopt_standin = match target {
        DeviceTarget::Any => true,
        DeviceTarget::Gamepad(c) => c.slot() == 0,
        DeviceTarget::Keyboard => false,
    };
    if filter & GAMEPAD != 0 && adopt_standin {
        ensure_fallback_standin(s, host, m, entries);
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
        if gi_log() {
            static GI_READ_DISC_N: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = GI_READ_DISC_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 32 {
                eprintln!(
                    "[gameinput-log] GetCurrentReading DISCONNECTED n={n} device={device:#x} filter={filter:#x}"
                );
            }
        }
        return Ok(DISCONNECTED);
    }
    let Some(publication) = publication.filter(|_| filter & GAMEPAD != 0) else {
        if gi_log() {
            static GI_READ_NOTFOUND_N: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = GI_READ_NOTFOUND_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 32 {
                eprintln!(
                    "[gameinput-log] GetCurrentReading READING_NOT_FOUND n={n} device={device:#x} filter={filter:#x}"
                );
            }
        }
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
    if gi_log() && publication.gamepad.buttons != 0 {
        static GI_POLL_LOG_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = GI_POLL_LOG_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 64 {
            eprintln!(
                "[gameinput-log] GetCurrentReading ok n={n} device={device:#x} filter={filter:#x} buttons={:#x} ts={}",
                publication.gamepad.buttons, publication.timestamp
            );
        }
    }
    publish_reading(s, host, m, p, publication, entries)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceTarget {
    Any,
    Gamepad(XInputConnection),
    Keyboard,
}

/// Refresh a slot-0 device's stored connection from its slot's current
/// publication. Slot-0-scoped: only the merged slot-0 device crosses
/// generations (stand-in withdrawn and re-adopted around a real pad),
/// so only its stored connection is walked forward to the current
/// generation here. Other slots are per-connection devices — a
/// reconnect is a new device (see `retain_reading_device`) — and
/// refreshing a stale slot-N device onto the new pad's history would
/// wrongly hide its disconnect, so their stored connections stay
/// generation-exact and stale walks report DISCONNECTED.
/// GetCurrentReading is slot-based and needs no refresh.
fn refresh_device_connection(s: &mut InputState, host: &ServicesState, address: u64) {
    let Some(device) = s.devices.get_mut(&address) else {
        return;
    };
    let DeviceKind::Gamepad(connection) = device.kind else {
        return;
    };
    if connection.slot() != 0 {
        return;
    }
    if let Some(publication) = host.xinput_publication_slot(connection.slot()) {
        device.kind = DeviceKind::Gamepad(publication.connection);
    }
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
    // Copy the reference reading's fields out before the refresh below
    // (which needs `&mut s`): publication is Copy, kind/seq are scalars.
    let Some(reference_fields) = s
        .readings
        .get(&args.rdx)
        .map(|reading| (reading.kind, reading.seq, reading.publication))
    else {
        return Ok(INVALID);
    };
    let (reference_kind, reference_seq, reference_publication) = reference_fields;
    let filter = args.r8 as u32;
    if filter == 0 {
        return Ok(INVALID);
    }
    refresh_device_connection(s, host, args.r9);
    // Unknown device pointer: E_INVALIDARG, as in current_reading
    // (the reference model's relative() rejects a device other than
    // the reference's own with E_INVALIDARG as well).
    let Ok(target) = device_filter(s, args.r9) else {
        return Ok(INVALID);
    };
    // Keyboard reference: walk the bounded keyboard history by sequence.
    if reference_kind == KEYBOARD {
        if filter & KEYBOARD == 0 {
            return Ok(READING_NOT_FOUND);
        }
        let seq = reference_seq;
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
    let (connection, publication_ref) = match (target, &reference_publication) {
        (DeviceTarget::Gamepad(c), _) => (Some(c), reference_publication),
        (DeviceTarget::Any, _) => (None, reference_publication),
        (DeviceTarget::Keyboard, _) => return Ok(READING_NOT_FOUND),
    };
    let Some(publication_ref) = publication_ref else {
        return Ok(READING_NOT_FOUND);
    };
    match host.xinput_adjacent_publication(publication_ref, connection, next) {
        Err(XInputHistoryError::Disconnected) => Ok(DISCONNECTED),
        Err(XInputHistoryError::ReferenceTooOld) => Ok(REFERENCE_TOO_OLD),
        Ok(Some(publication)) if filter & GAMEPAD != 0 => {
            publish_reading(s, host, m, output, publication, entries)
        }
        Ok(_) => Ok(READING_NOT_FOUND),
    }
}

/// Remove a reading object, free its guest allocation, and release
/// its internal device reference.
fn drop_reading_object(
    s: &mut InputState,
    m: &mut GuestMemory,
    address: u64,
) -> Result<(), ExitReason> {
    let Some(reading) = s.readings.remove(&address) else {
        return Ok(());
    };
    m.release_heap_allocation(PROCESS_HEAP, address);
    s.release_device(m, reading.device, false)?;
    Ok(())
}

/// The existing device object for a connection, if materialized
/// (same slot-scoped reuse predicate as `retain_reading_device`).
fn device_for_connection(s: &InputState, connection: XInputConnection) -> Option<u64> {
    s.devices
        .iter()
        .find(|(_, device)| {
            matches!(device.kind, DeviceKind::Gamepad(c) if c.slot() == connection.slot()
                && (c.slot() == 0 || c == connection))
        })
        .map(|(&address, _)| address)
}

/// Allocate a guest reading object (one guest reference) for a
/// gamepad publication, retaining its merged device. Shared by the
/// polling hand-outs and slot-8 reading-callback materialization.
fn create_gamepad_reading(
    s: &mut InputState,
    m: &mut GuestMemory,
    publication: XInputPublication,
    entries: &Vtables,
) -> Result<Option<u64>, ExitReason> {
    if s.readings.len() >= MAX_LIVE_READINGS {
        return Ok(None);
    }
    let Some(device) = s.retain_reading_device(m, publication.connection, &entries.device)? else {
        return Ok(None);
    };
    let address = match allocate_object(m, &entries.reading) {
        Ok(Some(address)) => address,
        Ok(None) => {
            s.release_device(m, device, false)?;
            return Ok(None);
        }
        Err(error) => {
            s.release_device(m, device, false)?;
            return Err(error);
        }
    };
    s.readings.insert(
        address,
        Reading {
            refs: 1,
            publication: Some(publication),
            device,
            kind: GAMEPAD,
            keys: Vec::new(),
            seq: publication.ordinal,
            timestamp: publication.timestamp,
        },
    );
    Ok(Some(address))
}

/// Allocate a guest reading object (one guest reference) for a
/// keyboard snapshot, retaining the keyboard device.
fn create_keyboard_reading(
    s: &mut InputState,
    m: &mut GuestMemory,
    snapshot: KeyboardSnapshot,
    entries: &Vtables,
) -> Result<Option<u64>, ExitReason> {
    if s.readings.len() >= MAX_LIVE_READINGS {
        return Ok(None);
    }
    let Some(device) = s.retain_keyboard_device(m, &entries.device)? else {
        return Ok(None);
    };
    let address = match allocate_object(m, &entries.reading) {
        Ok(Some(address)) => address,
        Ok(None) => {
            s.release_device(m, device, false)?;
            return Ok(None);
        }
        Err(error) => {
            s.release_device(m, device, false)?;
            return Err(error);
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
    Ok(Some(address))
}

fn publish_reading(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    p: u64,
    publication: XInputPublication,
    entries: &Vtables,
) -> Result<u64, ExitReason> {
    let Some(address) = create_gamepad_reading(s, m, publication, entries)? else {
        return Ok(OOM);
    };
    if let Err(error) = m.write_u64(p, address) {
        drop_reading_object(s, m, address)?;
        return Err(fault(error));
    }
    // The reading object now belongs to the guest: acknowledge this
    // publication on its slot. This is the single hand-out path for
    // GetCurrentReading and the next/previous/temporal walks, so all
    // of them record the read here, after the guest-visible write
    // succeeded; the early OOM/allocation-failure returns above do
    // not. The ack is monotonic (see `ServicesState::last_read_ordinal`):
    // a walk back to an older reading does not un-acknowledge the
    // newest publication the guest has already read.
    host.xinput_mark_read(publication.connection.slot(), publication.ordinal);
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
    let Some(address) = create_keyboard_reading(s, m, snapshot, entries)? else {
        return Ok(OOM);
    };
    if let Err(error) = m.write_u64(p, address) {
        drop_reading_object(s, m, address)?;
        return Err(fault(error));
    }
    Ok(0)
}

/// Which v0 callback a queued delivery invokes (registration slots
/// 8-11). Argument mapping follows the public header signatures;
/// see `delivery_args`/`delivery_stack`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryKind {
    Reading,
    Device,
    Guide,
    Layout,
}

/// A callback delivery computed at registration or by a
/// connect/disconnect/state-change poll. Field semantics per kind:
/// - Device: args (token, context, device, timestamp), stack
///   (current status, previous status); the measured guest
///   dereferences the device argument in r8.
/// - Reading: args (token, context, reading, hasOverrun) —
///   `device` carries the reading object, `current` the overrun
///   flag; no stack arguments.
/// - Guide: args (token, context, device, timestamp), stack
///   (`current` = pressed flag).
/// - Layout: args (token, context, device, timestamp), stack
///   (current layout, previous layout).
struct DeviceDelivery {
    kind: DeliveryKind,
    callback: u64,
    token: u64,
    context: u64,
    device: u64,
    timestamp: u64,
    current: u64,
    previous: u64,
}

/// Register arguments for a delivery's guest call.
fn delivery_args(delivery: &DeviceDelivery) -> [u64; 4] {
    match delivery.kind {
        DeliveryKind::Reading => [
            delivery.token,
            delivery.context,
            delivery.device,
            delivery.current,
        ],
        _ => [
            delivery.token,
            delivery.context,
            delivery.device,
            delivery.timestamp,
        ],
    }
}

/// Stack arguments (5th onwards) for a delivery's guest call.
fn delivery_stack(delivery: &DeviceDelivery) -> [u64; 2] {
    match delivery.kind {
        DeliveryKind::Reading => [0, 0],
        _ => [delivery.current, delivery.previous],
    }
}

const STATUS_CONNECTED_BOTH: u64 = 0x3;
/// Snapshot key for the fallback stand-in pad: slot 0 itself. The
/// stand-in and a real slot-0 pad are one merged, always-present slot-0
/// device (the device object is retained by slot above), so they share
/// a transition key. A source swap between them — stand-in adopted
/// first, then a host pad merges in, or the pad leaves and the stand-in
/// returns — therefore produces no connect/disconnect diff for the
/// device the guest latched onto, instead of a disconnect delivered
/// for the very device just connected. A real pad in a *different*
/// slot still supersedes the stand-in (slot 0's key diffs out
/// normally, a different device), and a pad-first run never adopts
/// the stand-in while that pad is present.
const FALLBACK_KEY: usize = 0;

/// How a slot-9 registration's enumeration mode is delivered, matching
/// the reference emulator: 0 = none, 1 = async (queued for the
/// poll-driven delivery worker), any other nonzero value =
/// synchronous on the registering thread (all found events inline
/// before the registration returns, chained through the flush
/// task's queue — one `CallbackStep::Call` per event).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnumerationMode {
    None,
    Async,
    Sync,
}

fn enumeration_mode(mode: u32) -> EnumerationMode {
    match mode {
        0 => EnumerationMode::None,
        1 => EnumerationMode::Async,
        _ => EnumerationMode::Sync,
    }
}

/// `(current, previous)` status pair for a connect/disconnect event.
fn transition_status(connected: bool) -> (u64, u64) {
    if connected {
        (STATUS_CONNECTED_BOTH, 0)
    } else {
        (0, STATUS_CONNECTED_BOTH)
    }
}

/// Ordered connect/disconnect diff between the last observed connected
/// key set and the current one: `(key, connected)` ascending by key.
fn transition_diff(known: &BTreeSet<usize>, current: &BTreeSet<usize>) -> Vec<(usize, bool)> {
    known
        .union(current)
        .copied()
        .filter(|key| known.contains(key) != current.contains(key))
        .map(|key| (key, current.contains(&key)))
        .collect()
}

/// Capped `[xuserdev]` device-note trace, gated by the same
/// `XENORA_XUSERDEV_LOG=1` discriminator as the private-API slot
/// traces (the `_LOG` name survives the wr* watch scripts' `*_TRACE*`
/// strip that silences `XENORA_GAMEINPUT_TRACE`). A nonzero delivery
/// count means a user was already signed in when the device was
/// noted; zero means the note was recorded for the later sign-in
/// trigger (or there are no live registrations).
const XUSERDEV_NOTE_MAX_LINES: usize = 16;
static XUSERDEV_NOTE_LINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn device_note_trace_line(device_id: &[u8; 32], deliveries: usize) -> String {
    let lo = u64::from_le_bytes(device_id[..8].try_into().unwrap_or([0; 8]));
    format!(
        "[xuserdev] phase=device-note source=gameinput device_id_lo={lo:#018x} deliveries={deliveries}"
    )
}

fn trace_device_note(device_id: [u8; 32], deliveries: usize) {
    if std::env::var_os("XENORA_XUSERDEV_LOG").is_some_and(|v| v == "1")
        && XUSERDEV_NOTE_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            < XUSERDEV_NOTE_MAX_LINES
    {
        eprintln!("{}", device_note_trace_line(&device_id, deliveries));
    }
}

/// Note a gamepad device with the user services: the device becomes the
/// signed-in user's device, which live `XUserRegisterForDeviceAssociationChanged`
/// registrations hear on their queues (titles mark the controller connected
/// from that callback, not from device arrival alone).
fn note_gamepad_association(host: &ServicesState, m: &mut GuestMemory, device_id: [u8; 32]) {
    let deliveries = {
        let mut users = host.xusers.lock().expect("XUser state");
        users.note_gamepad_device(device_id)
    };
    trace_device_note(device_id, deliveries.len());
    super::xuser::submit_association_deliveries(host, m, deliveries);
}

/// One observed connect/disconnect awaiting materialization on a
/// guest thread. `connection` is the source publication connection
/// for a connect (device allocation happens at materialization);
/// disconnects resolve their device from `known_connected`, which
/// sequential materialization guarantees is populated by any earlier
/// queued connect for the same key.
#[derive(Clone, Copy)]
struct ObservedTransition {
    key: usize,
    connected: bool,
    connection: Option<XInputConnection>,
}

/// One observed guide-button edge awaiting materialization on a
/// guest thread (slot-10 callback delivery).
#[derive(Clone, Copy)]
struct GuideEvent {
    connection: XInputConnection,
    pressed: bool,
    timestamp: u64,
}

/// Memory-free half of a transition poll: maintain the fallback
/// stand-in lifecycle, diff the currently published connected set
/// against the last observed snapshot, and queue the changes for
/// materialization. Everything here touches only host-side
/// publication state, so the 8 ms host poll thread can run it
/// without guest memory; returns how many transitions were queued.
fn collect_transitions(s: &mut InputState, host: &ServicesState) -> usize {
    // Fixed-size per-slot snapshot (the controller table has four
    // slots): the steady-state path below allocates nothing, so the
    // 8 ms host poll and every phoenix entry poll stay allocation-free
    // until a transition actually diffs.
    const SLOTS: usize = 4;
    let mut publications: [Option<XInputPublication>; SLOTS] = [None; SLOTS];
    for (slot, publication) in publications.iter_mut().enumerate() {
        *publication = host.xinput_publication_slot(slot);
    }
    if s.fallback_standin {
        if publications.iter().flatten().any(|p| !p.fallback) {
            // A real pad supersedes the stand-in: withdraw it so the
            // diff below reports its disconnect. When the real pad is
            // in slot 0 it has already replaced the stand-in's slot-0
            // publication (same key, no diff — the merged device just
            // changes source); only a pad in another slot leaves a
            // fallback entry here to withdraw, and that disconnect is
            // for the distinct slot-0 device.
            if publications.iter().flatten().any(|p| p.fallback) {
                host.xinput_clear_fallback_publication();
                for publication in &mut publications {
                    if publication.is_some_and(|p| p.fallback) {
                        *publication = None;
                    }
                }
                s.standin_settled = false;
            }
        } else if publications.iter().all(|p| p.is_none()) {
            // The last real pad disconnected (or the stand-in was
            // host-cleared): bring the stand-in back if slot 0 is not
            // host-driven, mirroring "fallback iff no pad". Slot 0's
            // key is unchanged, so when the departing pad was slot 0's
            // own merged device this is a silent source swap back to
            // the stand-in, not a disconnect+connect pair.
            if host.xinput_ensure_fallback_publication().is_some() {
                publications[0] = host.xinput_publication_slot(0);
                s.standin_settled = false;
            }
        }
    }
    // Reading/guide observation (host-side, memory-free): an
    // ordinal advance per slot is a pad state change; coalesce it
    // into the per-slot pending reading (marking an overrun when an
    // earlier reading is still undelivered) and queue guide edges.
    // Runs on the snapshot already taken above — no extra probes,
    // and steady polls (same ordinal, same guide bit) queue nothing.
    for (slot, publication) in publications.iter().enumerate() {
        match publication {
            Some(p) => {
                if p.ordinal != s.last_ordinal[slot] {
                    if s.pending_readings[slot].is_some() {
                        s.reading_overrun[slot] = true;
                    }
                    s.pending_readings[slot] = Some(*p);
                    s.last_ordinal[slot] = p.ordinal;
                }
                let pressed = p.gamepad.buttons & GUIDE_BUTTON_BIT != 0;
                if pressed != s.guide_pressed[slot] {
                    s.guide_pressed[slot] = pressed;
                    if s.pending_guide.len() >= 32 {
                        s.pending_guide.pop_front();
                    }
                    s.pending_guide.push_back(GuideEvent {
                        connection: p.connection,
                        pressed,
                        timestamp: p.timestamp,
                    });
                }
            }
            None => {
                s.last_ordinal[slot] = 0;
                s.guide_pressed[slot] = false;
                s.pending_readings[slot] = None;
                s.reading_overrun[slot] = false;
            }
        }
    }
    // Current connected set as `(key, connection)` in ascending key
    // order (key == slot: the fallback stand-in is the slot-0
    // publication, keyed by FALLBACK_KEY == 0).
    let mut current: [(usize, Option<XInputConnection>); SLOTS] = [(0, None); SLOTS];
    let mut current_len = 0usize;
    for (slot, publication) in publications.iter().enumerate() {
        if let Some(p) = publication {
            let key = if p.fallback { FALLBACK_KEY } else { slot };
            current[current_len] = (key, Some(p.connection));
            current_len += 1;
        }
    }
    // Steady state: the observed key set already matches. Refresh the
    // observed connections in place (a merged slot-0 source swap
    // advances the generation without a key change, so no transition
    // is due) and queue nothing.
    let keys_match = s.observed_connected.len() == current_len
        && s.observed_connected.keys().all(|key| {
            current[..current_len]
                .iter()
                .any(|&(current_key, _)| current_key == *key)
        });
    if keys_match {
        for &(key, connection) in &current[..current_len] {
            if let Some(connection) = connection {
                // The key already exists by construction: in-place
                // value update, no allocation. A changed source
                // connection (merged slot-0 swap) unsettles the
                // stand-in lifecycle for the next publish check.
                if s.observed_connected.insert(key, connection) != Some(connection) {
                    s.standin_settled = false;
                }
            }
        }
        return 0;
    }
    let current_keys: BTreeSet<usize> =
        current[..current_len].iter().map(|&(key, _)| key).collect();
    let observed_keys: BTreeSet<usize> = s.observed_connected.keys().copied().collect();
    let changes = transition_diff(&observed_keys, &current_keys);
    s.observed_connected = current[..current_len]
        .iter()
        .filter_map(|&(key, connection)| connection.map(|c| (key, c)))
        .collect();
    s.standin_settled = false;
    let queued = changes.len();
    for (key, connected) in changes {
        let connection = if connected {
            current[..current_len]
                .iter()
                .find(|&&(k, _)| k == key)
                .and_then(|&(_, c)| c)
        } else {
            None
        };
        s.pending_transitions.push_back(ObservedTransition {
            key,
            connected,
            connection,
        });
    }
    queued
}

/// Guest-thread half of a transition poll: turn every queued
/// observed transition into a device object (connects), the
/// known-connected snapshot, the XUser association note, and one
/// queued delivery per live slot-9 registration whose
/// kind/device/status filters match, in observation order.
/// Background bookkeeping: a device allocation failure drops that
/// connect and rolls its observed key back so the next collection
/// re-reports it, instead of failing an unrelated service call.
fn materialize_transitions(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    vtables: &Vtables,
) -> usize {
    let now = host.clock.performance_count() / 10;
    let mut queued = 0;
    while let Some(transition) = s.pending_transitions.pop_front() {
        let ObservedTransition {
            key,
            connected,
            connection,
        } = transition;
        let device = if connected {
            let Some(connection) = connection else {
                s.observed_connected.remove(&key);
                continue;
            };
            match s.retain_reading_device(m, connection, &vtables.device) {
                Ok(Some(address)) => address,
                _ => {
                    s.observed_connected.remove(&key);
                    continue;
                }
            }
        } else {
            let Some(&address) = s.known_connected.get(&key) else {
                continue;
            };
            address
        };
        if connected {
            s.known_connected.insert(key, device);
            if let Some(device_id) = s.devices.get(&device).map(|dev| dev.id) {
                note_gamepad_association(host, m, device_id);
            }
        } else {
            s.known_connected.remove(&key);
        }
        // Kind filter: these transitions are gamepad
        // connect/disconnects, so they go only to registrations
        // whose input-kind mask admits GAMEPAD. Keyboard has no
        // connect/disconnect transitions in this model (the
        // stand-in device is always connected; a keyboard-kind
        // registration hears about it from the enumeration delivery
        // at registration, which is computed separately above), and
        // there is no mouse device or mouse samples at all — the
        // reference model likewise reports mouse devices only when
        // mouse samples exist, so no mouse events are fabricated.
        let targets: Vec<(u64, u64, u64)> = s
            .callbacks
            .iter()
            .filter(|(_, reg)| {
                reg.slot == 9
                    && !reg.stopped
                    && reg.status & 0x3 != 0
                    && reg.kind & GAMEPAD != 0
                    && (reg.device == 0 || reg.device == device)
            })
            .map(|(&token, reg)| (token, reg.context, reg.callback))
            .collect();
        if targets.is_empty() {
            if gi_log() {
                eprintln!(
                    "[gameinput-log] materialize key={key} connected={connected} device={device:#x} targets=0 callbacks={} (connect consumed silently)",
                    s.callbacks.len()
                );
            }
            continue;
        }
        if let Some(dev) = s.devices.get_mut(&device) {
            dev.guest_refs = dev.guest_refs.saturating_add(targets.len() as u32);
        }
        let (current_status, previous_status) = transition_status(connected);
        for (token, context, callback) in targets {
            if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                eprintln!(
                    "[gameinput-trace] DeviceCallback transition key={key} connected={connected} token={token} device={device:#x}"
                );
            }
            s.pending.push_back(DeviceDelivery {
                kind: DeliveryKind::Device,
                callback,
                token,
                context,
                device,
                timestamp: now,
                current: current_status,
                previous: previous_status,
            });
            queued += 1;
        }
    }
    // Slot-8 reading notifications: materialize the coalesced latest
    // publication per slot into one reading object, delivered to
    // each live reading registration whose kind/device filters match
    // and that has not seen this ordinal. No reading is allocated
    // unless a registration matches, so polling-only titles pay
    // nothing beyond the host-side ordinal compare in collection.
    for slot in 0..4 {
        let Some(publication) = s.pending_readings[slot].take() else {
            continue;
        };
        let overrun = std::mem::replace(&mut s.reading_overrun[slot], false);
        let Some(device) = device_for_connection(s, publication.connection).or_else(|| {
            s.retain_reading_device(m, publication.connection, &vtables.device)
                .ok()
                .flatten()
        }) else {
            continue;
        };
        let targets: Vec<(u64, u64, u64)> = s
            .callbacks
            .iter()
            .filter(|(_, reg)| {
                reg.slot == 8
                    && !reg.stopped
                    && reg.kind & GAMEPAD != 0
                    && (reg.device == 0 || reg.device == device)
                    && reg.last_reading_ordinal[slot] != publication.ordinal
            })
            .map(|(&token, reg)| (token, reg.context, reg.callback))
            .collect();
        if targets.is_empty() {
            continue;
        }
        let Ok(Some(reading)) = create_gamepad_reading(s, m, publication, vtables) else {
            continue;
        };
        // Creation made the first delivery's guest reference; add
        // one per extra target.
        if targets.len() > 1
            && let Some(reading_refs) = s.readings.get_mut(&reading)
        {
            reading_refs.refs = reading_refs.refs.saturating_add((targets.len() - 1) as u32);
        }
        for (token, context, callback) in targets {
            if let Some(reg) = s.callbacks.get_mut(&token) {
                reg.last_reading_ordinal[slot] = publication.ordinal;
            }
            s.pending.push_back(DeviceDelivery {
                kind: DeliveryKind::Reading,
                callback,
                token,
                context,
                device: reading,
                timestamp: publication.timestamp,
                current: u64::from(overrun),
                previous: 0,
            });
            queued += 1;
        }
        host.xinput_mark_read(slot, publication.ordinal);
    }
    // Slot-8 keyboard reading notifications, same coalescing and
    // dedup discipline over keyboard snapshot sequences.
    if let Some(snapshot) = s.pending_keyboard.take() {
        let overrun = std::mem::replace(&mut s.keyboard_overrun, false);
        let (seq, timestamp) = (snapshot.seq, snapshot.timestamp);
        let keyboard_device = s
            .devices
            .iter()
            .find(|(_, device)| device.kind == DeviceKind::Keyboard)
            .map(|(&address, _)| address);
        let targets: Vec<(u64, u64, u64)> = s
            .callbacks
            .iter()
            .filter(|(_, reg)| {
                reg.slot == 8
                    && !reg.stopped
                    && reg.kind & KEYBOARD != 0
                    && (reg.device == 0 || Some(reg.device) == keyboard_device)
                    && reg.last_keyboard_seq != seq
            })
            .map(|(&token, reg)| (token, reg.context, reg.callback))
            .collect();
        if !targets.is_empty()
            && let Ok(Some(reading)) = create_keyboard_reading(s, m, snapshot, vtables)
        {
            if targets.len() > 1
                && let Some(reading_refs) = s.readings.get_mut(&reading)
            {
                reading_refs.refs = reading_refs.refs.saturating_add((targets.len() - 1) as u32);
            }
            for (token, context, callback) in targets {
                if let Some(reg) = s.callbacks.get_mut(&token) {
                    reg.last_keyboard_seq = seq;
                }
                s.pending.push_back(DeviceDelivery {
                    kind: DeliveryKind::Reading,
                    callback,
                    token,
                    context,
                    device: reading,
                    timestamp,
                    current: u64::from(overrun),
                    previous: 0,
                });
                queued += 1;
            }
        }
    }
    // Slot-10 guide-button edges observed by collection.
    while let Some(event) = s.pending_guide.pop_front() {
        let Some(device) = device_for_connection(s, event.connection).or_else(|| {
            s.retain_reading_device(m, event.connection, &vtables.device)
                .ok()
                .flatten()
        }) else {
            continue;
        };
        let targets: Vec<(u64, u64, u64)> = s
            .callbacks
            .iter()
            .filter(|(_, reg)| {
                reg.slot == 10 && !reg.stopped && (reg.device == 0 || reg.device == device)
            })
            .map(|(&token, reg)| (token, reg.context, reg.callback))
            .collect();
        if targets.is_empty() {
            continue;
        }
        if let Some(dev) = s.devices.get_mut(&device) {
            dev.guest_refs = dev.guest_refs.saturating_add(targets.len() as u32);
        }
        for (token, context, callback) in targets {
            s.pending.push_back(DeviceDelivery {
                kind: DeliveryKind::Guide,
                callback,
                token,
                context,
                device,
                timestamp: event.timestamp,
                current: u64::from(event.pressed),
                previous: 0,
            });
            queued += 1;
        }
    }
    queued
}

/// Poll transition bookkeeping at a GameInput service entry (or on
/// the delivery worker): collect observed changes, then materialize
/// them into queued deliveries.
fn poll_transitions(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    vtables: &Vtables,
) {
    collect_transitions(s, host);
    materialize_transitions(s, host, m, vtables);
}

/// Strip-surviving GameInput diagnostic gate (`_LOG`, not `_TRACE`, so
/// the watch-script `*_TRACE*` unset does not remove it). Capped lines
/// under this gate distinguish silent slot-0 materialization from a
/// guest that never polls (picker diagnosis).
fn gi_log() -> bool {
    std::env::var_os("XENORA_GAMEINPUT_LOG").is_some_and(|v| v == "1")
}

/// Adopt (first hub hand-out, see `publish_standin_on_hub_handout`)
/// or refresh the fallback stand-in: when no real pad publication
/// exists, publish the neutral slot-0 stand-in unless slot 0 is
/// host-driven, and record it in the known-connected snapshot
/// without a transition event (the registration's enumeration
/// delivery, when requested, is what reports it). When a real pad is
/// present, withdraw any stand-in publication instead.
fn ensure_fallback_standin(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    vtables: &Vtables,
) {
    s.fallback_standin = true;
    // Steady-state fast path — what every poll after the first
    // settle runs: one bool test, no host lock, scan, clone, or
    // allocation. Transition collection (host poll thread and every
    // phoenix entry) owns change detection and clears
    // `standin_settled` when the observed publication set or a
    // slot-0 source changes, so host-state changes re-enter this
    // slow path exactly once per change, never per poll.
    if s.standin_settled {
        return;
    }
    let publications = host.xinput_publications();
    if publications.iter().any(|p| !p.fallback) {
        if gi_log() {
            static GI_STANDIN_REAL_N: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = GI_STANDIN_REAL_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 16 {
                eprintln!(
                    "[gameinput-log] ensure_fallback_standin real-pad-return n={n} publications={} known0={}",
                    publications.len(),
                    s.known_connected.contains_key(&FALLBACK_KEY)
                );
            }
        }
        if publications.iter().any(|p| p.fallback) {
            // Withdraw the stand-in publication, but leave its
            // known/observed keys in place: the next transition poll's
            // diff is what reports the slot-0 disconnect (this branch
            // is only reachable with the real pad in another slot; a
            // slot-0 pad shares the key and must not diff at all).
            // Erasing the keys here would swallow that disconnect and
            // leave a latched slot-0 device silently dead.
            host.xinput_clear_fallback_publication();
        }
        s.standin_settled = true;
        return;
    }
    if !publications.iter().any(|p| p.fallback)
        && host.xinput_ensure_fallback_publication().is_none()
    {
        if gi_log() {
            eprintln!("[gameinput-log] ensure_fallback_standin ensure-none-return");
        }
        s.standin_settled = true;
        return;
    }
    if s.known_connected.contains_key(&FALLBACK_KEY) {
        if gi_log() {
            static GI_STANDIN_KNOWN_N: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = GI_STANDIN_KNOWN_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 16 {
                eprintln!("[gameinput-log] ensure_fallback_standin known-hit-return n={n}");
            }
        }
        s.standin_settled = true;
        return;
    }
    if let Some(publication) = host.xinput_publication_slot(0)
        && let Ok(Some(device)) =
            s.retain_reading_device(m, publication.connection, &vtables.device)
    {
        s.known_connected.insert(FALLBACK_KEY, device);
        // Adopted without a transition: record it as already observed
        // too, so collection does not queue a spurious connect for it.
        s.observed_connected
            .insert(FALLBACK_KEY, publication.connection);
        // The stand-in is adopted without a poll transition, so note it
        // with the user services here as a connect would.
        if let Some(device_id) = s.devices.get(&device).map(|dev| dev.id) {
            if gi_log() {
                eprintln!(
                    "[gameinput-log] ensure_fallback_standin adopted device={device:#x} id={:?}",
                    device_id
                );
            }
            note_gamepad_association(host, m, device_id);
        }
    }
    // Settled even when device materialization failed above:
    // transition collection will observe the missing known key,
    // clear the flag, and retry through its own transition path.
    s.standin_settled = true;
}

/// Synchronously publish the connected stand-in at a hub hand-out:
/// `GameInputCreate` and the slot-0 input `QueryInterface`. The
/// title therefore sees a connected pad from its first poll, like
/// the reference hub whose poll thread runs from creation, instead
/// of only after a slot-9 registration or a polling reading adopts
/// it lazily (those call sites remain as allocation-free refreshes).
/// Best-effort background bookkeeping on the calling guest thread:
/// it never fails the hand-out, the merged slot-0 device identity
/// is unchanged, and steady-state calls are the allocation-free
/// fast path in `ensure_fallback_standin`.
fn publish_standin_on_hub_handout(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    vtables: &Vtables,
) {
    ensure_fallback_standin(s, host, m, vtables);
}

/// Pop the next queued delivery whose registration is still live
/// (present and not stopped), dropping deliveries for registrations
/// that were stopped/unregistered since they were queued.
fn next_live_delivery(
    s: &InputState,
    queue: &mut VecDeque<DeviceDelivery>,
) -> Option<DeviceDelivery> {
    while let Some(delivery) = queue.pop_front() {
        if s.callbacks
            .get(&delivery.token)
            .is_some_and(|reg| !reg.stopped)
        {
            return Some(delivery);
        }
    }
    None
}

/// Host poll cadence, matching the reference model's 8 ms poll
/// thread: asynchronous enumeration and connect/disconnect
/// transitions are observed and queued on this cadence regardless of
/// whether the guest makes further GameInput calls.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

/// Lock the GameInput state, recovering from poisoning: the host
/// poll thread must not die (or skip scheduling a delivery worker)
/// because a guest thread panicked while holding the lock.
fn lock_input(shared: &Arc<Mutex<InputState>>) -> std::sync::MutexGuard<'_, InputState> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Claim the single delivery-worker slot. Returns false when a
/// worker is already claimed (spawned or queued); the claimant is
/// responsible for releasing it on scheduling failure, and the
/// worker itself releases it when it finishes draining.
fn claim_delivery_worker(s: &mut InputState) -> bool {
    if s.delivery_worker_active {
        return false;
    }
    s.delivery_worker_active = true;
    true
}

fn release_delivery_worker(s: &mut InputState) {
    s.delivery_worker_active = false;
    s.delivery_worker = None;
}

/// Queue the private delivery-worker trampoline on the process
/// GDK queue's completion port. The scheduler pumps that queue on
/// every turn (`pump_serialized_callback` in `scheduler.rs`) and
/// spawns a guest pool worker at the entry, which is how the host
/// poll thread — which owns no guest memory and therefore cannot
/// create a guest thread itself — gets a worker started. The
/// process queue's ports are thread-pool mode, so the pump picks
/// the item up without any guest dispatch. Mirrors the XUser
/// association-delivery submission in `xuser.rs`.
fn schedule_delivery_worker_on_gdk(host: &ServicesState, trampoline: u64) -> bool {
    let mut queues = host.gdk_queues.lock().expect("GDK queue handle table");
    let queue = queues.ensure_process_queue();
    if queue == 0 {
        return false;
    }
    queues.schedule_association(queue, trampoline, 0, 0).is_ok()
}

/// One host poll tick: collect observed transitions (memory-free),
/// and when deliveries or unmaterialized transitions are waiting
/// and no delivery worker is claimed, claim one and either queue it
/// on the GDK process queue (scheduler-attached runs) or leave the
/// work queued for the next GameInput-entry flush (direct dispatch
/// without a scheduler). Signals the scheduler hooks either way so
/// blocked waiters are retried promptly. Returns whether work was
/// found. This is also the scheduler-turn pump entry point: the
/// scheduler has no generic pump registry (its turn pumps are
/// hardcoded calls), so nothing in `scheduler.rs` calls this today;
/// the spawn-once host poll thread below drives it instead, and a
/// future scheduler hook can call it directly per turn.
pub(crate) fn poll_tick(shared: &Arc<Mutex<InputState>>, host: &ServicesState) -> bool {
    let (work, claim) = {
        let mut s = lock_input(shared);
        let queued = collect_transitions(&mut s, host);
        let work = queued > 0 || !s.pending_transitions.is_empty() || !s.pending.is_empty();
        let claim = work
            && host.hooks.is_attached()
            && s.deliver_trampoline != 0
            && claim_delivery_worker(&mut s);
        (work, claim.then_some(s.deliver_trampoline))
    };
    if let Some(trampoline) = claim
        && !schedule_delivery_worker_on_gdk(host, trampoline)
    {
        release_delivery_worker(&mut lock_input(shared));
    }
    if work {
        host.hooks.signal();
        host.hooks.bump_wake_generation();
    }
    work
}

/// Spawn the 8 ms host poll thread once per InputState (at the
/// first slot-9 registration). The thread holds only weak
/// references, so it exits when the registry owning this state is
/// dropped. It never touches guest memory and never invokes guest
/// callbacks: it only collects transitions into the pending queue
/// and signals/hooks the scheduler (see [`poll_tick`]).
fn ensure_poll_thread(shared: &Arc<Mutex<InputState>>, host: &Arc<ServicesState>) {
    {
        let mut s = lock_input(shared);
        if s.poll_thread_started {
            return;
        }
        s.poll_thread_started = true;
    }
    let weak_state = Arc::downgrade(shared);
    let weak_host = Arc::downgrade(host);
    let spawned = std::thread::Builder::new()
        .name("xenora-gameinput-poll".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(POLL_INTERVAL);
                let (Some(state), Some(host)) = (weak_state.upgrade(), weak_host.upgrade()) else {
                    break;
                };
                poll_tick(&state, &host);
            }
        });
    if spawned.is_err() {
        lock_input(shared).poll_thread_started = false;
    }
}

/// Spawn a one-shot guest delivery worker at the private
/// trampoline when queued deliveries or unmaterialized transitions
/// are waiting and no worker is claimed. Best-effort background
/// bookkeeping: every failure leaves the claim released and the
/// work queued for the next GameInput-entry flush, never failing
/// the guest service call that happened to trigger this. The
/// InputState lock is dropped across `create_thread`.
fn spawn_delivery_worker(
    shared: &Arc<Mutex<InputState>>,
    host: &Arc<ServicesState>,
    m: &mut GuestMemory,
) {
    let trampoline = {
        let mut s = lock_input(shared);
        let waiting = !s.pending.is_empty() || !s.pending_transitions.is_empty();
        (waiting
            && host.hooks.is_attached()
            && s.deliver_trampoline != 0
            && claim_delivery_worker(&mut s))
        .then_some(s.deliver_trampoline)
    };
    let Some(trampoline) = trampoline else {
        return;
    };
    let request = ThreadRequest {
        stack: 0,
        start: trampoline,
        parameter: 0,
        suspended: false,
        reservation: false,
        id_output: 0,
    };
    let worker = host
        .create_thread(0, m, &request)
        .ok()
        .filter(|&handle| handle != 0)
        .and_then(|handle| {
            let tracked = host.thread_handle(0, handle).ok().and_then(|(object, _)| {
                let id = match *object.lock().expect("guest thread object") {
                    Waitable::Thread { id, .. } => Some(id),
                    _ => None,
                };
                id.map(|id| (object, id))
            });
            let _ = host.close_thread_waitable(handle);
            tracked
        });
    let mut s = lock_input(shared);
    match worker {
        // Record the id only while the claim is still held: a
        // worker that already finished cleared the claim itself.
        Some((_, id)) if s.delivery_worker_active => s.delivery_worker = Some(id),
        _ => release_delivery_worker(&mut s),
    }
}

/// One-shot guest-thread delivery worker: the same drain loop as
/// `GameInputFlushTask`, but with no following service call — it
/// materializes collected transitions, delivers every live queued
/// callback in order, then releases the claim and exits. The state
/// lock is never held across a guest call (callbacks re-enter
/// GameInput), and each delivery is re-checked against live
/// registrations via `next_live_delivery` before it runs.
struct GameInputDeliveryTask {
    shared: Arc<Mutex<InputState>>,
    host: Arc<ServicesState>,
    vtables: Vtables,
    queue: VecDeque<DeviceDelivery>,
    stack: [u64; 2],
    thread_id: u32,
}

impl GameInputDeliveryTask {
    fn next_delivery(&mut self, memory: &mut GuestMemory) -> Option<DeviceDelivery> {
        let mut s = lock_input(&self.shared);
        poll_transitions(&mut s, &self.host, memory, &self.vtables);
        if self.queue.is_empty() {
            self.queue = std::mem::take(&mut s.pending);
        }
        next_live_delivery(&s, &mut self.queue)
    }

    fn finish(&self) {
        let mut s = lock_input(&self.shared);
        if s.delivery_worker.is_none()
            || (self.thread_id != 0 && s.delivery_worker == Some(self.thread_id))
        {
            release_delivery_worker(&mut s);
        }
    }

    fn call_step(&mut self, delivery: DeviceDelivery) -> CallbackStep {
        self.stack = delivery_stack(&delivery);
        CallbackStep::Call {
            entry: delivery.callback,
            args: delivery_args(&delivery),
        }
    }
}

impl CallbackTask for GameInputDeliveryTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        match self.next_delivery(memory) {
            Some(delivery) => Ok(self.call_step(delivery)),
            None => {
                self.finish();
                Ok(CallbackStep::Return(0))
            }
        }
    }
}

/// Start of the private delivery-worker trampoline, entered as a
/// guest thread start routine (directly spawned, or spawned by the
/// scheduler's GDK pump). An unclaimed entry is spurious (the
/// trampoline is not a guest-callable export) and returns at once.
fn start_delivery_worker(
    shared: &Arc<Mutex<InputState>>,
    host: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    if !lock_input(shared).delivery_worker_active {
        return Ok(CallbackStart::Return(0));
    }
    let thread_id = host.thread_id_of(teb);
    let vtables = {
        let mut s = lock_input(shared);
        if thread_id != 0 && s.delivery_worker.is_none() {
            s.delivery_worker = Some(thread_id);
        }
        s.worker_vtables
    };
    let Some(vtables) = vtables else {
        let mut s = lock_input(shared);
        release_delivery_worker(&mut s);
        return Ok(CallbackStart::Return(0));
    };
    let mut task = GameInputDeliveryTask {
        shared: Arc::clone(shared),
        host: Arc::clone(host),
        vtables,
        queue: VecDeque::new(),
        stack: [0, 0],
        thread_id,
    };
    match task.next_delivery(memory) {
        Some(delivery) => {
            let step = task.call_step(delivery);
            match step {
                CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
                    task: Box::new(task),
                    entry,
                    args,
                }),
                CallbackStep::Return(_) => unreachable!("call_step only calls"),
            }
        }
        None => {
            task.finish();
            Ok(CallbackStart::Return(0))
        }
    }
}

/// Shared handler type for the main InputSlots. The phoenix flush task
/// stores the slot's handler so the original service can execute after
/// queued deliveries flush; the registered plain handler is the same
/// closure (direct probes keep the pre-flush attach behavior).
type InputHandler = Arc<
    dyn Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason> + Send + Sync,
>;

/// What a flush task does once its queued deliveries are done.
#[derive(Clone, Copy)]
enum AfterFlush {
    /// Execute the original service call, then return its result.
    Service { args: Win64Args },
    /// Execute a deferred slot-9 registration, then apply its
    /// enumeration mode (inline first event or queued async events).
    RegisterDevice { args: Win64Args },
    /// Return a registration HRESULT already computed.
    ReturnOnly { value: u64 },
}

struct GameInputFlushTask {
    shared: Arc<Mutex<InputState>>,
    host: Arc<ServicesState>,
    vtables: Vtables,
    handler: InputHandler,
    queue: VecDeque<DeviceDelivery>,
    after: AfterFlush,
    stack: [u64; 2],
}

impl CallbackTask for GameInputFlushTask {
    fn stack_arguments(&self) -> &[u64] {
        &self.stack
    }

    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        loop {
            let next = {
                let s = self.shared.lock().expect("GameInput state");
                next_live_delivery(&s, &mut self.queue)
            };
            let Some(delivery) = next else { break };
            self.stack = delivery_stack(&delivery);
            return Ok(CallbackStep::Call {
                entry: delivery.callback,
                args: delivery_args(&delivery),
            });
        }
        match self.after {
            AfterFlush::Service { args } => {
                let mut cpu = CpuState::default();
                let value = (self.handler)(&args, &mut cpu, memory)?;
                // Deliveries/transitions queued while this flush ran
                // (host poll collection, callback re-entry) get their
                // own worker instead of waiting for a later entry.
                spawn_delivery_worker(&self.shared, &self.host, memory);
                Ok(CallbackStep::Return(value))
            }
            AfterFlush::ReturnOnly { value } => {
                spawn_delivery_worker(&self.shared, &self.host, memory);
                Ok(CallbackStep::Return(value))
            }
            AfterFlush::RegisterDevice { args } => {
                let (hr, deliveries, enumeration) = {
                    let mut s = self.shared.lock().expect("GameInput state");
                    register_callback_inner(&mut s, &self.host, memory, 9, &args, &self.vtables)?
                };
                apply_enumeration_mode(self, hr, deliveries, enumeration, memory)
            }
        }
    }
}

/// Apply a just-completed registration's enumeration deliveries:
/// async queues everything for delivery by the poll-driven worker
/// (falling back to the next entry when no scheduler is attached),
/// sync delivers the first event inline from the running flush
/// task and queues the extras for the worker, none (or no connected
/// matches) returns the HRESULT.
fn apply_enumeration_mode(
    task: &mut GameInputFlushTask,
    hr: u64,
    mut deliveries: Vec<DeviceDelivery>,
    enumeration: u32,
    memory: &mut GuestMemory,
) -> Result<CallbackStep, ExitReason> {
    // A completed slot-9 registration is what the host poll thread
    // exists for; start it (once) regardless of enumeration mode.
    ensure_poll_thread(&task.shared, &task.host);
    match enumeration_mode(enumeration) {
        EnumerationMode::Sync if !deliveries.is_empty() => {
            let first = deliveries.remove(0);
            // Sync means ALL found events are delivered inline
            // before the registration returns: the extras ride this
            // task's own queue, which `resume` drains (live-token
            // re-checked per call) before the ReturnOnly step, so
            // the chain is first + extras, all on this thread.
            task.queue.extend(deliveries);
            task.after = AfterFlush::ReturnOnly { value: hr };
            task.stack = delivery_stack(&first);
            Ok(CallbackStep::Call {
                entry: first.callback,
                args: delivery_args(&first),
            })
        }
        EnumerationMode::Async if !deliveries.is_empty() => {
            {
                let mut s = task.shared.lock().expect("GameInput state");
                s.pending.extend(deliveries);
            }
            // Async means "not on this thread": hand the queued
            // events to the delivery worker now.
            spawn_delivery_worker(&task.shared, &task.host, memory);
            Ok(CallbackStep::Return(hr))
        }
        _ => Ok(CallbackStep::Return(hr)),
    }
}

enum BeginOutcome {
    Return(u64),
    ExecuteHandler,
    Call(Box<GameInputFlushTask>, DeviceDelivery),
}

/// Phoenix entry for a main Input slot: poll transitions, flush any
/// queued deliveries (one guest call now, the rest chained through
/// the task, registrations re-checked live before each call), and
/// only then execute the original service. With nothing queued this
/// is exactly the plain handler.
fn begin_input_entry(
    shared: &Arc<Mutex<InputState>>,
    host: &Arc<ServicesState>,
    vtables: &Vtables,
    handler: &InputHandler,
    slot: usize,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let outcome = {
        let mut s = shared.lock().expect("GameInput state");
        poll_transitions(&mut s, host, m, vtables);
        let mut queued = std::mem::take(&mut s.pending);
        match next_live_delivery(&s, &mut queued) {
            Some(first) => {
                let after = if slot == 9 {
                    AfterFlush::RegisterDevice { args: *a }
                } else {
                    AfterFlush::Service { args: *a }
                };
                BeginOutcome::Call(
                    Box::new(GameInputFlushTask {
                        shared: Arc::clone(shared),
                        host: Arc::clone(host),
                        vtables: *vtables,
                        handler: Arc::clone(handler),
                        queue: queued,
                        after,
                        stack: delivery_stack(&first),
                    }),
                    first,
                )
            }
            None if slot == 9 => {
                let (hr, deliveries, enumeration) =
                    register_callback_inner(&mut s, host, m, 9, a, vtables)?;
                match enumeration_mode(enumeration) {
                    EnumerationMode::Sync if !deliveries.is_empty() => {
                        let mut deliveries = deliveries;
                        let first = deliveries.remove(0);
                        // All sync events inline before return: the
                        // extras ride the flush task's queue (drained
                        // by `resume` before ReturnOnly), not pending.
                        BeginOutcome::Call(
                            Box::new(GameInputFlushTask {
                                shared: Arc::clone(shared),
                                host: Arc::clone(host),
                                vtables: *vtables,
                                handler: Arc::clone(handler),
                                queue: deliveries.into_iter().collect(),
                                after: AfterFlush::ReturnOnly { value: hr },
                                stack: delivery_stack(&first),
                            }),
                            first,
                        )
                    }
                    EnumerationMode::Async if !deliveries.is_empty() => {
                        s.pending.extend(deliveries);
                        BeginOutcome::Return(hr)
                    }
                    _ => BeginOutcome::Return(hr),
                }
            }
            None => BeginOutcome::ExecuteHandler,
        }
    };
    if slot == 9 {
        // The first device-callback registration starts the host
        // poll thread (see `ensure_poll_thread`); starting it on a
        // deferred registration too is harmless (spawn-once).
        ensure_poll_thread(shared, host);
    }
    // Queued work this entry deliberately does not deliver itself
    // (async enumeration, sync extras) goes to the delivery worker
    // now; the flush-task path delivers its own taken queue inline
    // and only spawns for work queued during that flush.
    if !matches!(outcome, BeginOutcome::ExecuteHandler) {
        spawn_delivery_worker(shared, host, m);
    }
    match outcome {
        BeginOutcome::Return(value) => Ok(CallbackStart::Return(value)),
        BeginOutcome::ExecuteHandler => {
            let mut cpu = CpuState::default();
            Ok(CallbackStart::Return(handler(a, &mut cpu, m)?))
        }
        BeginOutcome::Call(task, first) => Ok(CallbackStart::Call {
            entry: first.callback,
            task,
            args: delivery_args(&first),
        }),
    }
}

/// Shared registration logic for slots 8-11. Returns the HRESULT-shaped
/// result, the enumeration deliveries for a device callback (slot 9)
/// with enumeration requested — one event per matching connected
/// device, in slot order with the keyboard last — and the raw
/// enumeration mode word, so the caller can apply
/// `enumeration_mode` (first inline / extras queued / all deferred).
/// Reading (slot 8) and guide (slot 10) callbacks are delivered by
/// transition materialization on state changes; a layout (slot 11)
/// registration queues one initial layout notification here (the
/// stand-in layout never changes afterwards).
fn register_callback_inner(
    s: &mut InputState,
    host: &ServicesState,
    m: &mut GuestMemory,
    slot: usize,
    a: &Win64Args,
    vtables: &Vtables,
) -> Result<(u64, Vec<DeviceDelivery>, u32), ExitReason> {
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
        return Ok((INVALID, Vec::new(), 0));
    }
    if (slot == 8 || slot == 9) && a.r8 as u32 == 0 {
        return Ok((INVALID, Vec::new(), 0));
    }
    let enumeration = if slot == 9 {
        a.get(4, m).map_err(fault)? as u32
    } else {
        0
    };
    if s.callbacks.len() >= 128 {
        return Ok((OOM, Vec::new(), enumeration));
    }
    let next = s.next.checked_add(1).ok_or(LIMIT)?;
    if token != 0 {
        m.write_u64(token, next).map_err(fault)?;
    }
    s.next = next;
    s.callbacks.insert(
        next,
        CallbackReg {
            slot: slot as u8,
            callback,
            context,
            stopped: false,
            device: a.rdx,
            kind: if slot == 8 || slot == 9 {
                a.r8 as u32
            } else {
                0
            },
            status: if slot == 9 { a.r9 as u32 } else { 0 },
            last_reading_ordinal: [0; 4],
            last_keyboard_seq: 0,
        },
    );
    let mut deliveries = Vec::new();
    if slot == 11
        && keyboard_standin_enabled()
        && let Some(keyboard) = s.retain_keyboard_device(m, &vtables.device)?
        && (a.rdx == 0 || a.rdx == keyboard)
    {
        // Initial layout notification: current layout, no previous.
        // Xenora's keyboard layout never changes, so no later layout
        // deliveries occur. Queued on the shared pending queue for
        // the entry flush / delivery worker.
        if let Some(dev) = s.devices.get_mut(&keyboard) {
            dev.guest_refs = dev.guest_refs.saturating_add(1);
        }
        s.pending.push_back(DeviceDelivery {
            kind: DeliveryKind::Layout,
            callback,
            token: next,
            context,
            device: keyboard,
            timestamp: host.clock.performance_count() / 10,
            current: u64::from(KEYBOARD_LAYOUT),
            previous: 0,
        });
    }
    if slot == 9 {
        // Adopt the fallback stand-in before enumerating so a
        // GAMEPAD-kind enumeration always finds a device when no host
        // publisher drives slot 0 (see `ensure_fallback_standin`).
        ensure_fallback_standin(s, host, m, vtables);
    }
    // Enumeration delivery: one event per matching connected device —
    // every connected gamepad publication (the fallback stand-in when
    // active) whose kind the filter admits, then the always-connected
    // keyboard device when the kind admits it. A specific-device
    // filter (`rdx`) restricts delivery to that exact device.
    if slot == 9 && enumeration != 0 && (a.r9 as u32) & 0x3 != 0 {
        let want_gamepad = (a.r8 as u32) & GAMEPAD != 0;
        let want_keyboard = (a.r8 as u32) & KEYBOARD != 0 && keyboard_standin_enabled();
        let specified = a.rdx;
        let now = host.clock.performance_count() / 10;
        if want_gamepad {
            for publication in host.xinput_publications() {
                let slot_matches = specified == 0
                    || s.devices.get(&specified).is_some_and(|d| {
                        matches!(d.kind, DeviceKind::Gamepad(c) if c.slot() == publication.connection.slot()
                            && (c.slot() == 0 || c == publication.connection))
                    });
                if !slot_matches {
                    continue;
                }
                if let Some(device) =
                    s.retain_reading_device(m, publication.connection, &vtables.device)?
                {
                    // Enumerated devices are already known/observed, so
                    // the next transition poll does not re-report them
                    // as fresh connects (mirrors the stand-in adoption
                    // bookkeeping in `ensure_fallback_standin`).
                    let key = if publication.fallback {
                        FALLBACK_KEY
                    } else {
                        publication.connection.slot()
                    };
                    s.known_connected.insert(key, device);
                    s.observed_connected.insert(key, publication.connection);
                    // Delivery transfers one guest reference (the guest
                    // releases it via DeviceRelease).
                    if let Some(dev) = s.devices.get_mut(&device) {
                        dev.guest_refs = dev.guest_refs.saturating_add(1);
                    }
                    deliveries.push(DeviceDelivery {
                        kind: DeliveryKind::Device,
                        callback,
                        token: next,
                        context,
                        device,
                        timestamp: now,
                        current: STATUS_CONNECTED_BOTH,
                        previous: 0,
                    });
                }
            }
        }
        let keyboard_ok = specified == 0
            || s.devices
                .get(&specified)
                .is_some_and(|d| d.kind == DeviceKind::Keyboard);
        if want_keyboard
            && keyboard_ok
            && let Some(device) = s.retain_keyboard_device(m, &vtables.device)?
        {
            if let Some(dev) = s.devices.get_mut(&device) {
                dev.guest_refs = dev.guest_refs.saturating_add(1);
            }
            deliveries.push(DeviceDelivery {
                kind: DeliveryKind::Device,
                callback,
                token: next,
                context,
                device,
                timestamp: now,
                current: STATUS_CONNECTED_BOTH,
                previous: 0,
            });
        }
        if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
            eprintln!(
                "[gameinput-trace] DeviceCallback enumeration deliveries={} callback={callback:#x}",
                deliveries.len()
            );
        }
        if gi_log() {
            eprintln!(
                "[gameinput-log] enumeration slot9 deliveries={} callback={callback:#x} enum={enumeration} kind={:#x} status={:#x} specified={specified:#x}",
                deliveries.len(),
                a.r8 as u32,
                a.r9 as u32
            );
        }
    }
    Ok((0, deliveries, enumeration))
}

pub(super) fn register(registry: &mut ImportRegistry, host: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(InputState::default()));
    let vtables = Vtables {
        reading: register_readings(registry, &shared),
        device: register_devices(registry, &shared, host),
    };
    let mut input_handlers: Vec<InputHandler> = Vec::with_capacity(NAMES.len());
    for (slot, name) in NAMES.iter().enumerate() {
        let shared = Arc::clone(&shared);
        let host = Arc::clone(host);
        let vtables = vtables;
        let handler: InputHandler = Arc::new(move |a, _, m| {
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
                    // Handing out the input object publishes the
                    // connected stand-in synchronously, so the title
                    // sees it from its first poll (steady-state calls
                    // allocate nothing).
                    publish_standin_on_hub_handout(&mut s, &host, m, &vtables);
                    Ok(0)
                }
                1 => reference(&mut s),
                2 => {
                    s.refs -= 1;
                    if s.refs == 0 {
                        s.callbacks.clear();
                        s.pending.clear();
                        s.pending_transitions.clear();
                        s.pending_readings = [None; 4];
                        s.reading_overrun = [false; 4];
                        s.pending_keyboard = None;
                        s.keyboard_overrun = false;
                        s.pending_guide.clear();
                        s.last_ordinal = [0; 4];
                        s.guide_pressed = [false; 4];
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
                    // given timestamp. Timestamps here are the values
                    // slot 3 returns (performance_count()/10), in the
                    // same units as publication timestamps.
                    let p = a.r9;
                    if p == 0 {
                        return Ok(POINTER);
                    }
                    s.clear_output(m, p)?;
                    if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1") {
                        static GI_TEMP_ENTRY_N: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let n = GI_TEMP_ENTRY_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n % 600 == 0 {
                            eprintln!(
                                "[gameinput-trace] GetTemporalReading entry n={n} time={:#x} device={:#x} out={p:#x}",
                                a.rdx, a.r8
                            );
                        }
                    }
                    refresh_device_connection(&mut s, &host, a.r8);
                    let Ok(target) = device_filter(&s, a.r8) else {
                        return Ok(INVALID);
                    };
                    // Same units as publication timestamps (the µs-scaled
                    // slot-3 values): compared directly, no conversion.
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
                            if std::env::var_os("XENORA_GAMEINPUT_TRACE").is_some_and(|v| v == "1")
                            {
                                static GI_TEMP_N: std::sync::atomic::AtomicU64 =
                                    std::sync::atomic::AtomicU64::new(0);
                                let n =
                                    GI_TEMP_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if publication.gamepad.buttons != 0 || n % 600 == 0 {
                                    eprintln!(
                                        "[gameinput-trace] GetTemporalReading n={n} device={:#x} time_us={time_us} buttons={:#x} ts={}",
                                        a.r8, publication.gamepad.buttons, publication.timestamp
                                    );
                                }
                            }
                            publish_reading(&mut s, &host, m, p, publication, &vtables)
                        }
                        None => Ok(READING_NOT_FOUND),
                    }
                }
                8..=11 => {
                    // Direct-probe path (no phoenix entry attached): the
                    // plain handler records the registration and captures
                    // any enumeration deliveries into the pending queue
                    // instead of dropping them; the host poll thread and
                    // delivery worker (started after the lock drops, as
                    // both need it free) deliver them asynchronously.
                    let (hr, deliveries, _) =
                        register_callback_inner(&mut s, &host, m, slot, a, &vtables)?;
                    if slot == 9 {
                        s.pending.extend(deliveries);
                    }
                    // Slots 8/10/11 queue reading/guide/layout work
                    // in `pending` during registration/materialization;
                    // start the poll thread and worker either way so
                    // deliveries do not wait for a later guest entry.
                    drop(s);
                    ensure_poll_thread(&shared, &host);
                    spawn_delivery_worker(&shared, &host, m);
                    Ok(hr)
                }
                12 => {
                    if let Some(reg) = s.callbacks.get_mut(&a.rdx) {
                        reg.stopped = true;
                    }
                    s.pending.retain(|delivery| delivery.token != a.rdx);
                    Ok(0)
                }
                13 => {
                    let removed = s.callbacks.remove(&a.rdx).is_some();
                    s.pending.retain(|delivery| delivery.token != a.rdx);
                    Ok(u64::from(removed))
                }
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
                        && keyboard_standin_enabled()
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
        input_handlers.push(Arc::clone(&handler));
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, c, m| {
            handler(a, c, m)
        });
    }
    let entries = NAMES.map(|name| {
        registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, name)
                .expect("GameInput slot"),
        )
    });
    // Device-callback delivery model, mirroring the reference emulator:
    // every main Input slot is a phoenix entry that first polls
    // connect/disconnect transitions and flushes queued deliveries
    // (async enumerations, sync-enumeration extras, transitions) —
    // one guest call per delivery, in queue order, each re-checked
    // against live registrations — and only then executes the service
    // itself. Slot 9 additionally applies its enumeration mode at
    // registration: mode 1 queues instead of delivering inline on the
    // registering thread, other nonzero modes deliver the first event
    // inline and queue the per-device extras, mode 0 delivers nothing.
    // Callback argument order is the measured guest expectation
    // (token, context, device, timestamp, current, previous) — device
    // in r8, statuses on the stack. The fallback stand-in is
    // published synchronously at GameInputCreate (and at the slot-0
    // input QueryInterface hand-out), so a title sees a connected
    // pad from its first poll; slot-9 registration and polling
    // readings only refresh that lifecycle.
    // Queued work is additionally delivered by the 8 ms host poll
    // thread + guest delivery worker below, so async enumeration
    // and transitions no longer wait for a later GameInput entry;
    // the entry flush remains the path when no scheduler is
    // attached (direct dispatch).
    for slot in 0..NAMES.len() {
        let shared = Arc::clone(&shared);
        let host = Arc::clone(host);
        let vtables = vtables;
        let handler = Arc::clone(&input_handlers[slot]);
        registry.attach_phoenix_callback(PRIVATE, NAMES[slot], move |a, _teb, m, _scratch| {
            begin_input_entry(&shared, &host, &vtables, &handler, slot, a, m)
        });
    }
    // Private delivery-worker trampoline (not a guest export): a
    // one-shot guest thread whose callback task drains queued
    // deliveries and materializes collected transitions, so async
    // enumeration and host-observed transitions are delivered
    // without another guest GameInput entry. Spawned directly at
    // registration points and by the scheduler's GDK pump for
    // host-poll-detected work (see `poll_tick`).
    {
        let worker_shared = Arc::clone(&shared);
        let worker_host = Arc::clone(host);
        registry.register_callback_task(
            PRIVATE,
            "GameInputDeliver",
            ServiceStatus::Partial,
            move |_, teb, m, _| start_delivery_worker(&worker_shared, &worker_host, teb, m),
        );
        let trampoline = registry.dynamic_trampolines().expose(
            registry
                .service_index(PRIVATE, "GameInputDeliver")
                .expect("GameInput delivery worker"),
        );
        let mut s = shared.lock().expect("GameInput state");
        s.deliver_trampoline = trampoline;
        s.worker_vtables = Some(vtables);
    }
    let create_host = Arc::clone(host);
    let create_vtables = vtables;
    registry.register_with_status(
        DLL,
        "GameInputCreate",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 {
                return Ok(POINTER);
            }
            let mut s = shared.lock().expect("GameInput state");
            if gi_log() {
                eprintln!(
                    "[gameinput-log] GameInputCreate out={:#x} existing_address={:#x} refs={}",
                    a.rcx, s.address, s.refs
                );
            }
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
            // Publish the connected stand-in synchronously at hub
            // creation — before the guest's first poll can run —
            // instead of lazily at the first slot-9 registration
            // or reading. Best-effort: never fails the create.
            publish_standin_on_hub_handout(&mut s, &create_host, m, &create_vtables);
            drop(s);
            // Start the 8 ms host poll thread at hub creation (not
            // only at the first slot-9 registration), matching the
            // reference model's poll thread lifetime. Before any
            // registration it only collects observations; deliveries
            // need a live registration to target.
            ensure_poll_thread(&shared, &create_host);
            Ok(0)
        },
    );
    // Public Windows export inventory supports ordinal 1; console ABI remains experimental.
    registry
        .try_ordinal_alias(DLL, "GameInputCreate", 1)
        .expect("GameInput ordinal 1");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_modes_match_the_reference_model() {
        assert_eq!(enumeration_mode(0), EnumerationMode::None);
        assert_eq!(enumeration_mode(1), EnumerationMode::Async);
        assert_eq!(enumeration_mode(2), EnumerationMode::Sync);
        assert_eq!(enumeration_mode(u32::MAX), EnumerationMode::Sync);
    }

    #[test]
    fn device_note_trace_line_names_the_note_and_delivery_count() {
        let mut id = [0u8; 32];
        id[..8].copy_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
        assert_eq!(
            device_note_trace_line(&id, 0),
            "[xuserdev] phase=device-note source=gameinput \
             device_id_lo=0x0123456789abcdef deliveries=0"
        );
        assert!(device_note_trace_line(&id, 2).ends_with("deliveries=2"));
    }

    #[test]
    fn transition_status_pairs_are_connected_both_and_zero() {
        assert_eq!(transition_status(true), (0x3, 0));
        assert_eq!(transition_status(false), (0, 0x3));
        // DeviceGetDeviceStatus bits: connected reports the same pair's
        // current value, with no synchronized bit.
        assert_eq!(DEVICE_CONNECTED | DEVICE_INPUT_ENABLED, 0x3);
        assert_eq!(STATUS_CONNECTED_BOTH, 0x3);
    }

    #[test]
    fn transition_diff_orders_by_key_and_reports_direction() {
        // Keys are slots here; the slot-0 stand-in shares key 0 with a
        // real slot-0 pad (see FALLBACK_KEY), so it is not a fourth key.
        assert_eq!(FALLBACK_KEY, 0);
        let known: BTreeSet<usize> = [0, 3].into_iter().collect();
        let current: BTreeSet<usize> = [2].into_iter().collect();
        assert_eq!(
            transition_diff(&known, &current),
            vec![(0, false), (2, true), (3, false)]
        );
        assert!(transition_diff(&current, &current).is_empty());
        assert_eq!(transition_diff(&BTreeSet::new(), &current), vec![(2, true)]);
    }

    fn delivery(token: u64) -> DeviceDelivery {
        DeviceDelivery {
            kind: DeliveryKind::Device,
            callback: 0x1000,
            token,
            context: 0,
            device: 0x2000,
            timestamp: 0,
            current: STATUS_CONNECTED_BOTH,
            previous: 0,
        }
    }

    #[test]
    fn queued_delivery_for_a_stopped_registration_is_dropped_at_flush() {
        let mut s = InputState::default();
        for (token, stopped) in [(1, true), (2, false)] {
            s.callbacks.insert(
                token,
                CallbackReg {
                    slot: 9,
                    callback: 0x1000,
                    context: 0,
                    stopped,
                    device: 0,
                    kind: GAMEPAD,
                    status: 0x3,
                    last_reading_ordinal: [0; 4],
                    last_keyboard_seq: 0,
                },
            );
        }
        let mut queue: VecDeque<DeviceDelivery> = [delivery(1), delivery(99), delivery(2)]
            .into_iter()
            .collect();
        let first = next_live_delivery(&s, &mut queue).expect("live delivery");
        assert_eq!(first.token, 2, "stopped and unknown tokens are skipped");
        assert!(next_live_delivery(&s, &mut queue).is_none());
    }

    #[test]
    fn refresh_device_connection_tracks_fallback_readoption_generation() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let first = host
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        let mut s = InputState::default();
        s.devices.insert(
            0x2000,
            Device {
                kind: DeviceKind::Gamepad(first.connection),
                refs: 1,
                guest_refs: 0,
                info: 0,
                id: [0; 32],
            },
        );
        // Withdraw and re-adopt the stand-in: the slot's connection
        // generation advances while the guest device object (and its
        // stored connection) stays the same.
        host.xinput_clear_fallback_publication();
        let second = host
            .xinput_ensure_fallback_publication()
            .expect("re-adopted fallback publication");
        assert_ne!(second.connection, first.connection);
        // Slot-0 matching is generation-scoped to the slot (F3): even
        // with the stale stored connection, the adjacent lookup crosses
        // the re-adoption instead of reporting DISCONNECTED. Refresh
        // still walks the device's stored connection to the current
        // generation for the exact-match callers.
        let crossed = host
            .xinput_adjacent_publication(first, Some(first.connection), true)
            .expect("slot-0 adjacent lookup crosses the swap")
            .expect("next reading exists across the swap");
        assert_eq!(crossed.ordinal, second.ordinal);
        refresh_device_connection(&mut s, &host, 0x2000);
        let DeviceKind::Gamepad(stored) = s.devices[&0x2000].kind else {
            panic!("gamepad device stays a gamepad device");
        };
        assert_eq!(stored, second.connection);
        // Refreshed, the next-reading walk finds the re-adopted entry
        // and a temporal lookup at/after re-adoption returns it.
        let next = host
            .xinput_adjacent_publication(first, Some(stored), true)
            .expect("adjacent lookup succeeds")
            .expect("next reading exists");
        assert_eq!(next.ordinal, second.ordinal);
        let temporal = host
            .xinput_temporal_publication(Some(stored), u64::MAX)
            .expect("temporal reading exists");
        assert_eq!(temporal.ordinal, second.ordinal);
    }

    fn live_device_registration(s: &mut InputState, token: u64) {
        s.callbacks.insert(
            token,
            CallbackReg {
                slot: 9,
                callback: 0x1000,
                context: 0,
                stopped: false,
                device: 0,
                kind: GAMEPAD,
                status: 0x3,
                last_reading_ordinal: [0; 4],
                last_keyboard_seq: 0,
            },
        );
    }

    #[test]
    fn delivery_worker_claim_is_exclusive_until_released() {
        let mut s = InputState::default();
        assert!(claim_delivery_worker(&mut s));
        assert!(!claim_delivery_worker(&mut s), "second claim must lose");
        release_delivery_worker(&mut s);
        assert!(claim_delivery_worker(&mut s));
    }

    #[test]
    fn poll_tick_reports_queued_async_enumeration_without_gameinput_entry() {
        use crate::services::MockClock;
        let host = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let publication = host
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        let shared = Arc::new(Mutex::new(InputState::default()));
        {
            let mut s = shared.lock().expect("GameInput state");
            live_device_registration(&mut s, 1);
            // What the slot-9 async-enumeration branch queues at
            // registration: the delivery now waits without any
            // further guest GameInput entry.
            s.pending.push_back(delivery(1));
            s.observed_connected
                .insert(FALLBACK_KEY, publication.connection);
        }
        assert!(
            poll_tick(&shared, &host),
            "host tick must observe the queued async enumeration"
        );
        let mut s = shared.lock().expect("GameInput state");
        assert_eq!(
            s.pending.len(),
            1,
            "the tick queues/claims work; it never consumes deliveries itself"
        );
        assert!(
            !s.delivery_worker_active,
            "no scheduler is attached in this unit test, so the claim \
             (and worker spawn) is deferred to the entry-flush path"
        );
        // The drain the delivery worker performs on its guest
        // thread: the queued enumeration is deliverable as-is.
        let mut queue = std::mem::take(&mut s.pending);
        let next = next_live_delivery(&s, &mut queue).expect("live async delivery");
        assert_eq!(next.token, 1);
        assert_eq!(next.current, STATUS_CONNECTED_BOTH);
        assert_eq!(next.previous, 0);
    }

    #[test]
    fn host_poll_tick_queues_transitions_and_guest_materialization_delivers_them() {
        use crate::services::MockClock;
        let host = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let publication = host
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        let shared = Arc::new(Mutex::new(InputState::default()));
        {
            let mut s = shared.lock().expect("GameInput state");
            live_device_registration(&mut s, 1);
            // fallback_standin stays false so clearing the
            // publication below is a plain host-side disconnect
            // (the stand-in re-add lifecycle is covered by the
            // collection code, not this tick contract).
        }
        let vtables = Vtables {
            reading: [0; READING_NAMES.len()],
            device: [0; DEVICE_NAMES.len()],
        };

        // Host-side tick: the connect is observed and queued without
        // any guest GameInput entry and without guest memory.
        assert!(poll_tick(&shared, &host));
        {
            let s = shared.lock().expect("GameInput state");
            assert_eq!(s.pending_transitions.len(), 1);
            let transition = s.pending_transitions.front().expect("queued connect");
            assert_eq!(transition.key, FALLBACK_KEY);
            assert!(transition.connected);
            assert_eq!(transition.connection, Some(publication.connection));
            assert!(
                s.pending.is_empty(),
                "materialization (guest memory) has not happened yet"
            );
        }
        // A second tick must not duplicate the queued transition.
        assert!(poll_tick(&shared, &host), "work is still waiting");
        assert_eq!(
            shared
                .lock()
                .expect("GameInput state")
                .pending_transitions
                .len(),
            1
        );

        // Guest-thread materialization — the exact step the
        // delivery worker performs — turns it into a delivery.
        let mut memory = GuestMemory::new();
        let device = {
            let mut s = shared.lock().expect("GameInput state");
            poll_transitions(&mut s, &host, &mut memory, &vtables);
            assert_eq!(s.pending.len(), 1);
            let queued = &s.pending[0];
            assert_eq!(queued.token, 1);
            assert_eq!((queued.current, queued.previous), (0x3, 0));
            assert_ne!(queued.device, 0);
            assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&queued.device));
            queued.device
        };

        // Host-side change: the pad goes away. The next tick queues
        // the disconnect; materialization delivers it against the
        // same device object.
        host.xinput_clear_fallback_publication();
        assert!(poll_tick(&shared, &host));
        {
            let mut s = shared.lock().expect("GameInput state");
            assert_eq!(s.pending_transitions.len(), 1);
            assert!(!s.pending_transitions.front().expect("disconnect").connected);
            poll_transitions(&mut s, &host, &mut memory, &vtables);
            assert_eq!(s.pending.len(), 2);
            let queued = &s.pending[1];
            assert_eq!(queued.token, 1);
            assert_eq!((queued.current, queued.previous), (0, 0x3));
            assert_eq!(queued.device, device);
            assert!(!s.known_connected.contains_key(&FALLBACK_KEY));
        }
    }

    #[test]
    fn keyboard_snapshot_sequence_increases_on_each_state_change() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut s = InputState::default();
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let first = s.keyboard_snapshot(&host);
        // Unchanged key set: same snapshot/sequence, no new entry.
        let again = s.keyboard_snapshot(&host);
        assert_eq!(again.seq, first.seq);
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x2000,
                ..XInputControllerState::default()
            })
        ));
        let second = s.keyboard_snapshot(&host);
        assert!(
            second.seq > first.seq,
            "keyboard sequence strictly increases"
        );
    }

    #[test]
    fn enumeration_registration_marks_devices_known_and_observed() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(host.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let publication = host.xinput_publication_slot(2).expect("slot-2 publication");
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        // The callback must be fetchable instruction bytes: heap
        // allocations are non-executable, so map an RWX region for it.
        let callback = 0x10_0000u64;
        memory
            .map_region(
                callback,
                0x1000,
                crate::memory::MemoryPermissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .expect("callback region");
        memory
            .write_bytes(callback, &[0xc3])
            .expect("callback byte");
        let token = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("token allocation");
        let stack = memory
            .map_heap_allocation(PROCESS_HEAP, 0x80)
            .expect("stack allocation");
        // Slot-9 (method-shifted) layout: rdx = any device, r8 = kind
        // mask, r9 = status mask; stack arg4 = enumeration mode,
        // arg5 = context, arg6 = callback, arg7 = token output.
        memory.write_u64(stack + 40, 1).unwrap();
        memory.write_u64(stack + 48, 0x1234).unwrap();
        memory.write_u64(stack + 56, callback).unwrap();
        memory.write_u64(stack + 64, token).unwrap();
        let args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: u64::from(GAMEPAD),
            r9: 0x3,
            rsp: stack,
        };
        let mut s = InputState::default();
        let (hr, deliveries, enumeration) =
            register_callback_inner(&mut s, &host, &mut memory, 9, &args, &vtables)
                .expect("registration succeeds");
        assert_eq!(hr, 0);
        assert_eq!(enumeration, 1);
        assert_eq!(deliveries.len(), 1, "one enumerated slot-2 device");
        let device = deliveries[0].device;
        assert_eq!(s.known_connected.get(&2), Some(&device));
        assert_eq!(s.observed_connected.get(&2), Some(&publication.connection));
        // The next transition poll must not re-report the enumerated
        // device as a fresh connect.
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty() && s.pending_transitions.is_empty());
    }

    fn zero_vtables() -> Vtables {
        Vtables {
            reading: [0; READING_NAMES.len()],
            device: [0; DEVICE_NAMES.len()],
        }
    }

    #[test]
    fn current_reading_any_adopts_the_fallback_standin_without_a_callback_registration() {
        use crate::services::MockClock;
        // No host pad publication and no slot-9 registration: the
        // reference model still answers a polling-only
        // GetCurrentReading with its always-present stand-in pad
        // (its poll thread runs from GameInputCreate), so the
        // scripted Enter=A press has a device to land on. Xenora
        // previously answered READING_NOT_FOUND here unless the
        // --controller poll thread or a device callback had run.
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let out = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("reading out allocation");
        let mut s = InputState::default();
        let hr = current_reading(&mut s, &host, &mut memory, out, GAMEPAD, 0, &vtables)
            .expect("current reading call succeeds");
        assert_eq!(hr, 0, "fallback stand-in reading is handed out");
        assert_eq!(s.readings.len(), 1);
        let reading = s.readings.values().next().expect("one reading");
        let publication = reading.publication.expect("gamepad publication");
        assert!(publication.fallback, "the stand-in pad answered");
        assert_eq!(publication.connection.slot(), 0);
        // An unknown device pointer is E_INVALIDARG, not a disconnect.
        let hr = current_reading(
            &mut s,
            &host,
            &mut memory,
            out,
            GAMEPAD,
            0xdead_0000,
            &vtables,
        )
        .expect("current reading call succeeds");
        assert_eq!(hr, INVALID);
        assert_eq!(memory.read_u64(out).unwrap(), 0, "out pointer cleared");
    }

    #[test]
    fn get_current_reading_acknowledges_the_gamepad_publication_it_hands_out() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let out = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("reading out allocation");
        let mut s = InputState::default();

        assert_eq!(host.last_read_ordinal(2), 0);
        let a = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert!(host.set_xinput_controller(2, Some(a)));
        let first = host.xinput_publication_slot(2).unwrap();
        assert_eq!(
            host.last_read_ordinal(2),
            0,
            "publishing alone is not a read"
        );

        // GetCurrentReading hands the publication to the guest and
        // acknowledges exactly that slot; other slots stay unread.
        let hr = current_reading(&mut s, &host, &mut memory, out, GAMEPAD, 0, &vtables)
            .expect("current reading call succeeds");
        assert_eq!(hr, 0);
        assert_eq!(host.last_read_ordinal(2), first.ordinal);
        assert_eq!(host.xinput_last_read_ordinal(2), first.ordinal);
        assert_eq!(host.last_read_ordinal(0), 0, "ack is per slot");

        // Unchanged republication does not advance the publication
        // ordinal, and re-reading it leaves the ack unchanged.
        assert!(host.set_xinput_controller(2, Some(a)));
        assert_eq!(
            host.xinput_publication_slot(2).unwrap().ordinal,
            first.ordinal
        );
        let hr = current_reading(&mut s, &host, &mut memory, out, GAMEPAD, 0, &vtables)
            .expect("current reading call succeeds");
        assert_eq!(hr, 0);
        assert_eq!(host.last_read_ordinal(2), first.ordinal);

        // A changed snapshot advances the publication ordinal; the
        // ack stays behind until the guest reads again, and a failed
        // read (unknown device) does not acknowledge it.
        let b = XInputControllerState {
            buttons: 0x2000,
            ..XInputControllerState::default()
        };
        assert!(host.set_xinput_controller(2, Some(b)));
        let second = host.xinput_publication_slot(2).unwrap();
        assert_eq!(second.ordinal, first.ordinal + 1);
        assert_eq!(host.last_read_ordinal(2), first.ordinal);
        let hr = current_reading(
            &mut s,
            &host,
            &mut memory,
            out,
            GAMEPAD,
            0xdead_0000,
            &vtables,
        )
        .expect("current reading call succeeds");
        assert_eq!(hr, INVALID);
        assert_eq!(host.last_read_ordinal(2), first.ordinal);

        let hr = current_reading(&mut s, &host, &mut memory, out, GAMEPAD, 0, &vtables)
            .expect("current reading call succeeds");
        assert_eq!(hr, 0);
        assert_eq!(host.last_read_ordinal(2), second.ordinal);

        // publish_reading is the shared hand-out path for the
        // next/previous/temporal walks too: handing the guest an
        // older reading succeeds but must not move the ack backwards
        // and un-acknowledge the newest read publication.
        let hr = publish_reading(&mut s, &host, &mut memory, out, first, &vtables)
            .expect("older reading hand-out succeeds");
        assert_eq!(hr, 0);
        assert_eq!(
            host.last_read_ordinal(2),
            second.ordinal,
            "a backward walk must not un-acknowledge"
        );

        // A hand-out that fails (reading table full) acknowledges
        // nothing: publish a newer publication, fill the table, and
        // confirm the ack stays at the previously read ordinal.
        let c = XInputControllerState {
            buttons: 0x4000,
            ..XInputControllerState::default()
        };
        assert!(host.set_xinput_controller(2, Some(c)));
        let third = host.xinput_publication_slot(2).unwrap();
        assert_eq!(host.last_read_ordinal(2), second.ordinal);
        for i in 0..(MAX_LIVE_READINGS - s.readings.len()) {
            s.readings.insert(
                0x7000_0000 + i as u64 * 8,
                Reading {
                    refs: 1,
                    publication: Some(second),
                    device: 0,
                    kind: GAMEPAD,
                    keys: Vec::new(),
                    seq: second.ordinal,
                    timestamp: 0,
                },
            );
        }
        assert_eq!(s.readings.len(), MAX_LIVE_READINGS);
        let hr = publish_reading(&mut s, &host, &mut memory, out, third, &vtables)
            .expect("full reading table answers, not faults");
        assert_eq!(hr, OOM);
        assert_eq!(
            host.last_read_ordinal(2),
            second.ordinal,
            "a failed hand-out must not ack"
        );
    }

    fn drain_pending(s: &mut InputState) -> Vec<DeviceDelivery> {
        s.pending.drain(..).collect()
    }

    #[test]
    fn standin_first_then_slot0_pad_merges_into_same_device_without_disconnect() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.fallback_standin = true;
        live_device_registration(&mut s, 1);
        let standin = host
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        assert!(standin.fallback);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1, "stand-in connect only");
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        let device = deliveries[0].device;
        let id = s.devices[&device].id;
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));

        // A host pad merges into slot 0: its changed state replaces the
        // stand-in publication in the same slot, without the slot ever
        // disconnecting (so the connection generation is unchanged).
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000, // A
                ..XInputControllerState::default()
            })
        ));
        let pad = host.xinput_publication_slot(0).expect("pad publication");
        assert!(!pad.fallback);
        assert_eq!(pad.connection, standin.connection);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(
            s.pending.is_empty() && s.pending_transitions.is_empty(),
            "merging a pad into the stand-in must not deliver connect/disconnect"
        );
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));
        assert_eq!(s.devices[&device].id, id, "device identity is stable");
        assert_eq!(s.devices.len(), 1, "no second slot-0 device was created");
        let DeviceKind::Gamepad(stored) = s.devices[&device].kind else {
            panic!("merged device stays a gamepad device");
        };
        assert_eq!(stored, pad.connection);
        // Temporal/adjacent walks from the stand-in reading reach the
        // pad reading on the same device (no DISCONNECTED).
        let next = host
            .xinput_adjacent_publication(standin, Some(stored), true)
            .expect("adjacent lookup succeeds")
            .expect("next reading exists");
        assert_eq!(next.ordinal, pad.ordinal);
        let temporal = host
            .xinput_temporal_publication(Some(stored), u64::MAX)
            .expect("temporal reading exists");
        assert_eq!(temporal.ordinal, pad.ordinal);
    }

    #[test]
    fn pad_first_adopts_the_pad_device_and_never_publishes_a_standin() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x2000, // B
                ..XInputControllerState::default()
            })
        ));
        assert!(
            host.xinput_ensure_fallback_publication().is_none(),
            "a pad is already present: no stand-in adoption"
        );
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.fallback_standin = true;
        live_device_registration(&mut s, 1);
        // The slot-9 adoption entry point itself must not publish a
        // stand-in beside (or instead of) the pad.
        ensure_fallback_standin(&mut s, &host, &mut memory, &vtables);
        let publications = host.xinput_publications();
        assert_eq!(publications.len(), 1);
        assert!(!publications[0].fallback, "only the pad publication exists");
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1, "pad connect only");
        let device = deliveries[0].device;
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));
        assert_eq!(s.devices.len(), 1, "the pad's device is the only device");
        // Adoption stays a no-op for the rest of the pad's presence: no
        // stand-in publication or second device ever appears.
        ensure_fallback_standin(&mut s, &host, &mut memory, &vtables);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty() && s.pending_transitions.is_empty());
        assert!(host.xinput_publications().iter().all(|p| !p.fallback));
        assert_eq!(s.devices.len(), 1);
    }

    #[test]
    fn merged_slot0_survives_pad_disconnect_and_reconnect_on_one_device() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.fallback_standin = true;
        live_device_registration(&mut s, 1);
        let standin = host
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        let device = deliveries[0].device;
        let id = s.devices[&device].id;

        // Pad merges in, then leaves. The stand-in returns under the
        // same key: no disconnect/connect deliveries either way, and
        // the slot's generation advances monotonically (the slot was
        // disconnected in between) while the device id stays put.
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let pad = host.xinput_publication_slot(0).expect("pad publication");
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty());
        assert!(host.set_xinput_controller(0, None));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(
            s.pending.is_empty() && s.pending_transitions.is_empty(),
            "pad leaving and the stand-in returning is a silent source swap"
        );
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));
        assert_eq!(s.devices[&device].id, id);
        assert_eq!(s.devices.len(), 1);
        let restored = host
            .xinput_publication_slot(0)
            .expect("stand-in re-adopted on slot 0");
        assert!(restored.fallback);
        assert_ne!(restored.connection, standin.connection);
        // Refreshing the device to the new generation (the
        // temporal/adjacent entry behaviour) keeps those walks working
        // from pre-disconnect readings: next is the re-adopted stand-in.
        refresh_device_connection(&mut s, &host, device);
        let DeviceKind::Gamepad(stored) = s.devices[&device].kind else {
            panic!("merged device stays a gamepad device");
        };
        assert_eq!(stored, restored.connection);
        let next = host
            .xinput_adjacent_publication(pad, Some(stored), true)
            .expect("adjacent lookup succeeds")
            .expect("next reading exists");
        assert_eq!(next.ordinal, restored.ordinal);
        let temporal = host
            .xinput_temporal_publication(Some(stored), u64::MAX)
            .expect("temporal reading exists");
        assert_eq!(temporal.ordinal, restored.ordinal);

        // A different pad reconnects: still the same device, silently.
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x4000, // X
                ..XInputControllerState::default()
            })
        ));
        let pad2 = host.xinput_publication_slot(0).expect("pad publication");
        assert!(!pad2.fallback);
        assert_eq!(pad2.connection, restored.connection);
        // Reading sequence numbers strictly increase across every swap.
        assert!(
            standin.ordinal < pad.ordinal
                && pad.ordinal < restored.ordinal
                && restored.ordinal < pad2.ordinal,
            "ordinals monotonic across stand-in/pad swaps"
        );
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty() && s.pending_transitions.is_empty());
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));
        assert_eq!(s.devices[&device].id, id);
        assert_eq!(s.devices.len(), 1);
    }

    #[test]
    fn pad_in_another_slot_supersedes_standin_but_slot0_identity_survives() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.fallback_standin = true;
        live_device_registration(&mut s, 1);
        host.xinput_ensure_fallback_publication()
            .expect("fallback publication");
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        let slot0_device = deliveries[0].device;
        let slot0_id = s.devices[&slot0_device].id;

        // A pad in slot 2 supersedes the stand-in: slot 0's device gets
        // a real disconnect and slot 2's device a connect — distinct
        // devices, so no same-device connect/disconnect clash.
        assert!(host.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 2);
        assert_eq!(
            (
                deliveries[0].device,
                deliveries[0].current,
                deliveries[0].previous
            ),
            (slot0_device, 0, STATUS_CONNECTED_BOTH),
            "slot-0 stand-in disconnects first"
        );
        assert_eq!(
            (deliveries[1].current, deliveries[1].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        let slot2_device = deliveries[1].device;
        assert_ne!(slot2_device, slot0_device);
        assert!(!s.known_connected.contains_key(&FALLBACK_KEY));
        assert_eq!(s.known_connected.get(&2), Some(&slot2_device));

        // When slot 2 leaves, the stand-in returns as the very same
        // slot-0 device object and id it had before.
        assert!(host.set_xinput_controller(2, None));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 2);
        assert_eq!(deliveries[0].device, slot0_device);
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        assert_eq!(
            (
                deliveries[1].device,
                deliveries[1].current,
                deliveries[1].previous
            ),
            (slot2_device, 0, STATUS_CONNECTED_BOTH)
        );
        assert_eq!(s.devices[&slot0_device].id, slot0_id);
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&slot0_device));
    }

    #[test]
    fn hub_handout_publishes_connected_standin_before_first_poll() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        // No pad and no callback registration: the hand-out alone
        // publishes the connected stand-in synchronously.
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert!(s.fallback_standin, "hand-out adopts the stand-in lifecycle");
        let publication = host
            .xinput_publication_slot(0)
            .expect("stand-in publication exists at hand-out");
        assert!(publication.fallback);
        let device = s
            .known_connected
            .get(&FALLBACK_KEY)
            .copied()
            .expect("stand-in device materialized at hand-out");
        assert_ne!(device, 0);
        assert_eq!(
            s.observed_connected.get(&FALLBACK_KEY),
            Some(&publication.connection),
            "recorded as already observed, so no later poll re-reports it"
        );
        assert_eq!(s.devices.len(), 1);
        let id = s.devices[&device].id;

        // A registration made afterwards must not hear a spurious
        // fresh connect for the pre-published stand-in.
        live_device_registration(&mut s, 1);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(
            s.pending.is_empty() && s.pending_transitions.is_empty(),
            "pre-published stand-in is not a transition"
        );
        // A repeated hand-out (slot-0 QueryInterface) is a no-op for
        // the merged slot-0 identity.
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[&device].id, id);
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&device));

        // The title's first poll — no registration-driven adoption —
        // reads the stand-in on that same device.
        let out = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("reading out allocation");
        let hr = current_reading(&mut s, &host, &mut memory, out, GAMEPAD, 0, &vtables)
            .expect("current reading call succeeds");
        assert_eq!(hr, 0, "connected stand-in reading is handed out");
        let reading = s.readings.values().next().expect("one reading");
        assert_eq!(reading.device, device);
        assert!(reading.publication.expect("gamepad publication").fallback);
    }

    #[test]
    fn hub_handout_with_pad_in_another_slot_defers_standin_until_pad_leaves() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(host.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        live_device_registration(&mut s, 1);
        // Hand-out with a real pad present: lifecycle adopted, but no
        // stand-in publication and no slot-0 device.
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert!(s.fallback_standin);
        assert!(host.xinput_publication_slot(0).is_none());
        assert!(!s.known_connected.contains_key(&FALLBACK_KEY));
        assert!(s.devices.is_empty());
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1, "slot-2 pad connect only");
        let slot2_device = deliveries[0].device;
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        // Repeated hand-outs stay settled (fast path) beside the pad.
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert!(host.xinput_publication_slot(0).is_none());
        assert_eq!(s.devices.len(), 1);

        // The pad leaves: the stand-in returns on its own slot-0
        // device because the hand-out adopted the lifecycle.
        assert!(host.set_xinput_controller(2, None));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 2);
        let standin_device = deliveries[0].device;
        assert_ne!(standin_device, slot2_device);
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (STATUS_CONNECTED_BOTH, 0),
            "stand-in connect first (ascending key)"
        );
        assert_eq!(deliveries[1].device, slot2_device);
        assert_eq!(
            (deliveries[1].current, deliveries[1].previous),
            (0, STATUS_CONNECTED_BOTH)
        );
        assert_eq!(s.known_connected.get(&FALLBACK_KEY), Some(&standin_device));
        assert!(host.xinput_publication_slot(0).expect("stand-in").fallback);
    }

    #[test]
    fn settled_handout_is_o1_and_collection_withdraws_superseded_standin() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        live_device_registration(&mut s, 1);
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        let device = s.known_connected[&FALLBACK_KEY];
        assert!(s.standin_settled, "first hand-out settles the lifecycle");

        // A pad in another slot supersedes the stand-in. A repeated
        // hand-out is the O(1) settled bool test — it performs no
        // host scan, so the (transient) stand-in publication is
        // withdrawn by the next collection poll instead (host tick
        // or phoenix entry, whichever comes first), which also
        // leaves the known/observed keys for the disconnect diff.
        assert!(host.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert!(s.standin_settled, "settled hand-out stays a bool test");
        assert!(
            host.xinput_publication_slot(0).is_some(),
            "withdrawal is collection's job, not the per-poll check's"
        );
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(
            host.xinput_publication_slot(0).is_none(),
            "collection withdrew the superseded stand-in"
        );
        assert!(!s.standin_settled, "collection unsettled the lifecycle");
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        assert!(s.standin_settled, "next hand-out re-settles once");
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 2);
        assert_eq!(deliveries[0].device, device);
        assert_eq!(
            (deliveries[0].current, deliveries[0].previous),
            (0, STATUS_CONNECTED_BOTH),
            "slot-0 stand-in disconnects first"
        );
        assert_eq!(
            (deliveries[1].current, deliveries[1].previous),
            (STATUS_CONNECTED_BOTH, 0)
        );
        assert!(!s.known_connected.contains_key(&FALLBACK_KEY));
    }

    #[test]
    fn gameinput_create_publishes_the_connected_standin_synchronously() {
        use crate::services::MockClock;
        let host = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register(&mut registry, &host);
        let mut memory = GuestMemory::new();
        let out = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("GameInputCreate out allocation");
        // The plain GameInputCreate handler (the phoenix entry
        // covers only the input-object slots): publication must be
        // done by the time it returns, before any poll can run.
        let service = registry
            .resolve(
                DLL,
                &crate::import_table::ImportName::Name("GameInputCreate".to_owned()),
            )
            .expect("GameInputCreate service");
        let mut cpu = CpuState::default();
        let args = Win64Args {
            rcx: out,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let hr = (service.handler)(&args, &mut cpu, &mut memory).expect("create succeeds");
        assert_eq!(hr, 0);
        let object = memory.read_u64(out).expect("input object pointer");
        assert_ne!(object, 0, "input object handed out");
        let publication = host
            .xinput_publication_slot(0)
            .expect("stand-in published synchronously at GameInputCreate");
        assert!(publication.fallback);
        assert_eq!(publication.connection.slot(), 0);

        // The very first any-device poll through the plain
        // InputGetCurrentReading handler finds the connected pad.
        let reading_out = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("reading out allocation");
        let reading_service = registry
            .resolve(
                PRIVATE,
                &crate::import_table::ImportName::Name("InputGetCurrentReading".to_owned()),
            )
            .expect("InputGetCurrentReading service");
        let args = Win64Args {
            rcx: object,
            rdx: u64::from(GAMEPAD),
            r8: 0,
            r9: reading_out,
            rsp: 0,
        };
        let hr =
            (reading_service.handler)(&args, &mut cpu, &mut memory).expect("first poll succeeds");
        assert_eq!(hr, 0);
        assert_ne!(memory.read_u64(reading_out).unwrap(), 0);
    }

    fn callback_reg(slot: u8, kind: u32) -> CallbackReg {
        CallbackReg {
            slot,
            callback: 0x1000,
            context: 0x1234,
            stopped: false,
            device: 0,
            kind,
            status: 0,
            last_reading_ordinal: [0; 4],
            last_keyboard_seq: 0,
        }
    }

    #[test]
    fn reading_callbacks_fire_on_state_change_only() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.callbacks.insert(7, callback_reg(8, GAMEPAD));
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        let standin_device = s.known_connected[&FALLBACK_KEY];
        let standin = host.xinput_publication_slot(0).expect("stand-in");

        // First collection observes the stand-in publication: one
        // reading delivery carrying a live reading object on the
        // merged slot-0 device, v0 reading-callback argument order.
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        let first = &deliveries[0];
        assert_eq!(first.kind, DeliveryKind::Reading);
        assert_eq!(first.token, 7);
        assert_eq!(first.context, 0x1234);
        assert_eq!(first.current, 0, "no overrun");
        assert_eq!(
            delivery_args(first),
            [7, 0x1234, first.device, 0],
            "(token, context, reading, hasOverrun)"
        );
        assert_eq!(delivery_stack(first), [0, 0]);
        let reading = &s.readings[&first.device];
        assert_eq!(reading.device, standin_device);
        assert_eq!(reading.seq, standin.ordinal);
        assert!(reading.publication.expect("gamepad").fallback);

        // Unchanged state: no second delivery (and no new reading
        // object allocated for one).
        let readings_before = s.readings.len();
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty());
        assert_eq!(s.readings.len(), readings_before);

        // A real pad state change on slot 0 (merged device, new
        // ordinal) delivers exactly one more reading.
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].kind, DeliveryKind::Reading);
        let reading = &s.readings[&deliveries[0].device];
        assert_eq!(reading.device, standin_device, "merged slot-0 device");
        let publication = reading.publication.expect("gamepad publication");
        assert!(!publication.fallback);
        assert_eq!(publication.gamepad.buttons, 0x1000);
        assert!(publication.ordinal > standin.ordinal);
        assert_eq!(
            s.callbacks[&7].last_reading_ordinal[0], publication.ordinal,
            "dedup watermark advanced"
        );

        // Stopped registrations receive nothing on further changes.
        s.callbacks.get_mut(&7).expect("registration").stopped = true;
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x2000,
                ..XInputControllerState::default()
            })
        ));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty());
    }

    #[test]
    fn keyboard_reading_callbacks_fire_on_key_change_only() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.callbacks.insert(5, callback_reg(8, KEYBOARD));
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000, // A -> Return + Space
                ..XInputControllerState::default()
            })
        ));
        let first_snapshot = s.keyboard_snapshot(&host);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].kind, DeliveryKind::Reading);
        assert_eq!(deliveries[0].token, 5);
        let reading = &s.readings[&deliveries[0].device];
        assert_eq!(reading.kind, KEYBOARD);
        assert_eq!(reading.seq, first_snapshot.seq);
        assert_eq!(reading.keys.len(), 2);

        // Unchanged keys: snapshot queues nothing new.
        let _ = s.keyboard_snapshot(&host);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty());

        // A different key set delivers once more.
        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x2000, // B -> Backspace
                ..XInputControllerState::default()
            })
        ));
        let second_snapshot = s.keyboard_snapshot(&host);
        assert!(second_snapshot.seq > first_snapshot.seq);
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        let reading = &s.readings[&deliveries[0].device];
        assert_eq!(reading.seq, second_snapshot.seq);
        assert_eq!(reading.keys.len(), 1);
    }

    #[test]
    fn guide_callbacks_fire_on_press_and_release_edges_only() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        let mut s = InputState::default();
        s.callbacks.insert(9, callback_reg(10, 0));
        publish_standin_on_hub_handout(&mut s, &host, &mut memory, &vtables);
        let device = s.known_connected[&FALLBACK_KEY];
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty(), "no edge on the neutral stand-in");

        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: GUIDE_BUTTON_BIT | 0x1000,
                ..XInputControllerState::default()
            })
        ));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        let press = &deliveries[0];
        assert_eq!(press.kind, DeliveryKind::Guide);
        assert_eq!(press.device, device);
        assert_eq!(press.current, 1, "pressed flag on the stack");
        assert_eq!(
            delivery_args(press),
            [9, 0x1234, device, press.timestamp],
            "(token, context, device, timestamp)"
        );
        assert_eq!(delivery_stack(press), [1, 0]);

        poll_transitions(&mut s, &host, &mut memory, &vtables);
        assert!(s.pending.is_empty(), "held guide button is not an edge");

        assert!(host.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        poll_transitions(&mut s, &host, &mut memory, &vtables);
        let deliveries = drain_pending(&mut s);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].kind, DeliveryKind::Guide);
        assert_eq!(deliveries[0].current, 0, "release edge");
        assert_eq!(deliveries[0].device, device, "merged slot-0 device");
    }

    #[test]
    fn layout_registration_queues_the_initial_layout_notification() {
        use crate::services::MockClock;
        let host = ServicesState::new(Arc::new(MockClock::new(0)));
        let vtables = zero_vtables();
        let mut memory = GuestMemory::new();
        // Callback must be fetchable instruction bytes: map an RWX
        // region (same harness as the enumeration test).
        let callback = 0x10_0000u64;
        memory
            .map_region(
                callback,
                0x1000,
                crate::memory::MemoryPermissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .expect("callback region");
        memory
            .write_bytes(callback, &[0xc3])
            .expect("callback byte");
        let token = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
            .expect("token allocation");
        let stack = memory
            .map_heap_allocation(PROCESS_HEAP, 0x80)
            .expect("stack allocation");
        // Slot-11 layout: rdx = any device, r8 = context,
        // r9 = callback; stack arg4 (rsp+40) = token output.
        memory.write_u64(stack + 40, token).unwrap();
        let args = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0x5678,
            r9: callback,
            rsp: stack,
        };
        let mut s = InputState::default();
        let (hr, deliveries, _) =
            register_callback_inner(&mut s, &host, &mut memory, 11, &args, &vtables)
                .expect("registration succeeds");
        assert_eq!(hr, 0);
        assert_eq!(memory.read_u64(token).unwrap(), 1, "first token issued");
        assert_eq!(s.callbacks[&1].slot, 11);
        assert!(deliveries.is_empty(), "layout work rides the pending queue");
        assert_eq!(s.pending.len(), 1);
        let delivery = &s.pending[0];
        assert_eq!(delivery.kind, DeliveryKind::Layout);
        assert_eq!(delivery.token, 1);
        assert_eq!(delivery.context, 0x5678);
        assert_eq!(delivery.current, u64::from(KEYBOARD_LAYOUT));
        assert_eq!(delivery.previous, 0);
        assert_eq!(
            delivery_stack(delivery),
            [u64::from(KEYBOARD_LAYOUT), 0],
            "(currentLayout, previousLayout) on the stack"
        );
        let keyboard = s
            .devices
            .iter()
            .find(|(_, device)| device.kind == DeviceKind::Keyboard)
            .map(|(&address, _)| address)
            .expect("keyboard device materialized");
        assert_eq!(delivery.device, keyboard);
        assert_eq!(
            delivery_args(delivery),
            [1, 0x5678, keyboard, delivery.timestamp]
        );
    }
}
