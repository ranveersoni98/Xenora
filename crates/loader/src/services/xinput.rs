// SPDX-License-Identifier: GPL-3.0-or-later

//! A bounded XInput controller-state surface.
//!
//! Hosts may supply explicit controller snapshots to [`ServicesState`]. This
//! module only serializes those snapshots in the public XInput layout; it does
//! not detect physical controllers or hotplugging by itself.

use super::ServicesState;
use crate::import_table::ImportName;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const ERROR_BAD_ARGUMENTS: u32 = 160;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
const ERROR_EMPTY: u32 = 4306;
const XUSER_MAX_COUNT: u32 = 4;
const XUSER_INDEX_ANY: u32 = 0xff;
/// Per-slot reading-history retention is count-bounded only: the
/// newest this many publications per slot are kept, regardless of how
/// old they are. There is no time-based expiry, so a guest holding a
/// reading across a long idle screen can still walk adjacent/temporal
/// from it until enough newer publications evict it by count.
const READING_HISTORY_PER_SLOT: usize = 128;
const XINPUT_STATE_BYTES: usize = 16;
const XINPUT_KEYSTROKE_BYTES: usize = 8;
const XINPUT_CAPABILITIES_BYTES: usize = 20;
const XINPUT_BATTERY_INFORMATION_BYTES: usize = 2;
const GUID_BYTES: usize = 16;
const XINPUT_FLAG_GAMEPAD: u32 = 0x0001;
const XINPUT_GAMEPAD_BUTTON_MASK: u16 = 0xf3ff;
const XINPUT_GAMEPAD_GUIDE: u16 = 0x0400;
const XINPUT_CAPS_FFB_SUPPORTED: u16 = 0x0001;
const XINPUT_DEVTYPE_GAMEPAD: u8 = 0x01;
const XINPUT_DEVSUBTYPE_GAMEPAD: u8 = 0x01;
const BATTERY_DEVTYPE_GAMEPAD: u32 = 0;
const BATTERY_DEVTYPE_HEADSET: u32 = 1;
const BATTERY_TYPE_DISCONNECTED: u8 = 0;
const BATTERY_TYPE_UNKNOWN: u8 = 0xff;
const BATTERY_LEVEL_EMPTY: u8 = 0;
const BATTERY_LEVEL_LOW: u8 = 1;
const BATTERY_LEVEL_MEDIUM: u8 = 2;
const BATTERY_LEVEL_FULL: u8 = 3;
#[cfg(test)]
const MODULES: [&str; 4] = [
    "xinput1_3.dll",
    "xinput1_4.dll",
    "xinput9_1_0.dll",
    "xinputuap.dll",
];

/// One host-supplied controller snapshot in documented XInput units.
///
/// `buttons` uses the public XInput bit assignments, triggers are 0 through
/// 255 and thumb axes are signed values from -32768 through 32767. No deadzone
/// processing is applied here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XInputControllerState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

/// Host evidence about a controller battery. Apple GameController exposes no
/// battery chemistry, so this state is intentionally charge evidence rather
/// than an XInput battery type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XInputBatteryChargeState {
    #[default]
    Unknown,
    Discharging,
    Charging,
    Full,
}

/// Battery metadata supplied by the host for one controller. `level_percent`
/// is `None` when the host exposes a battery object but no trustworthy level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XInputBatteryState {
    pub charge_state: XInputBatteryChargeState,
    pub level_percent: Option<u8>,
}

#[derive(Clone, Copy, Default)]
struct Slot {
    connected: bool,
    connection_generation: u64,
    packet_number: u32,
    state: XInputControllerState,
    published_at_us: u64,
    publication_ordinal: u64,
    /// Highest publication ordinal handed to the guest by a successful
    /// read (`XInputGetState` / GameInput gamepad readings) for this
    /// slot. `0` means never read: publication ordinals start at 1.
    /// Monotonic per slot — a backward temporal/adjacent GameInput
    /// walk to an older reading never moves it backwards, and a
    /// disconnect does not reset it (the next publication carries a
    /// higher ordinal, so a stale ack still reads as unread). The
    /// 128-per-slot publication history is unaffected.
    last_read_ordinal: u64,
    vibration_sequence: u32,
    vibration_supported: bool,
    battery: Option<XInputBatteryState>,
    left_motor: u16,
    right_motor: u16,
}

/// Who is driving a slot publication, for fallback stand-in eligibility
/// (see `Slots::fallback_active`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ControllerDrive {
    /// A public host setter call. A `Some` that changes the slot state
    /// replaces any fallback stand-in on that slot; a `None` against a
    /// slot currently driven by the stand-in is ignored (the stand-in
    /// is sticky once adopted), and a `None` against a real publication
    /// disconnects it without suppressing later re-adoption.
    Explicit,
    /// The GameInput fallback stand-in publication.
    Fallback,
    /// Withdraw a fallback publication (the GameInput layer calls this
    /// when a real pad supersedes the stand-in) so the stand-in can be
    /// re-adopted once the last real pad disconnects again.
    ClearFallback,
}

/// Identity of one uninterrupted host publication to a controller slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct XInputConnection {
    slot: usize,
    generation: u64,
}

impl XInputConnection {
    pub(super) fn slot(self) -> usize {
        self.slot
    }
}

/// Whether a history/current entry belongs to `connection`'s walk.
/// Slot 0 is the merged always-present device (fallback stand-in and
/// real pad are one device across source swaps), so for slot 0 any
/// generation of the slot matches: temporal/adjacent walks cross a
/// stand-in↔pad swap instead of reporting the device disconnected.
/// Every other slot is generation-exact — a stale connection from a
/// previous episode does not match the reconnected pad's history.
fn connection_entry_matches(entry: XInputConnection, connection: XInputConnection) -> bool {
    entry.slot == connection.slot && (connection.slot == 0 || entry == connection)
}

#[derive(Clone, Copy)]
pub(super) struct XInputPublication {
    pub connection: XInputConnection,
    pub timestamp: u64,
    pub gamepad: XInputControllerState,
    pub(super) ordinal: u64,
    /// True when this publication is the GameInput fallback stand-in
    /// (a neutral slot-0 pad published by `xinput_ensure_fallback_publication`
    /// rather than by a host controller publisher).
    pub(super) fallback: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum XInputHistoryError {
    Disconnected,
    ReferenceTooOld,
}

#[derive(Default)]
pub(crate) struct Slots {
    controllers: [Slot; 4],
    history: [VecDeque<XInputPublication>; 4],
    last_ordinal: u64,
    /// Slot is currently driven by the GameInput fallback stand-in.
    /// Sticky once adopted: only a real `Some` publication that changes
    /// slot 0's state, or an explicit internal clear (the GameInput
    /// layer withdraws the stand-in when a real pad in any slot
    /// supersedes it), ends it. A host `None` republication — the shape
    /// an `auto`-mode poll thread that republishes every slot each tick
    /// historically sent for "no physical pad" — must not withdraw it
    /// or suppress re-adoption forever; see `set_xinput_controller_inner`.
    fallback_active: [bool; 4],
}

impl Slots {
    fn publication(&self, index: usize) -> Option<XInputPublication> {
        let slot = &self.controllers[index];
        slot.connected.then_some(XInputPublication {
            connection: XInputConnection {
                slot: index,
                generation: slot.connection_generation,
            },
            timestamp: slot.published_at_us,
            gamepad: slot.state,
            ordinal: slot.publication_ordinal,
            fallback: self.fallback_active[index],
        })
    }

    fn mark_published(&mut self, index: usize, timestamp: u64, ordinal: u64) {
        self.last_ordinal = ordinal;
        self.controllers[index].published_at_us = timestamp;
        self.controllers[index].publication_ordinal = ordinal;
        let publication = self
            .publication(index)
            .expect("a published slot is connected");
        let history = &mut self.history[index];
        // Count-bounded retention only (no time expiry): a guest that
        // walks adjacent readings after minutes on an idle screen must
        // still find its reference reading.
        if history.len() == READING_HISTORY_PER_SLOT {
            history.pop_front();
        }
        history.push_back(publication);
    }

    /// Record that the guest successfully read the publication with
    /// `ordinal` on `index`: advance the slot's read ack to at least
    /// that ordinal. Never moves backwards (see `Slot::last_read_ordinal`).
    fn mark_read(&mut self, index: usize, ordinal: u64) {
        let slot = &mut self.controllers[index];
        slot.last_read_ordinal = slot.last_read_ordinal.max(ordinal);
    }

    fn last_read_ordinal(&self, index: usize) -> u64 {
        self.controllers[index].last_read_ordinal
    }

    /// `(current publication ordinal, last-read ordinal)` for a slot,
    /// taken under one lock so the pair is consistent: the current
    /// ordinal is `0` while the slot is disconnected (never published
    /// counts as disconnected), while the read ack keeps its persisted
    /// value across a disconnect.
    fn ordinals(&self, index: usize) -> (u64, u64) {
        let slot = &self.controllers[index];
        (
            if slot.connected {
                slot.publication_ordinal
            } else {
                0
            },
            slot.last_read_ordinal,
        )
    }
}

impl Slot {
    fn set(
        &mut self,
        next: Option<XInputControllerState>,
        vibration_supported: bool,
        battery: Option<XInputBatteryState>,
        changed: bool,
    ) {
        match next {
            None => {
                self.connected = false;
                self.vibration_supported = false;
                self.left_motor = 0;
                self.right_motor = 0;
                self.vibration_sequence = 0;
                self.battery = None;
            }
            Some(state) => {
                if changed {
                    self.packet_number = self.packet_number.wrapping_add(1);
                    self.state = state;
                }
                self.connected = true;
                self.vibration_supported = vibration_supported;
                self.battery = battery;
            }
        }
    }

    fn get(&self) -> Option<(u32, XInputControllerState)> {
        self.connected.then_some((self.packet_number, self.state))
    }
}

impl ServicesState {
    /// Read a specific connection or the most recent connected publication.
    /// The connection and snapshot are checked under the same lock.
    /// Current publication for a slot regardless of connection
    /// generation (GameInput device identity is slot-stable).
    pub(super) fn xinput_publication_slot(&self, slot: usize) -> Option<XInputPublication> {
        self.xinput.lock().unwrap().publication(slot)
    }

    pub(super) fn xinput_publication(
        &self,
        connection: Option<XInputConnection>,
    ) -> Option<XInputPublication> {
        let slots = self.xinput.lock().unwrap();
        if let Some(connection) = connection {
            return slots
                .publication(connection.slot)
                .filter(|publication| publication.connection == connection);
        }
        (0..slots.controllers.len())
            .filter_map(|index| slots.publication(index))
            .max_by_key(|publication| publication.ordinal)
    }

    /// Every currently connected slot publication, in slot order.
    /// GameInput device enumeration and connect/disconnect transition
    /// diffs iterate this list; the fallback stand-in, when active, is
    /// the slot-0 entry flagged `fallback`.
    pub(super) fn xinput_publications(&self) -> Vec<XInputPublication> {
        let slots = self.xinput.lock().unwrap();
        (0..slots.controllers.len())
            .filter_map(|index| slots.publication(index))
            .collect()
    }

    /// Publish the neutral fallback stand-in gamepad on slot 0 when no
    /// controller publication exists in any slot. Returns the slot-0
    /// publication when the fallback is (now) the connected publication,
    /// `None` while any real publication exists. Mirrors the reference
    /// emulator's "fallback connected iff no pad" rule (one-pad
    /// semantics): once adopted the stand-in is sticky — it stays until
    /// a real pad publication replaces slot 0 (or the GameInput layer
    /// clears it because a real pad in another slot superseded it) —
    /// and it is re-adopted by the next call after the last real pad
    /// disconnects, whatever host drives came before. Host history
    /// never suppresses it permanently: an earlier host `None` (for
    /// example an `auto`-mode poll tick racing ahead of GameInput
    /// registration) is not a forever-disconnect.
    pub(super) fn xinput_ensure_fallback_publication(&self) -> Option<XInputPublication> {
        {
            let slots = self.xinput.lock().unwrap();
            if slots.fallback_active[0] {
                return slots.publication(0);
            }
            if slots.controllers.iter().any(|slot| slot.connected) {
                return None;
            }
        }
        self.set_xinput_controller_inner(
            0,
            Some(XInputControllerState::default()),
            false,
            None,
            ControllerDrive::Fallback,
        );
        self.xinput.lock().unwrap().publication(0)
    }

    /// Withdraw the fallback stand-in publication, so the stand-in can
    /// return when the last real pad disconnects. The GameInput layer
    /// calls this only when a real pad publication exists (which blocks
    /// re-adoption in `xinput_ensure_fallback_publication` until that
    /// pad disconnects); it is never a mid-session withdrawal path on
    /// its own. A no-op when slot 0 is not fallback-driven.
    pub(super) fn xinput_clear_fallback_publication(&self) {
        if self.xinput.lock().unwrap().fallback_active[0] {
            self.set_xinput_controller_inner(0, None, false, None, ControllerDrive::ClearFallback);
        }
    }

    /// Latest publication at or before `time_us` for a connection (or
    /// any connection when None), searching retained reading history.
    /// `time_us` is in the same units as publication timestamps and as
    /// the values `InputGetCurrentTimestamp` returns
    /// (`performance_count() / 10`, i.e. microseconds): guests pass such
    /// a timestamp back unchanged, so no conversion happens here.
    pub(super) fn xinput_temporal_publication(
        &self,
        connection: Option<XInputConnection>,
        time_us: u64,
    ) -> Option<XInputPublication> {
        let slots = self.xinput.lock().unwrap();
        let mut best: Option<XInputPublication> = None;
        for (index, history) in slots.history.iter().enumerate() {
            if connection.is_some_and(|c| c.slot != index) {
                continue;
            }
            for entry in history.iter().chain(slots.publication(index).iter()) {
                if entry.timestamp > time_us {
                    continue;
                }
                if connection.is_some_and(|c| !connection_entry_matches(entry.connection, c)) {
                    continue;
                }
                if best.is_none_or(|b| (entry.timestamp, entry.ordinal) > (b.timestamp, b.ordinal))
                {
                    best = Some(*entry);
                }
            }
        }
        best
    }

    pub(super) fn xinput_adjacent_publication(
        &self,
        reference: XInputPublication,
        connection: Option<XInputConnection>,
        next: bool,
    ) -> Result<Option<XInputPublication>, XInputHistoryError> {
        let slots = self.xinput.lock().unwrap();
        if let Some(connection) = connection
            && slots
                .publication(connection.slot)
                .is_none_or(|current| !connection_entry_matches(current.connection, connection))
        {
            return Err(XInputHistoryError::Disconnected);
        }

        if !slots.history[reference.connection.slot]
            .iter()
            .any(|entry| entry.ordinal == reference.ordinal)
        {
            return Err(XInputHistoryError::ReferenceTooOld);
        }

        let candidates = slots.history.iter().flatten().copied().filter(|entry| {
            connection
                .is_none_or(|connection| connection_entry_matches(entry.connection, connection))
        });
        Ok(if next {
            candidates
                .filter(|entry| entry.ordinal > reference.ordinal)
                .min_by_key(|entry| entry.ordinal)
        } else {
            candidates
                .filter(|entry| entry.ordinal < reference.ordinal)
                .max_by_key(|entry| entry.ordinal)
        })
    }

    /// The highest publication ordinal the guest has actually read
    /// (acknowledged) for `slot` through a successful `XInputGetState`
    /// (including the ordinal-100 `GetStateEx` form) or a successful
    /// GameInput gamepad reading handed out by `publish_reading`
    /// (`GetCurrentReading`, and the next/previous/temporal walks that
    /// share it). Publication alone does not advance it: it stays at
    /// the previously read ordinal when a changed snapshot is
    /// published, until the guest reads again, and an unchanged
    /// republication carries the same publication ordinal, so the ack
    /// does not change either. It never moves backwards on a walk to
    /// an older reading, and it persists across a disconnect (the next
    /// publication's higher ordinal then shows as unread).
    ///
    /// `0` means the guest has never successfully read this slot (the
    /// first publication ordinal is 1) and is also returned for a slot
    /// index outside the documented 0..4 range. Keyboard GameInput
    /// readings carry no slot and do not advance any slot's ack.
    pub fn last_read_ordinal(&self, slot: u32) -> u64 {
        if slot >= XUSER_MAX_COUNT {
            return 0;
        }
        self.xinput.lock().unwrap().last_read_ordinal(slot as usize)
    }

    /// Alias for [`ServicesState::last_read_ordinal`] matching the
    /// `xinput_*` prefix of the other host-side slot accessors
    /// (`xinput_vibration`, `set_xinput_controller`).
    pub fn xinput_last_read_ordinal(&self, slot: u32) -> u64 {
        self.last_read_ordinal(slot)
    }

    /// The slot's `(current publication ordinal, last-read ordinal)`
    /// pair, read atomically under the slot lock. Hosts that publish
    /// scripted/synthetic presses (the CLI controller poll thread)
    /// use the pair to hold a press published down until the guest's
    /// read ack reaches the ordinal of the publication that carried
    /// the press (`last_read >= current` at capture, and thereafter
    /// `last_read >= captured current`), instead of guessing a fixed
    /// hold window. The current ordinal is `0` while the slot is
    /// disconnected, so a caller must not treat `0` as captured.
    /// Out-of-range slots return `(0, 0)`. See
    /// [`ServicesState::last_read_ordinal`] for ack semantics.
    /// O(1) and allocation-free (one lock, two integer reads), so
    /// poll threads may sample it every tick.
    pub fn xinput_ordinals(&self, slot: u32) -> (u64, u64) {
        if slot >= XUSER_MAX_COUNT {
            return (0, 0);
        }
        self.xinput.lock().unwrap().ordinals(slot as usize)
    }

    /// Record a successful guest read of publication `ordinal` on
    /// `slot` (a usize slot index, as used by `XInputPublication`).
    /// GameInput's `publish_reading` calls this once the reading has
    /// been handed to the guest; `XInputGetState` records through
    /// `Slots::mark_read` directly after its write succeeds.
    pub(super) fn xinput_mark_read(&self, slot: usize, ordinal: u64) {
        if slot as u32 >= XUSER_MAX_COUNT {
            return;
        }
        self.xinput.lock().unwrap().mark_read(slot, ordinal);
    }

    /// Read the latest vibration command accepted for a slot. The sequence
    /// increments for every accepted command, including repeated motor values.
    pub fn xinput_vibration(&self, index: u32) -> Option<(u32, u16, u16, bool)> {
        if index >= XUSER_MAX_COUNT {
            return None;
        }
        let slot = &self.xinput.lock().unwrap().controllers[index as usize];
        slot.connected.then_some((
            slot.vibration_sequence,
            slot.left_motor,
            slot.right_motor,
            self.xinput_input_enabled(),
        ))
    }

    /// Replace a user slot's explicit controller snapshot. `None` disconnects
    /// the slot. Returns false for an index outside the documented 0..4 range.
    /// Physical controller discovery is the host's responsibility.
    pub fn set_xinput_controller(&self, index: u32, state: Option<XInputControllerState>) -> bool {
        self.set_xinput_controller_with_vibration(index, state, false)
    }

    /// Replace a user slot and atomically update whether the host reports a
    /// vibration output path for that controller. The support bit is host
    /// capability metadata, not evidence that a physical pulse was observed.
    pub fn set_xinput_controller_with_vibration(
        &self,
        index: u32,
        state: Option<XInputControllerState>,
        vibration_supported: bool,
    ) -> bool {
        if index >= XUSER_MAX_COUNT {
            return false;
        }
        self.set_xinput_controller_with_details(index, state, vibration_supported, None)
    }

    /// Replace a user slot and atomically update vibration capability plus
    /// battery metadata under the same slot lock. `None` battery metadata means
    /// the host exposed no battery object; an object with unknown state or
    /// level remains explicit inside `Some`.
    pub fn set_xinput_controller_with_details(
        &self,
        index: u32,
        state: Option<XInputControllerState>,
        vibration_supported: bool,
        battery: Option<XInputBatteryState>,
    ) -> bool {
        self.set_xinput_controller_inner(
            index,
            state,
            vibration_supported,
            battery,
            ControllerDrive::Explicit,
        )
    }

    fn set_xinput_controller_inner(
        &self,
        index: u32,
        state: Option<XInputControllerState>,
        vibration_supported: bool,
        battery: Option<XInputBatteryState>,
        drive: ControllerDrive,
    ) -> bool {
        if index >= XUSER_MAX_COUNT {
            return false;
        }
        let mut slots = self.xinput.lock().unwrap();
        let index = index as usize;
        let slot = &slots.controllers[index];
        let changed = state.is_some_and(|state| !slot.connected || slot.state != state);
        let ordinal = if changed {
            let Some(ordinal) = slots.last_ordinal.checked_add(1) else {
                return false;
            };
            ordinal
        } else {
            slots.last_ordinal
        };
        match drive {
            ControllerDrive::Explicit => {
                if state.is_none() && slots.fallback_active[index] {
                    // Sticky stand-in: a host `None` republication (the
                    // `auto`-mode tick shape for "no physical pad")
                    // racing an adopted fallback must not withdraw it.
                    // Ignore the disconnect entirely — connection,
                    // state, metadata and history all stay as published.
                    return true;
                }
                if changed {
                    // A real publication that changes this slot's state
                    // replaces any stand-in. An unchanged republication
                    // (for example the CLI `auto` thread re-publishing
                    // the neutral stand-in state every tick) keeps the
                    // fallback flag, so the stand-in identity survives
                    // byte-identical republishes.
                    slots.fallback_active[index] = false;
                }
            }
            ControllerDrive::Fallback => {
                slots.fallback_active[index] = true;
            }
            ControllerDrive::ClearFallback => {
                slots.fallback_active[index] = false;
            }
        }
        let slot = &mut slots.controllers[index];
        if state.is_some() && !slot.connected {
            let Some(generation) = slot.connection_generation.checked_add(1) else {
                return false;
            };
            slot.connection_generation = generation;
        }
        slot.set(state, vibration_supported, battery, changed);
        if changed {
            slots.mark_published(index, self.clock.performance_count() / 10, ordinal);
        }
        true
    }
}

fn serialize(packet: u32, state: XInputControllerState) -> [u8; XINPUT_STATE_BYTES] {
    let mut bytes = [0; XINPUT_STATE_BYTES];
    bytes[0..4].copy_from_slice(&packet.to_le_bytes());
    bytes[4..6].copy_from_slice(&state.buttons.to_le_bytes());
    bytes[6] = state.left_trigger;
    bytes[7] = state.right_trigger;
    for (place, value) in bytes[8..16].as_chunks_mut::<2>().0.iter_mut().zip([
        state.left_x,
        state.left_y,
        state.right_x,
        state.right_y,
    ]) {
        *place = value.to_le_bytes();
    }
    bytes
}

/// Serialize the capabilities of Xenora's virtual XInput gamepad surface. The
/// surface accepts every documented standard input field at full resolution.
/// Vibration capability bits and motor resolution are reported only when the
/// host explicitly reports a haptic output path for the slot.
fn serialize_virtual_capabilities(vibration_supported: bool) -> [u8; XINPUT_CAPABILITIES_BYTES] {
    let mut bytes = [0; XINPUT_CAPABILITIES_BYTES];
    bytes[0] = XINPUT_DEVTYPE_GAMEPAD;
    bytes[1] = XINPUT_DEVSUBTYPE_GAMEPAD;
    if vibration_supported {
        bytes[2..4].copy_from_slice(&XINPUT_CAPS_FFB_SUPPORTED.to_le_bytes());
        bytes[16..18].copy_from_slice(&u16::MAX.to_le_bytes());
        bytes[18..20].copy_from_slice(&u16::MAX.to_le_bytes());
    }
    bytes[4..6].copy_from_slice(&XINPUT_GAMEPAD_BUTTON_MASK.to_le_bytes());
    bytes[6] = u8::MAX;
    bytes[7] = u8::MAX;
    for place in bytes[8..16].as_chunks_mut::<2>().0.iter_mut() {
        *place = i16::MAX.to_le_bytes();
    }
    bytes
}

fn get_state(
    slots: &Mutex<Slots>,
    enabled: bool,
    include_guide: bool,
    index: u32,
    output: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if index >= XUSER_MAX_COUNT || output == 0 || !memory.can_write(output, XINPUT_STATE_BYTES) {
        return ERROR_BAD_ARGUMENTS;
    }
    let (packet, state, read_ordinal) = {
        let slots = slots.lock().unwrap();
        let slot = &slots.controllers[index as usize];
        let Some((packet, state)) = slot.get() else {
            return ERROR_DEVICE_NOT_CONNECTED;
        };
        // Capture the publication ordinal under the same lock as the
        // snapshot, so the read ack below names exactly the
        // publication the guest was handed — never a newer one a
        // racing host publication may install before the write.
        (packet, state, slot.publication_ordinal)
    };
    // Microsoft documents neutral gamepad data while disabled but does not
    // define the packet number. Xenora chooses zero because the visible state
    // is constant in that mode; this boundary is documented, not Windows
    // comparison evidence.
    let (packet, mut state) = if enabled {
        (packet, state)
    } else {
        (0, XInputControllerState::default())
    };
    if !include_guide {
        state.buttons &= !XINPUT_GAMEPAD_GUIDE;
    }
    if memory
        .write_bytes(output, &serialize(packet, state))
        .is_err()
    {
        return ERROR_BAD_ARGUMENTS;
    }
    // The guest now holds this publication: acknowledge it (including
    // the guide-masked and disabled-neutralized views, which are
    // still reads of this publication). A failed write above, a
    // disconnected slot, or rejected arguments never reach here.
    slots
        .lock()
        .unwrap()
        .mark_read(index as usize, read_ordinal);
    0
}

fn set_state(slots: &Mutex<Slots>, index: u32, input: u64, memory: &mut GuestMemory) -> u32 {
    if index >= XUSER_MAX_COUNT || input == 0 {
        return ERROR_BAD_ARGUMENTS;
    }
    let mut slots = slots.lock().unwrap();
    let slot = &mut slots.controllers[index as usize];
    if !slot.connected {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    let mut bytes = [0; 4];
    if memory.read_bytes(input, &mut bytes).is_err() {
        return ERROR_BAD_ARGUMENTS;
    }
    slot.left_motor = u16::from_le_bytes([bytes[0], bytes[1]]);
    slot.right_motor = u16::from_le_bytes([bytes[2], bytes[3]]);
    slot.vibration_sequence = slot.vibration_sequence.wrapping_add(1);
    0
}

fn get_keystroke(
    slots: &Mutex<Slots>,
    index: u32,
    reserved: u32,
    output: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if (index >= XUSER_MAX_COUNT && index != XUSER_INDEX_ANY)
        || reserved != 0
        || output == 0
        || !memory.can_write(output, XINPUT_KEYSTROKE_BYTES)
    {
        return ERROR_BAD_ARGUMENTS;
    }
    let slots = slots.lock().unwrap();
    let connected = if index == XUSER_INDEX_ANY {
        slots.controllers.iter().any(|slot| slot.connected)
    } else {
        slots.controllers[index as usize].connected
    };
    if !connected {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // Xenora has no host keystroke-event source yet. Returning the documented
    // empty result is honest; fabricating a neutral key event would not be.
    ERROR_EMPTY
}

fn audio_id_plan(
    buffer: u64,
    count_pointer: u64,
    memory: &GuestMemory,
) -> Result<Option<(u64, u64, bool)>, ()> {
    if count_pointer == 0 {
        return Ok(None);
    }
    if !memory.can_write(count_pointer, 4) {
        return Err(());
    }
    let count = memory.read_u32(count_pointer).map_err(|_| ())?;
    if count != 0 && (buffer == 0 || !memory.can_write(buffer, 2)) {
        return Err(());
    }
    Ok(Some((count_pointer, buffer, count != 0)))
}

fn get_audio_device_ids(
    slots: &Mutex<Slots>,
    index: u32,
    render_buffer: u64,
    render_count: u64,
    capture_buffer: u64,
    capture_count: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if index >= XUSER_MAX_COUNT {
        return ERROR_BAD_ARGUMENTS;
    }
    let Ok(render) = audio_id_plan(render_buffer, render_count, memory) else {
        return ERROR_BAD_ARGUMENTS;
    };
    let Ok(capture) = audio_id_plan(capture_buffer, capture_count, memory) else {
        return ERROR_BAD_ARGUMENTS;
    };
    if !slots.lock().unwrap().controllers[index as usize].connected {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // Xenora has no headset endpoint. The documented empty result is an empty
    // string when the caller supplied capacity and a zero count. Supplying no
    // count pointer leaves the corresponding optional buffer untouched.
    for plan in [render, capture].into_iter().flatten() {
        let (count_pointer, buffer, write_empty_string) = plan;
        if write_empty_string && memory.write_u16(buffer, 0).is_err() {
            return ERROR_BAD_ARGUMENTS;
        }
        if memory.write_u32(count_pointer, 0).is_err() {
            return ERROR_BAD_ARGUMENTS;
        }
    }
    0
}

fn get_dsound_audio_device_guids(
    slots: &Mutex<Slots>,
    index: u32,
    render_output: u64,
    capture_output: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if index >= XUSER_MAX_COUNT
        || render_output == 0
        || capture_output == 0
        || !memory.can_write(render_output, GUID_BYTES)
        || !memory.can_write(capture_output, GUID_BYTES)
    {
        return ERROR_BAD_ARGUMENTS;
    }
    if !slots.lock().unwrap().controllers[index as usize].connected {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // Xenora does not expose an XInput headset endpoint. GUID_NULL is the
    // documented no-headset result and is deliberately not a fabricated audio
    // device identifier.
    if memory.write_bytes(render_output, &[0; GUID_BYTES]).is_err()
        || memory
            .write_bytes(capture_output, &[0; GUID_BYTES])
            .is_err()
    {
        return ERROR_BAD_ARGUMENTS;
    }
    0
}

fn get_battery_information(
    slots: &Mutex<Slots>,
    index: u32,
    device_type: u32,
    output: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if index >= XUSER_MAX_COUNT
        || device_type > BATTERY_DEVTYPE_HEADSET
        || output == 0
        || !memory.can_write(output, XINPUT_BATTERY_INFORMATION_BYTES)
    {
        return ERROR_BAD_ARGUMENTS;
    }
    let slot = slots.lock().unwrap().controllers[index as usize];
    let connected = slot.connected;
    // Xenora does not expose an XInput headset and GameController exposes no
    // battery chemistry, so UNKNOWN remains the only honest battery type even
    // when charge evidence exists. Microsoft says the level is valid only for
    // known wireless battery types. Xenora nevertheless publishes this coarse
    // level beside UNKNOWN as an explicit compatibility policy: it is real host
    // evidence, not a claim about Windows behavior or battery chemistry. When
    // the host has no level, EMPTY means "no valid level", not a drained pack.
    let battery_type = if device_type == BATTERY_DEVTYPE_GAMEPAD && connected {
        BATTERY_TYPE_UNKNOWN
    } else {
        BATTERY_TYPE_DISCONNECTED
    };
    let level = if device_type == BATTERY_DEVTYPE_GAMEPAD && connected {
        match slot.battery.and_then(|battery| battery.level_percent) {
            None => BATTERY_LEVEL_EMPTY,
            Some(0..=10) => BATTERY_LEVEL_EMPTY,
            Some(11..=40) => BATTERY_LEVEL_LOW,
            Some(41..=70) => BATTERY_LEVEL_MEDIUM,
            Some(71..=100) => BATTERY_LEVEL_FULL,
            Some(_) => BATTERY_LEVEL_EMPTY,
        }
    } else {
        BATTERY_LEVEL_EMPTY
    };
    if memory.write_bytes(output, &[battery_type, level]).is_err() {
        return ERROR_BAD_ARGUMENTS;
    }
    0
}

fn get_capabilities(
    slots: &Mutex<Slots>,
    index: u32,
    flags: u32,
    output: u64,
    memory: &mut GuestMemory,
) -> u32 {
    if index >= XUSER_MAX_COUNT
        || flags & !XINPUT_FLAG_GAMEPAD != 0
        || output == 0
        || !memory.can_write(output, XINPUT_CAPABILITIES_BYTES)
    {
        return ERROR_BAD_ARGUMENTS;
    }
    let vibration_supported = {
        let slots = slots.lock().unwrap();
        let slot = &slots.controllers[index as usize];
        if slot.get().is_none() {
            return ERROR_DEVICE_NOT_CONNECTED;
        }
        slot.vibration_supported
    };
    if memory
        .write_bytes(output, &serialize_virtual_capabilities(vibration_supported))
        .is_err()
    {
        return ERROR_BAD_ARGUMENTS;
    }
    0
}

/// Typed catalog handlers. The handwritten ordinal-100 registration below is
/// the one surface the catalog cannot express: it is an undocumented export
/// ordinal with no name. Everything else in the module matrix is generated.
use crate::runtime::{OutPtr, ServiceContext};

pub fn xinput_get_state(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    state: OutPtr<16>,
) -> Result<u32, crate::cpu::ExitReason> {
    // Adopt the neutral fallback stand-in before reading slot 0, like
    // the GameInput hub hand-out does, so a title polling XInput
    // before `GameInputCreate` (or with no controller host at all,
    // the `Off`/headless shape) sees a connected pad instead of
    // ERROR_DEVICE_NOT_CONNECTED. The same argument validation
    // `get_state` performs runs first, so a rejected read publishes
    // nothing; `ensure` itself stays out of the way while any real
    // pad publication exists in any slot.
    if user_index == 0 && state.0 != 0 && context.memory.can_write(state.0, XINPUT_STATE_BYTES) {
        let _ = context.state.xinput_ensure_fallback_publication();
    }
    Ok(get_state(
        &context.state.xinput,
        context.state.xinput_input_enabled(),
        false,
        user_index,
        state.0,
        context.memory,
    ))
}

pub fn xinput_set_state(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    vibration: u64,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(set_state(
        &context.state.xinput,
        user_index,
        vibration,
        context.memory,
    ))
}

pub fn xinput_get_capabilities(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    flags: u32,
    capabilities: OutPtr<20>,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(get_capabilities(
        &context.state.xinput,
        user_index,
        flags,
        capabilities.0,
        context.memory,
    ))
}

pub fn xinput_enable(
    context: &mut ServiceContext<'_>,
    enable: bool,
) -> Result<(), crate::cpu::ExitReason> {
    context.state.set_xinput_input_enabled(enable);
    Ok(())
}

pub fn xinput_get_keystroke(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    reserved: u32,
    keystroke: OutPtr<8>,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(get_keystroke(
        &context.state.xinput,
        user_index,
        reserved,
        keystroke.0,
        context.memory,
    ))
}

pub fn xinput_get_battery_information(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    device_type: u32,
    battery_information: OutPtr<2>,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(get_battery_information(
        &context.state.xinput,
        user_index,
        device_type,
        battery_information.0,
        context.memory,
    ))
}

pub fn xinput_get_audio_device_ids(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    render_buffer: u64,
    render_count: u64,
    capture_buffer: u64,
    capture_count: u64,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(get_audio_device_ids(
        &context.state.xinput,
        user_index,
        render_buffer,
        render_count,
        capture_buffer,
        capture_count,
        context.memory,
    ))
}

pub fn xinput_get_dsound_audio_device_guids(
    context: &mut ServiceContext<'_>,
    user_index: u32,
    render_guid: OutPtr<16>,
    capture_guid: OutPtr<16>,
) -> Result<u32, crate::cpu::ExitReason> {
    Ok(get_dsound_audio_device_guids(
        &context.state.xinput,
        user_index,
        render_guid.0,
        capture_guid.0,
        context.memory,
    ))
}

/// Register the state, capabilities, vibration, keystroke, enable, battery
/// and legacy audio-guid boundaries on the public XInput library names.
/// `XInputGetKeystroke`, `XInputEnable` and `XInputGetBatteryInformation` are
/// intentionally absent from the reduced xinput9_1_0 export set, while
/// `XInputGetDSoundAudioDeviceGuids` is present only on the legacy surfaces.
/// Actual audio endpoints, ordinal-only xinput1_3 functions and
/// physical hotplug discovery remain separate unsupported surfaces.
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    // The undocumented ordinal-100 form of XInputGetStateEx has no name, so
    // the generated table cannot carry it. It is the named XInputGetState
    // machine with the guide button visible, on the two libraries that
    // export it. Everything else in the module matrix is catalog-generated.
    for module in ["xinput1_3.dll", "xinput1_4.dll"] {
        let slots = Arc::clone(state);
        registry
            .try_register(
                module,
                ImportName::Ordinal(100),
                ServiceStatus::Partial,
                Arc::new(move |args, _, memory| {
                    // Same fallback adoption as the named
                    // `XInputGetState` handler above: this ordinal
                    // is the same read surface, so a slot-0 read
                    // adopts the stand-in after the same argument
                    // validation and before the read.
                    if args.rcx as u32 == 0
                        && args.rdx != 0
                        && memory.can_write(args.rdx, XINPUT_STATE_BYTES)
                    {
                        let _ = slots.xinput_ensure_fallback_publication();
                    }
                    Ok(u64::from(get_state(
                        &slots.xinput,
                        slots.xinput_input_enabled(),
                        true,
                        args.rcx as u32,
                        args.rdx,
                        memory,
                    )))
                }),
            )
            .expect("valid XInput ordinal 100 registration");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn fixture() -> (Arc<ServicesState>, ImportRegistry) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        // The module matrix is catalog-generated; ordinal 100 is the one
        // handwritten registration left. Tests exercise the standard path.
        super::super::register_standard_services(&mut registry, Arc::clone(&state));
        (state, registry)
    }

    fn call(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        output: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, output);
        let descriptor = registry
            .resolve(module, &ImportName::Name("XInputGetState".to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    fn writable_memory() -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
    }

    fn call_set_state(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        index: u64,
        input: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, input);
        let descriptor = registry
            .resolve(
                "xinput1_4.dll",
                &ImportName::Name("XInputSetState".to_owned()),
            )
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    fn call_capabilities(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        index: u64,
        flags: u64,
        output: u64,
    ) -> u64 {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, flags);
        cpu.set(crate::cpu::Register::R8, output);
        let descriptor = registry
            .resolve(
                "xinput1_4.dll",
                &ImportName::Name("XInputGetCapabilities".to_owned()),
            )
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    }

    fn call_keystroke(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        reserved: u64,
        output: u64,
    ) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, reserved);
        cpu.set(crate::cpu::Register::R8, output);
        let descriptor =
            registry.resolve(module, &ImportName::Name("XInputGetKeystroke".to_owned()))?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap())
    }

    fn call_state_ex(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        output: u64,
    ) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, output);
        let descriptor = registry.resolve(module, &ImportName::Ordinal(100))?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap())
    }

    #[test]
    fn ordinal_100_state_exposes_guide_bit_while_named_state_masks_it() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        for module in MODULES {
            assert!(
                call_state_ex(&registry, &mut memory, module, 0, 0x1200).is_none()
                    == (module == "xinput9_1_0.dll" || module == "xinputuap.dll"),
                "module={module}"
            );
        }
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000 | XINPUT_GAMEPAD_GUIDE,
                ..XInputControllerState::default()
            }),
        ));
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(memory.read_u16(0x1204).unwrap(), 0x1000);
        for module in ["xinput1_3.dll", "xinput1_4.dll"] {
            assert_eq!(
                call_state_ex(&registry, &mut memory, module, 0, 0x1200),
                Some(0)
            );
            assert_eq!(memory.read_u16(0x1204).unwrap(), 0x1400);
        }
        assert_eq!(
            call_state_ex(&registry, &mut memory, "xinput1_4.dll", 4, 0x1200),
            Some(u64::from(ERROR_BAD_ARGUMENTS))
        );
        assert_eq!(
            call_state_ex(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff1),
            Some(u64::from(ERROR_BAD_ARGUMENTS))
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn call_audio_ids(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        render_buffer: u64,
        render_count: u64,
        capture_buffer: u64,
        capture_count: u64,
    ) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, render_buffer);
        cpu.set(crate::cpu::Register::R8, render_count);
        cpu.set(crate::cpu::Register::R9, capture_buffer);
        cpu.set(crate::cpu::Register::Rsp, 0x3000);
        memory.write_u64(0x3028, capture_count).unwrap();
        let descriptor = registry.resolve(
            module,
            &ImportName::Name("XInputGetAudioDeviceIds".to_owned()),
        )?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap())
    }

    #[test]
    fn audio_device_ids_report_no_headset_without_fabricating_endpoints() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        memory
            .map_region(0x3000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        for module in ["xinput1_3.dll", "xinput9_1_0.dll"] {
            assert!(call_audio_ids(&registry, &mut memory, module, 0, 0, 0, 0, 0).is_none());
        }
        for module in ["xinput1_4.dll", "xinputuap.dll"] {
            assert_eq!(
                call_audio_ids(&registry, &mut memory, module, 0, 0, 0, 0, 0),
                Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
            );
        }
        assert!(state.set_xinput_controller(0, Some(XInputControllerState::default())));
        memory.write_u32(0x1200, 8).unwrap();
        memory.write_u32(0x1204, 8).unwrap();
        memory.write_bytes(0x1300, &[0xaa; 32]).unwrap();
        assert_eq!(
            call_audio_ids(
                &registry,
                &mut memory,
                "xinput1_4.dll",
                0,
                0x1300,
                0x1200,
                0x1310,
                0x1204
            ),
            Some(0)
        );
        assert_eq!(memory.read_u16(0x1300).unwrap(), 0);
        assert_eq!(memory.read_u16(0x1310).unwrap(), 0);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 0);
        assert_eq!(memory.read_u32(0x1204).unwrap(), 0);

        memory.write_bytes(0x1300, &[0xaa; 32]).unwrap();
        assert_eq!(
            call_audio_ids(&registry, &mut memory, "xinputuap.dll", 0, 0x1300, 0, 0, 0),
            Some(0)
        );
        let mut untouched = [0; 32];
        memory.read_bytes(0x1300, &mut untouched).unwrap();
        assert_eq!(untouched, [0xaa; 32]);

        memory.write_u32(0x1200, 1).unwrap();
        memory.write_u32(0x1204, 1).unwrap();
        memory.write_bytes(0x1300, &[0xaa; 32]).unwrap();
        for (index, render_buffer, render_count, capture_buffer, capture_count) in [
            (4, 0x1300, 0x1200, 0x1310, 0x1204),
            (0, 0, 0x1200, 0x1310, 0x1204),
            (0, 0x1fff, 0x1200, 0x1310, 0x1204),
            (0, 0x1300, 0x1fff, 0x1310, 0x1204),
            (0, 0x1300, 0x1200, 0, 0x1204),
            (0, 0x1300, 0x1200, 0x1310, 0x5000),
        ] {
            assert_eq!(
                call_audio_ids(
                    &registry,
                    &mut memory,
                    "xinput1_4.dll",
                    index,
                    render_buffer,
                    render_count,
                    capture_buffer,
                    capture_count
                ),
                Some(u64::from(ERROR_BAD_ARGUMENTS)),
                "index={index} render_buffer={render_buffer:#x} render_count={render_count:#x} capture_buffer={capture_buffer:#x} capture_count={capture_count:#x}"
            );
        }
        memory.read_bytes(0x1300, &mut untouched).unwrap();
        assert_eq!(untouched, [0xaa; 32]);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 1);
        assert_eq!(memory.read_u32(0x1204).unwrap(), 1);
    }

    fn call_dsound_guids(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        render_output: u64,
        capture_output: u64,
    ) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, render_output);
        cpu.set(crate::cpu::Register::R8, capture_output);
        let descriptor = registry.resolve(
            module,
            &ImportName::Name("XInputGetDSoundAudioDeviceGuids".to_owned()),
        )?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap())
    }

    #[test]
    fn legacy_dsound_audio_guids_report_no_headset_without_fabricating_devices() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        for module in ["xinput1_4.dll", "xinputuap.dll"] {
            assert!(call_dsound_guids(&registry, &mut memory, module, 0, 0x1fc0, 0x1fd0).is_none());
        }
        for module in ["xinput1_3.dll", "xinput9_1_0.dll"] {
            assert_eq!(
                call_dsound_guids(&registry, &mut memory, module, 0, 0x1fc0, 0x1fd0),
                Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
            );
        }
        assert!(state.set_xinput_controller(2, Some(XInputControllerState::default())));
        assert_eq!(
            call_dsound_guids(&registry, &mut memory, "xinput1_3.dll", 2, 0x1fc0, 0x1fd0),
            Some(0)
        );
        let mut output = [0xaa; 32];
        memory.read_bytes(0x1fc0, &mut output).unwrap();
        assert_eq!(output, [0; 32]);

        memory.write_bytes(0x1fc0, &[0xaa; 32]).unwrap();
        for (index, render, capture) in [
            (4, 0x1fc0, 0x1fd0),
            (2, 0, 0x1fd0),
            (2, 0x1fc0, 0),
            (2, 0x1ff1, 0x1f00),
            (2, 0x1f00, 0x1ff1),
            (2, 0x5000, 0x1fd0),
        ] {
            assert_eq!(
                call_dsound_guids(
                    &registry,
                    &mut memory,
                    "xinput1_3.dll",
                    index,
                    render,
                    capture
                ),
                Some(u64::from(ERROR_BAD_ARGUMENTS)),
                "index={index} render={render:#x} capture={capture:#x}"
            );
        }
        memory.read_bytes(0x1fc0, &mut output).unwrap();
        assert_eq!(output, [0xaa; 32]);
    }

    fn call_battery(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        module: &str,
        index: u64,
        device_type: u64,
        output: u64,
    ) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, index);
        cpu.set(crate::cpu::Register::Rdx, device_type);
        cpu.set(crate::cpu::Register::R8, output);
        let descriptor = registry.resolve(
            module,
            &ImportName::Name("XInputGetBatteryInformation".to_owned()),
        )?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap())
    }

    #[test]
    fn battery_information_never_invents_power_metadata() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        memory.write_bytes(0x1ffe, &[0xaa; 2]).unwrap();
        assert!(call_battery(&registry, &mut memory, "xinput9_1_0.dll", 0, 0, 0x1ffe).is_none());
        for module in ["xinput1_4.dll", "xinputuap.dll"] {
            assert_eq!(
                call_battery(&registry, &mut memory, module, 0, 0, 0x1ffe),
                Some(0)
            );
            let mut output = [0; 2];
            memory.read_bytes(0x1ffe, &mut output).unwrap();
            assert_eq!(output, [BATTERY_TYPE_DISCONNECTED, BATTERY_LEVEL_EMPTY]);
        }

        assert!(state.set_xinput_controller(1, Some(XInputControllerState::default())));
        assert_eq!(
            call_battery(
                &registry,
                &mut memory,
                "xinput1_4.dll",
                1,
                BATTERY_DEVTYPE_GAMEPAD.into(),
                0x1ffe
            ),
            Some(0)
        );
        let mut output = [0; 2];
        memory.read_bytes(0x1ffe, &mut output).unwrap();
        assert_eq!(output, [BATTERY_TYPE_UNKNOWN, BATTERY_LEVEL_EMPTY]);
        assert_eq!(
            call_battery(
                &registry,
                &mut memory,
                "xinputuap.dll",
                1,
                BATTERY_DEVTYPE_HEADSET.into(),
                0x1ffe
            ),
            Some(0)
        );
        memory.read_bytes(0x1ffe, &mut output).unwrap();
        assert_eq!(output, [BATTERY_TYPE_DISCONNECTED, BATTERY_LEVEL_EMPTY]);

        memory.write_bytes(0x1ffe, &[0xaa; 2]).unwrap();
        for (index, device_type, output_address) in [
            (4, 0, 0x1ffe),
            (0, 2, 0x1ffe),
            (0, 0, 0),
            (0, 0, 0x1fff),
            (0, 0, 0x5000),
        ] {
            assert_eq!(
                call_battery(
                    &registry,
                    &mut memory,
                    "xinput1_4.dll",
                    index,
                    device_type,
                    output_address
                ),
                Some(u64::from(ERROR_BAD_ARGUMENTS)),
                "index={index} device_type={device_type} output={output_address:#x}"
            );
        }
        memory.read_bytes(0x1ffe, &mut output).unwrap();
        assert_eq!(output, [0xaa; 2]);
    }

    #[test]
    fn supplied_battery_levels_use_xenoras_documented_coarse_quantization() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        for (percent, expected) in [
            (0, BATTERY_LEVEL_EMPTY),
            (10, BATTERY_LEVEL_EMPTY),
            (11, BATTERY_LEVEL_LOW),
            (40, BATTERY_LEVEL_LOW),
            (41, BATTERY_LEVEL_MEDIUM),
            (70, BATTERY_LEVEL_MEDIUM),
            (71, BATTERY_LEVEL_FULL),
            (100, BATTERY_LEVEL_FULL),
        ] {
            assert!(state.set_xinput_controller_with_details(
                1,
                Some(XInputControllerState {
                    buttons: u16::from(percent),
                    ..XInputControllerState::default()
                }),
                false,
                Some(XInputBatteryState {
                    charge_state: XInputBatteryChargeState::Discharging,
                    level_percent: Some(percent),
                })
            ));
            assert_eq!(
                call_battery(
                    &registry,
                    &mut memory,
                    "xinput1_4.dll",
                    1,
                    BATTERY_DEVTYPE_GAMEPAD.into(),
                    0x1ffe
                ),
                Some(0)
            );
            let mut output = [0; 2];
            memory.read_bytes(0x1ffe, &mut output).unwrap();
            assert_eq!(
                output,
                [BATTERY_TYPE_UNKNOWN, expected],
                "percent={percent}"
            );
        }

        assert!(state.set_xinput_controller_with_details(
            1,
            Some(XInputControllerState::default()),
            false,
            Some(XInputBatteryState {
                charge_state: XInputBatteryChargeState::Unknown,
                level_percent: None,
            })
        ));
        assert_eq!(
            call_battery(
                &registry,
                &mut memory,
                "xinput1_4.dll",
                1,
                BATTERY_DEVTYPE_GAMEPAD.into(),
                0x1ffe
            ),
            Some(0)
        );
        let mut output = [0; 2];
        memory.read_bytes(0x1ffe, &mut output).unwrap();
        assert_eq!(output, [BATTERY_TYPE_UNKNOWN, BATTERY_LEVEL_EMPTY]);

        assert!(state.set_xinput_controller(1, None));
        assert_eq!(
            call_battery(
                &registry,
                &mut memory,
                "xinput1_4.dll",
                1,
                BATTERY_DEVTYPE_GAMEPAD.into(),
                0x1ffe
            ),
            Some(0)
        );
        memory.read_bytes(0x1ffe, &mut output).unwrap();
        assert_eq!(output, [BATTERY_TYPE_DISCONNECTED, BATTERY_LEVEL_EMPTY]);
    }

    #[test]
    fn keystroke_boundary_is_empty_but_never_fabricates_events() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        memory.write_bytes(0x1ff0, &[0xaa; 8]).unwrap();
        assert!(call_keystroke(&registry, &mut memory, "xinput9_1_0.dll", 0, 0, 0x1ff0).is_none());
        for module in ["xinput1_4.dll", "xinputuap.dll"] {
            assert_eq!(
                call_keystroke(&registry, &mut memory, module, 0, 0, 0x1ff0),
                Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
            );
        }
        assert!(state.set_xinput_controller(1, Some(XInputControllerState::default())));
        assert_eq!(
            call_keystroke(&registry, &mut memory, "xinput1_4.dll", 1, 0, 0x1ff0),
            Some(u64::from(ERROR_EMPTY))
        );
        assert_eq!(
            call_keystroke(
                &registry,
                &mut memory,
                "xinput1_4.dll",
                XUSER_INDEX_ANY.into(),
                0,
                0x1ff0
            ),
            Some(u64::from(ERROR_EMPTY))
        );
        assert_eq!(
            call_keystroke(&registry, &mut memory, "xinputuap.dll", 0, 0, 0x1ff0),
            Some(u64::from(ERROR_DEVICE_NOT_CONNECTED))
        );
        for (index, reserved, output) in [(4, 0, 0x1ff0), (0, 1, 0x1ff0), (0, 0, 0), (0, 0, 0x1ff9)]
        {
            assert_eq!(
                call_keystroke(
                    &registry,
                    &mut memory,
                    "xinput1_4.dll",
                    index,
                    reserved,
                    output
                ),
                Some(u64::from(ERROR_BAD_ARGUMENTS)),
                "index={index} reserved={reserved} output={output:#x}"
            );
        }
        let mut output = [0; 8];
        memory.read_bytes(0x1ff0, &mut output).unwrap();
        assert_eq!(output, [0xaa; 8]);
    }

    fn call_enable(registry: &ImportRegistry, module: &str, enabled: u64) -> Option<u64> {
        let mut cpu = CpuState::default();
        cpu.set(crate::cpu::Register::Rcx, enabled);
        let mut memory = writable_memory();
        let descriptor = registry.resolve(module, &ImportName::Name("XInputEnable".to_owned()))?;
        Some((descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, &mut memory).unwrap())
    }

    #[test]
    fn xinput_enable_neutralizes_input_and_gates_vibration_delivery() {
        let (state, registry) = fixture();
        assert!(call_enable(&registry, "xinput9_1_0.dll", 0).is_none());
        for module in ["xinput1_4.dll", "xinputuap.dll"] {
            assert_eq!(call_enable(&registry, module, 1), Some(0));
        }
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                left_trigger: 200,
                left_x: -32768,
                ..XInputControllerState::default()
            }),
        ));
        let mut memory = writable_memory();
        memory.write_u32(0x1200, 0x8001_4002).unwrap();
        assert_eq!(call_set_state(&registry, &mut memory, 0, 0x1200), 0);
        assert_eq!(state.xinput_vibration(0), Some((1, 0x4002, 0x8001, true)));
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff0), 0);
        assert_ne!(memory.read_u32(0x1ff4).unwrap(), 0);

        assert_eq!(call_enable(&registry, "xinput1_4.dll", 0), Some(0));
        assert_eq!(state.xinput_vibration(0), Some((1, 0x4002, 0x8001, false)));
        memory.write_bytes(0x1ff0, &[0xaa; 16]).unwrap();
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff0), 0);
        let mut neutral = [0; 16];
        memory.read_bytes(0x1ff0, &mut neutral).unwrap();
        assert_eq!(neutral, [0; 16]);

        assert_eq!(call_set_state(&registry, &mut memory, 0, 0x1200), 0);
        assert_eq!(state.xinput_vibration(0), Some((2, 0x4002, 0x8001, false)));
        assert_eq!(call_enable(&registry, "xinputuap.dll", 1), Some(0));
        assert_eq!(state.xinput_vibration(0), Some((2, 0x4002, 0x8001, true)));
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff0), 0);
        assert_eq!(memory.read_u32(0x1ff0).unwrap(), 1);
        assert_eq!(memory.read_u16(0x1ff4).unwrap(), 0x1000);
    }

    #[test]
    fn valid_slots_without_publication_find_only_the_slot0_fallback() {
        let (_, registry) = fixture();
        let mut memory = writable_memory();
        memory.write_bytes(0x1ff0, &[0xaa; 16]).unwrap();
        for module in MODULES {
            // Slot 0 adopts the neutral fallback stand-in on read
            // (no host publication at all, the `Off` shape): it
            // reports connected with a zeroed state. Slots 1..3 have
            // no fallback and stay disconnected without writing.
            assert_eq!(call(&registry, &mut memory, module, 0, 0x1ff0), 0);
            for index in 1..4 {
                assert_eq!(
                    call(&registry, &mut memory, module, index, 0x1ff0),
                    u64::from(ERROR_DEVICE_NOT_CONNECTED)
                );
            }
        }
        // Every module's slot-0 read rewrote the same neutral
        // fallback snapshot (packet 1, all-zero gamepad state); the
        // disconnected slot-1..3 reads never touched the output
        // after their slot-0 round.
        let mut output = [0; 16];
        memory.read_bytes(0x1ff0, &mut output).unwrap();
        assert_eq!(output, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn get_state_zero_adopts_fallback_without_any_prior_publication() {
        // The headless/`Off` shape: no host ever published a pad
        // and no GameInput hub was created, yet a guest polling
        // XInputGetState(0) must see a connected neutral pad (the
        // fallback stand-in), not ERROR_DEVICE_NOT_CONNECTED.
        let (state, registry) = fixture();
        assert!(state.xinput_publication_slot(0).is_none());
        let mut memory = writable_memory();
        memory.write_bytes(0x1200, &[0xaa; 16]).unwrap();
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        let mut output = [0; 16];
        memory.read_bytes(0x1200, &mut output).unwrap();
        assert_eq!(output, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let fallback = state.xinput_publication_slot(0).unwrap();
        assert!(fallback.fallback);
        assert_eq!(fallback.connection.slot(), 0);
        assert_eq!(state.last_read_ordinal(0), fallback.ordinal);
        // Slots 1..3 have no fallback: still disconnected.
        for index in 1..4 {
            assert_eq!(
                call(&registry, &mut memory, "xinput1_4.dll", index, 0x1200),
                u64::from(ERROR_DEVICE_NOT_CONNECTED)
            );
        }
        // The ordinal-100 GetStateEx form is the same read surface
        // and adopts the stand-in the same way on a fresh state.
        let (state, registry) = fixture();
        assert_eq!(
            call_state_ex(&registry, &mut memory, "xinput1_3.dll", 0, 0x1200),
            Some(0)
        );
        let fallback = state.xinput_publication_slot(0).unwrap();
        assert!(fallback.fallback);
        // While a real pad exists on another slot there is no
        // fallback to adopt: slot 0 stays disconnected and the
        // real slot reads normally.
        let (state, registry) = fixture();
        assert!(state.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200),
            u64::from(ERROR_DEVICE_NOT_CONNECTED)
        );
        assert!(state.xinput_publication_slot(0).is_none());
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 2, 0x1200), 0);
        assert_eq!(memory.read_u16(0x1204).unwrap(), 0x1000);
    }

    #[test]
    fn get_state_rejects_bad_arguments_without_adopting_the_fallback() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        // Null or unwritable output and out-of-range index are
        // rejected by the same validation `get_state` performs,
        // before any fallback adoption publishes slot 0.
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 0, 0),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff1),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 4, 0x1200),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert!(state.xinput_publication_slot(0).is_none());
        let mut read_only = GuestMemory::new();
        read_only
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert_eq!(
            call(&registry, &mut read_only, "xinputuap.dll", 0, 0x1200),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert!(state.xinput_publication_slot(0).is_none());
    }

    #[test]
    fn connected_snapshot_uses_the_exact_public_layout() {
        let (state, registry) = fixture();
        assert!(state.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x9011,
                left_trigger: 17,
                right_trigger: 240,
                left_x: -32768,
                left_y: 32767,
                right_x: -1234,
                right_y: 4321,
            }),
        ));
        let mut memory = writable_memory();
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 2, 0x1200), 0);
        let mut output = [0; 16];
        memory.read_bytes(0x1200, &mut output).unwrap();
        assert_eq!(
            output,
            [
                1, 0, 0, 0, 0x11, 0x90, 17, 240, 0, 0x80, 0xff, 0x7f, 0x2e, 0xfb, 0xe1, 0x10,
            ]
        );
    }

    #[test]
    fn packet_numbers_change_only_for_changed_snapshots() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        let one = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(one)));
        assert_eq!(call(&registry, &mut memory, "xinputuap.dll", 0, 0x1200), 0);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 1);
        assert!(state.set_xinput_controller(0, Some(one)));
        assert_eq!(call(&registry, &mut memory, "xinputuap.dll", 0, 0x1200), 0);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 1);
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x2000,
                ..one
            }),
        ));
        assert_eq!(call(&registry, &mut memory, "xinputuap.dll", 0, 0x1200), 0);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 2);
        assert!(state.set_xinput_controller(0, None));
        // Slot 0 does not stay disconnected after an explicit
        // disconnect either: the read re-adopts the neutral
        // fallback stand-in, a changed publication (packet 3,
        // zeroed state) rather than ERROR_DEVICE_NOT_CONNECTED.
        assert_eq!(call(&registry, &mut memory, "xinputuap.dll", 0, 0x1200), 0);
        assert_eq!(memory.read_u32(0x1200).unwrap(), 3);
        assert_eq!(memory.read_u16(0x1204).unwrap(), 0);
    }

    #[test]
    fn last_read_ordinal_advances_only_on_change_and_tracks_guest_reads() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        // Never read: 0 for every slot and for out-of-range indices,
        // through both accessor names.
        for slot in 0..4 {
            assert_eq!(state.last_read_ordinal(slot), 0, "slot={slot}");
            assert_eq!(state.xinput_last_read_ordinal(slot), 0, "slot={slot}");
        }
        assert_eq!(state.last_read_ordinal(4), 0);
        assert_eq!(state.last_read_ordinal(u32::MAX), 0);

        let a = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(a)));
        let first = state.xinput_publication_slot(0).unwrap();
        assert_eq!(first.ordinal, 1, "first publication ordinal");
        assert_eq!(
            state.last_read_ordinal(0),
            0,
            "publishing alone is not a read"
        );

        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(state.last_read_ordinal(0), first.ordinal);
        assert_eq!(state.xinput_last_read_ordinal(0), first.ordinal);

        // Unchanged republication: the publication ordinal does not
        // move, and re-reading it leaves the ack where it was.
        assert!(state.set_xinput_controller(0, Some(a)));
        assert_eq!(
            state.xinput_publication_slot(0).unwrap().ordinal,
            first.ordinal
        );
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(state.last_read_ordinal(0), first.ordinal);

        // Changed snapshot: the publication ordinal advances, but the
        // ack stays behind until the guest actually reads again.
        let b = XInputControllerState {
            buttons: 0x2000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(b)));
        let second = state.xinput_publication_slot(0).unwrap();
        assert_eq!(second.ordinal, first.ordinal + 1);
        assert_eq!(state.last_read_ordinal(0), first.ordinal);

        // Failed reads do not acknowledge the new publication.
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1ff1),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 4, 0x1200),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        let mut read_only = GuestMemory::new();
        read_only
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert_eq!(
            call(&registry, &mut read_only, "xinput1_4.dll", 0, 0x1200),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            state.last_read_ordinal(0),
            first.ordinal,
            "no failed read may ack"
        );

        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(state.last_read_ordinal(0), second.ordinal);

        // Acks are per slot: publishing and reading slot 1 leaves
        // slot 0's ack untouched, and slot 1's ack starts at 0.
        assert!(state.set_xinput_controller(1, Some(a)));
        let slot1 = state.xinput_publication_slot(1).unwrap();
        assert_eq!(slot1.ordinal, second.ordinal + 1);
        assert_eq!(state.last_read_ordinal(1), 0);
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 1, 0x1200), 0);
        assert_eq!(state.last_read_ordinal(1), slot1.ordinal);
        assert_eq!(state.last_read_ordinal(0), second.ordinal);

        // The ack persists across a disconnect. A slot-0 read while
        // disconnected does not fail and does not move the old ack
        // by itself: it first re-adopts the neutral fallback
        // stand-in (a new episode), and reading that publication
        // acks the fallback's own ordinal. The reconnected slot's
        // next publication is unread until the guest reads it.
        assert!(state.set_xinput_controller(0, None));
        assert_eq!(state.last_read_ordinal(0), second.ordinal);
        assert_eq!(state.xinput_ordinals(0), (0, second.ordinal));
        // Slot 1's real pad is still connected, so the fallback
        // stand-in stays unadopted and slot 0 still refuses.
        assert_eq!(
            call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200),
            u64::from(ERROR_DEVICE_NOT_CONNECTED)
        );
        assert_eq!(state.last_read_ordinal(0), second.ordinal);
        assert!(state.set_xinput_controller(1, None));
        // With the last real pad gone, the next slot-0 read adopts
        // the stand-in instead of refusing.
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        let fallback = state.xinput_publication_slot(0).unwrap();
        assert!(fallback.fallback);
        assert_eq!(fallback.gamepad, XInputControllerState::default());
        assert_eq!(fallback.ordinal, slot1.ordinal + 1);
        assert_eq!(state.last_read_ordinal(0), fallback.ordinal);
        assert!(state.set_xinput_controller(0, Some(b)));
        let reconnected = state.xinput_publication_slot(0).unwrap();
        assert_eq!(reconnected.ordinal, fallback.ordinal + 1);
        assert_eq!(state.last_read_ordinal(0), fallback.ordinal);
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(state.last_read_ordinal(0), reconnected.ordinal);

        // The ordinal-100 GetStateEx form is the same read surface:
        // it acknowledges the publication it hands out too.
        let c = XInputControllerState {
            buttons: 0x4000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(c)));
        let third = state.xinput_publication_slot(0).unwrap();
        assert_eq!(state.last_read_ordinal(0), reconnected.ordinal);
        assert_eq!(
            call_state_ex(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200),
            Some(0)
        );
        assert_eq!(state.last_read_ordinal(0), third.ordinal);
    }

    #[test]
    fn xinput_ordinals_reports_current_and_read_together() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        // Never published: current 0 (not captured), ack 0. Out-of-range
        // slots read as (0, 0) through the same accessor.
        for slot in 0..4 {
            assert_eq!(state.xinput_ordinals(slot), (0, 0), "slot={slot}");
        }
        assert_eq!(state.xinput_ordinals(4), (0, 0));
        assert_eq!(state.xinput_ordinals(u32::MAX), (0, 0));

        let a = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(a)));
        let first = state.xinput_publication_slot(0).unwrap();
        assert_eq!(state.xinput_ordinals(0), (first.ordinal, 0));

        // Publishing alone does not ack; a guest read moves only the
        // read half of the pair.
        assert_eq!(call(&registry, &mut memory, "xinput1_4.dll", 0, 0x1200), 0);
        assert_eq!(state.xinput_ordinals(0), (first.ordinal, first.ordinal));

        // A changed publication advances current ahead of the ack
        // until the guest reads again — the gap a scripted-press
        // latch waits on.
        let b = XInputControllerState {
            buttons: 0x2000,
            ..XInputControllerState::default()
        };
        assert!(state.set_xinput_controller(0, Some(b)));
        let second = state.xinput_publication_slot(0).unwrap();
        assert_eq!(state.xinput_ordinals(0), (second.ordinal, first.ordinal));

        // Disconnect: current reads 0 (nothing captured) while the
        // ack persists; reconnecting (a changed publication) shows
        // the new current still ahead of the persisted ack.
        assert!(state.set_xinput_controller(0, None));
        assert_eq!(state.xinput_ordinals(0), (0, first.ordinal));
        assert!(state.set_xinput_controller(0, Some(b)));
        let reconnected = state.xinput_publication_slot(0).unwrap();
        assert_eq!(
            state.xinput_ordinals(0),
            (reconnected.ordinal, first.ordinal)
        );
        assert_eq!(state.xinput_ordinals(1), (0, 0), "slot 1 untouched");
    }

    #[test]
    fn connected_virtual_controller_reports_standard_input_capabilities() {
        let (state, registry) = fixture();
        assert!(state.set_xinput_controller(1, Some(XInputControllerState::default())));
        let mut memory = writable_memory();
        for flags in [0, 1] {
            assert_eq!(
                call_capabilities(&registry, &mut memory, 1, flags, 0x1200),
                0
            );
            let mut output = [0; 20];
            memory.read_bytes(0x1200, &mut output).unwrap();
            assert_eq!(
                output,
                [
                    1, 1, 0, 0, 0xff, 0xf3, 0xff, 0xff, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff,
                    0x7f, 0, 0, 0, 0,
                ]
            );
        }
    }

    #[test]
    fn vibration_commands_are_accepted_only_for_connected_slots() {
        let (state, registry) = fixture();
        let mut memory = writable_memory();
        memory.write_u32(0x1200, 0x8001_4002).unwrap();
        assert_eq!(
            call_set_state(&registry, &mut memory, 0, 0x1200),
            u64::from(ERROR_DEVICE_NOT_CONNECTED)
        );
        assert!(state.set_xinput_controller(0, Some(XInputControllerState::default())));
        assert_eq!(call_set_state(&registry, &mut memory, 0, 0x1200), 0);
        assert_eq!(state.xinput_vibration(0), Some((1, 0x4002, 0x8001, true)));
        assert_eq!(call_set_state(&registry, &mut memory, 0, 0x1200), 0);
        assert_eq!(state.xinput_vibration(0), Some((2, 0x4002, 0x8001, true)));
        assert_eq!(
            call_set_state(&registry, &mut memory, 4, 0x1200),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            call_set_state(&registry, &mut memory, 0, 0),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(
            call_set_state(&registry, &mut memory, 0, 0x5000),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
        assert_eq!(state.xinput_vibration(0), Some((2, 0x4002, 0x8001, true)));

        assert!(state.set_xinput_controller(0, None));
        assert_eq!(state.xinput_vibration(0), None);
        assert!(state.set_xinput_controller(0, Some(XInputControllerState::default())));
        assert_eq!(state.xinput_vibration(0), Some((0, 0, 0, true)));
        assert_eq!(call_set_state(&registry, &mut memory, 0, 0x1200), 0);
        assert_eq!(state.xinput_vibration(0), Some((1, 0x4002, 0x8001, true)));
    }

    #[test]
    fn capabilities_reject_bad_input_before_writing_and_disconnected_slots() {
        let (_, registry) = fixture();
        let mut memory = writable_memory();
        memory.write_bytes(0x1fec, &[0xaa; 20]).unwrap();
        for (index, flags, output) in [
            (4, 0, 0x1fec),
            (0, 2, 0x1fec),
            (0, 0, 0),
            (0, 0, 0x1fed),
            (0, 0, 0x5000),
        ] {
            assert_eq!(
                call_capabilities(&registry, &mut memory, index, flags, output),
                u64::from(ERROR_BAD_ARGUMENTS)
            );
        }
        assert_eq!(
            call_capabilities(&registry, &mut memory, 0, 1, 0x1fec),
            u64::from(ERROR_DEVICE_NOT_CONNECTED)
        );
        let mut output = [0; 20];
        memory.read_bytes(0x1fec, &mut output).unwrap();
        assert_eq!(output, [0xaa; 20]);
    }

    #[test]
    fn invalid_indexes_and_output_ranges_are_rejected() {
        let (state, registry) = fixture();
        assert!(!state.set_xinput_controller(4, None));
        let mut memory = writable_memory();
        for (index, output) in [
            (4, 0x1ff0),
            (u64::from(u32::MAX), 0x1ff0),
            (0, 0),
            (0, 0x1ff1),
            (0, 0x5000),
        ] {
            assert_eq!(
                call(&registry, &mut memory, "xinput1_4.dll", index, output),
                u64::from(ERROR_BAD_ARGUMENTS)
            );
        }
    }

    #[test]
    fn read_only_output_is_rejected_before_any_mutation() {
        let (_, registry) = fixture();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert_eq!(
            call(&registry, &mut memory, "xinputuap.dll", 0, 0x1ff0),
            u64::from(ERROR_BAD_ARGUMENTS)
        );
    }

    #[test]
    fn fallback_survives_none_and_neutral_republication_in_auto_mode_shape() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // Nothing published: fall back.
        let publication = state
            .xinput_ensure_fallback_publication()
            .expect("fallback publication");
        assert!(publication.fallback);
        assert_eq!(publication.connection.slot(), 0);
        assert_eq!(publication.gamepad, XInputControllerState::default());
        // Re-ensuring is idempotent and does not advance the ordinal.
        let again = state.xinput_ensure_fallback_publication().unwrap();
        assert_eq!(again.ordinal, publication.ordinal);
        // The historic auto-mode tick shape republishes `None` for every
        // slot when no physical pad exists. Against an adopted stand-in
        // that race must not withdraw it or suppress it forever.
        for slot in 0..4 {
            assert!(state.set_xinput_controller(slot, None));
        }
        let survived = state
            .xinput_publication_slot(0)
            .expect("stand-in survives None republication");
        assert!(survived.fallback);
        assert_eq!(survived.connection, publication.connection);
        assert_eq!(survived.ordinal, publication.ordinal);
        assert_eq!(
            state.xinput_ensure_fallback_publication().unwrap().ordinal,
            publication.ordinal
        );
        // The current auto-mode shape re-publishes the neutral stand-in
        // state on slot 0 every tick; that byte-identical republication
        // keeps the stand-in identity instead of replacing it.
        assert!(state.set_xinput_controller(0, Some(XInputControllerState::default())));
        let republished = state.xinput_publication_slot(0).unwrap();
        assert!(republished.fallback);
        assert_eq!(republished.ordinal, publication.ordinal);
        // Clearing withdraws it without suppressing later adoption, so
        // the stand-in can return (real pad disconnected again).
        state.xinput_clear_fallback_publication();
        assert!(state.xinput_publication_slot(0).is_none());
        assert!(state.xinput_ensure_fallback_publication().is_some());
    }

    #[test]
    fn fallback_withdrawn_only_by_real_pad_arrival_and_readopted_on_disconnect() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.xinput_ensure_fallback_publication().is_some());
        // A real pad publication replaces slot 0: the stand-in is
        // withdrawn and ensure stays out of the way while it is here.
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let real = state.xinput_publication_slot(0).unwrap();
        assert!(!real.fallback);
        assert_eq!(real.gamepad.buttons, 0x1000);
        assert!(state.xinput_ensure_fallback_publication().is_none());
        // When the last (only) real pad disconnects, the stand-in is
        // re-adopted on the next ensure instead of staying suppressed
        // by the earlier host drives.
        assert!(state.set_xinput_controller(0, None));
        assert!(state.xinput_publication_slot(0).is_none());
        let restored = state
            .xinput_ensure_fallback_publication()
            .expect("stand-in re-adopted after last real pad disconnect");
        assert!(restored.fallback);
        assert_eq!(restored.connection.slot(), 0);
        assert_eq!(restored.gamepad, XInputControllerState::default());
    }

    #[test]
    fn none_republication_before_adoption_does_not_suppress_the_fallback() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // Auto-mode ticks can race ahead of GameInput registration:
        // a full `None` republication before any adoption is a plain
        // disconnect of nothing, not a permanent host-driven veto.
        for slot in 0..4 {
            assert!(state.set_xinput_controller(slot, None));
        }
        let publication = state
            .xinput_ensure_fallback_publication()
            .expect("fallback adopted after pre-adoption None republication");
        assert!(publication.fallback);
        assert_eq!(publication.connection.slot(), 0);
    }

    #[test]
    fn slot0_temporal_and_adjacent_walks_cross_a_generation_swap() {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(clock.clone()));
        let first = state
            .xinput_ensure_fallback_publication()
            .expect("stand-in publication");
        clock.advance(1_000); // 100 µs of publication timestamps
        assert!(state.set_xinput_controller(
            0,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let second = state.xinput_publication_slot(0).unwrap();
        assert_eq!(second.connection, first.connection, "seamless merge");
        clock.advance(1_000);
        // Force a generation swap: disconnect, then re-adopt the stand-in.
        assert!(state.set_xinput_controller(0, None));
        let third = state
            .xinput_ensure_fallback_publication()
            .expect("re-adopted stand-in");
        assert_ne!(third.connection, first.connection);
        // Publication sequence numbers are strictly monotonic across swaps.
        assert!(first.ordinal < second.ordinal && second.ordinal < third.ordinal);

        // Temporal with the pre-swap connection at the pre-swap time
        // returns the pre-swap reading; at MAX it crosses the swap to
        // the re-adopted stand-in instead of stopping at the old episode.
        let temporal = state
            .xinput_temporal_publication(Some(first.connection), second.timestamp)
            .expect("temporal reading at swap time");
        assert_eq!(temporal.ordinal, second.ordinal);
        let temporal_latest = state
            .xinput_temporal_publication(Some(first.connection), u64::MAX)
            .expect("temporal reading at MAX");
        assert_eq!(temporal_latest.ordinal, third.ordinal);
        // Previous-walk from the new generation reaches the old
        // generation's last reading, and next-walk from the old
        // generation (stale connection) no longer reports DISCONNECTED.
        let previous = state
            .xinput_adjacent_publication(third, Some(third.connection), false)
            .expect("previous lookup succeeds")
            .expect("previous reading exists across the swap");
        assert_eq!(previous.ordinal, second.ordinal);
        let next = state
            .xinput_adjacent_publication(first, Some(first.connection), true)
            .expect("next lookup succeeds across the swap")
            .expect("next reading exists across the swap");
        assert_eq!(next.ordinal, second.ordinal);
    }

    #[test]
    fn slot2_stale_connection_still_reports_disconnected() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        let first = state.xinput_publication_slot(2).unwrap();
        assert!(state.set_xinput_controller(2, None));
        assert!(state.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x2000,
                ..XInputControllerState::default()
            })
        ));
        let second = state.xinput_publication_slot(2).unwrap();
        assert_ne!(second.connection, first.connection);
        // Slots other than 0 stay generation-exact: the stale episode's
        // connection does not match the reconnected pad.
        assert!(matches!(
            state.xinput_adjacent_publication(first, Some(first.connection), true),
            Err(XInputHistoryError::Disconnected)
        ));
        // Temporal for the stale connection only ever returns its own
        // episode's entries, never the reconnected pad's.
        let temporal = state
            .xinput_temporal_publication(Some(first.connection), u64::MAX)
            .expect("temporal reading for stale slot-2 connection");
        assert_eq!(temporal.ordinal, first.ordinal);
        // Previous from the new episode does not cross into the old one.
        assert!(
            state
                .xinput_adjacent_publication(second, Some(second.connection), false)
                .expect("previous lookup succeeds")
                .is_none()
        );
    }

    #[test]
    fn reading_history_retention_is_count_bounded_not_time_bounded() {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(clock.clone()));
        assert!(state.set_xinput_controller(1, Some(XInputControllerState::default())));
        let anchor = state.xinput_publication_slot(1).unwrap();
        // A very long idle gap does not age the anchor out: retention
        // is by publication count only (no time expiry), so the walk
        // still finds it (no next entry yet -> Ok(None), not TooOld).
        clock.advance(500_000_000);
        assert!(
            state
                .xinput_adjacent_publication(anchor, Some(anchor.connection), true)
                .expect("adjacent lookup after long idle gap")
                .is_none(),
            "no next entry yet, but the anchor is not aged out"
        );
        // Evict by count: 128 newer changed publications push the
        // anchor out of the per-slot history, with strictly increasing
        // publication sequence numbers throughout.
        let mut previous_ordinal = anchor.ordinal;
        for index in 0..READING_HISTORY_PER_SLOT {
            let buttons = if index % 2 == 0 { 0x1000 } else { 0x2000 };
            assert!(state.set_xinput_controller(
                1,
                Some(XInputControllerState {
                    buttons,
                    ..XInputControllerState::default()
                })
            ));
            let ordinal = state.xinput_publication_slot(1).unwrap().ordinal;
            assert!(ordinal > previous_ordinal, "ordinals strictly increase");
            previous_ordinal = ordinal;
        }
        assert!(matches!(
            state.xinput_adjacent_publication(anchor, Some(anchor.connection), true),
            Err(XInputHistoryError::ReferenceTooOld)
        ));
    }

    #[test]
    fn fallback_is_not_published_while_any_real_pad_is_connected() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.set_xinput_controller(2, Some(XInputControllerState::default())));
        assert!(state.xinput_ensure_fallback_publication().is_none());
        assert!(state.xinput_publication_slot(0).is_none());
        let publications = state.xinput_publications();
        assert_eq!(publications.len(), 1);
        assert_eq!(publications[0].connection.slot(), 2);
        assert!(!publications[0].fallback);
    }

    #[test]
    fn fallback_readopted_when_last_real_pad_on_another_slot_disconnects() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        assert!(state.xinput_ensure_fallback_publication().is_some());
        assert!(state.set_xinput_controller(
            2,
            Some(XInputControllerState {
                buttons: 0x1000,
                ..XInputControllerState::default()
            })
        ));
        // The GameInput layer withdraws the stand-in when a real pad in
        // any slot supersedes it; mirror that internal clear here.
        state.xinput_clear_fallback_publication();
        assert!(state.xinput_publication_slot(0).is_none());
        assert!(state.xinput_ensure_fallback_publication().is_none());
        // Last real pad disconnects: re-adopted, not suppressed by the
        // earlier explicit drives on slots 0 and 2.
        assert!(state.set_xinput_controller(2, None));
        let restored = state
            .xinput_ensure_fallback_publication()
            .expect("stand-in re-adopted after other-slot pad disconnect");
        assert!(restored.fallback);
        assert_eq!(restored.connection.slot(), 0);
    }
}
