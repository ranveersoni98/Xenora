// SPDX-License-Identifier: GPL-3.0-or-later

//! Routing of host input sources into per-slot gamepad snapshots.

use std::collections::BTreeSet;

use crate::error::ConfigError;
use crate::keyboard::{KeyboardConfig, KeyboardTranslator};
use crate::mouse::{MouseConfig, MouseTranslator};
use crate::pad::{PadState, merge, merge_pair};

/// The number of gamepad slots a router fills.
const SLOTS: usize = 4;

/// The most sources that can hold an explicit assignment at once.
const MAX_ASSIGNMENTS: usize = 16;

/// Where a source comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceId {
    /// The virtual pad that the keyboard and the mouse drive.
    KeyboardMouse,
    /// A physical device, named by its stable host identifier.
    Device(u64),
}

/// How the sources are spread over the slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RoutingMode {
    /// Devices keep their own slots and the keyboard and the mouse merge into
    /// slot 0. This is the default.
    #[default]
    Automatic,
    /// Slot 0 holds the keyboard and the mouse. Devices are tracked but
    /// ignored.
    KeyboardMouseOnly,
    /// Devices keep their own slots. The keyboard and the mouse are ignored.
    PhysicalOnly,
    /// Every source merges into slot 0.
    Combined,
    /// Slot 0 follows the source that most recently produced new non-neutral
    /// input.
    LastActive,
    /// The sources assigned to a slot merge there. Unassigned sources are
    /// ignored.
    Explicit,
}

/// The input configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputConfig {
    /// The routing mode.
    pub mode: RoutingMode,
    /// The keyboard configuration.
    pub keyboard: KeyboardConfig,
    /// The mouse configuration.
    pub mouse: MouseConfig,
}

impl InputConfig {
    /// Checks the configuration against the rules of this crate.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when the keyboard or the mouse configuration is
    /// refused.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.keyboard.validate()?;
        self.mouse.validate()?;
        Ok(())
    }
}

/// One tracked device and the snapshot it last reported.
#[derive(Clone, Copy, Debug)]
struct Device {
    id: u64,
    state: PadState,
}

/// Routes host input sources into the gamepad snapshots of up to four slots.
///
/// The router holds no clock of its own: every call carries the current time
/// in milliseconds, so the same event script always produces the same output.
pub struct Router {
    config: InputConfig,
    keyboard: KeyboardTranslator,
    mouse: MouseTranslator,
    devices: [Option<Device>; SLOTS],
    assignments: Vec<(SourceId, u8)>,
    active: SourceId,
    focused: bool,
    held: bool,
    /// Keyboard keys pressed while held. They stay swallowed after the
    /// hold releases until their key-up arrives, so a key still down at
    /// release (hardware repeats arrive as fresh key-down events) cannot
    /// leak into the guest as a late press.
    swallowed_keys: BTreeSet<u16>,
    /// Mouse buttons pressed while held; same rule as `swallowed_keys`.
    swallowed_buttons: BTreeSet<u8>,
}

impl Router {
    /// Builds a router from a configuration.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when the configuration is refused by
    /// [InputConfig::validate].
    pub fn try_new(config: InputConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        let keyboard = KeyboardTranslator::try_new(config.keyboard.clone())?;
        let mouse = MouseTranslator::try_new(config.mouse.clone())?;
        Ok(Self {
            config,
            keyboard,
            mouse,
            devices: std::array::from_fn(|_| None),
            assignments: Vec::new(),
            active: SourceId::KeyboardMouse,
            focused: true,
            held: false,
            swallowed_keys: BTreeSet::new(),
            swallowed_buttons: BTreeSet::new(),
        })
    }

    /// Builds a router from a configuration, panicking on an invalid one.
    ///
    /// # Panics
    ///
    /// Panics when the configuration is refused by [InputConfig::validate].
    pub fn new(config: InputConfig) -> Self {
        match Self::try_new(config) {
            Ok(router) => router,
            Err(error) => panic!("invalid input configuration: {error}"),
        }
    }

    /// The configuration in use.
    pub fn config(&self) -> &InputConfig {
        &self.config
    }

    /// The routing mode.
    pub fn mode(&self) -> RoutingMode {
        self.config.mode
    }

    /// Changes the routing mode.
    ///
    /// The device slots, the device states and the assignments stay as they
    /// are.
    pub fn set_mode(&mut self, mode: RoutingMode) {
        self.config.mode = mode;
    }

    /// True while the router accepts input. A router starts focused.
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// Sets or clears the focus.
    ///
    /// Losing the focus releases every key and every button, and neutralizes
    /// every tracked device. While the router is unfocused it refuses input.
    /// The active source does not change.
    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        if focused {
            return;
        }
        self.keyboard.release_all();
        self.mouse.release_all();
        self.swallowed_keys.clear();
        self.swallowed_buttons.clear();
        for device in self.devices.iter_mut().flatten() {
            device.state = PadState::default();
        }
    }

    /// True while the warmup input hold is engaged.
    ///
    /// The hold is independent of focus: engaging it does not change the
    /// focus state, and releasing it does not grant focus a router that
    /// does not have it. Input is accepted only while focused and not
    /// held.
    pub fn is_input_held(&self) -> bool {
        self.held
    }

    /// Engages or releases the warmup input hold.
    ///
    /// While engaged, [`output`](Self::output) reports every connected
    /// slot as neutral ([`PadState::default`]) without disconnecting it,
    /// so an early press cannot reach the guest during pipeline warmup.
    /// Engaging releases every key and button and neutralizes every
    /// tracked device, exactly like losing focus, so input held from
    /// before the hold cannot leak through at release. Events that
    /// arrive while held are refused; keyboard keys and mouse buttons
    /// pressed while held stay swallowed until their release event, even
    /// if the hold ends first. Device snapshots are levels, not edges:
    /// a device that keeps reporting after release is live again once it
    /// next reports. Slots, assignments and the active source survive.
    pub fn set_input_hold(&mut self, held: bool) {
        if self.held == held {
            return;
        }
        self.held = held;
        if !held {
            return;
        }
        self.keyboard.release_all();
        self.mouse.release_all();
        self.swallowed_keys.clear();
        self.swallowed_buttons.clear();
        for device in self.devices.iter_mut().flatten() {
            device.state = PadState::default();
        }
    }

    /// Records a key-down event.
    ///
    /// Returns false when the router is unfocused or when the key has no
    /// binding, and then nothing changes.
    pub fn key_down(&mut self, key: u16, now_ms: u64) -> bool {
        if self.held || self.swallowed_keys.contains(&key) {
            self.swallowed_keys.insert(key);
            return false;
        }
        if !self.focused {
            return false;
        }
        let was_held = self.keyboard.is_held(key);
        if !self.keyboard.key_down(key, now_ms) {
            return false;
        }
        if !was_held {
            self.active = SourceId::KeyboardMouse;
        }
        true
    }

    /// Records a key-up event.
    ///
    /// Returns false when the router is unfocused or when the key has no
    /// binding, and then nothing changes.
    pub fn key_up(&mut self, key: u16, now_ms: u64) -> bool {
        // A swallowed key's release only ends the swallow; there is no
        // press to undo in the translator.
        let swallowed = self.swallowed_keys.remove(&key);
        if self.held || swallowed || !self.focused {
            return false;
        }
        self.keyboard.key_up(key, now_ms)
    }

    /// Records a mouse motion event.
    ///
    /// A motion that arrives while the router is unfocused is ignored.
    pub fn mouse_motion(&mut self, dx: f64, dy: f64, now_ms: u64) {
        if self.held || !self.focused {
            return;
        }
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        if dx != 0.0 || dy != 0.0 {
            self.active = SourceId::KeyboardMouse;
        }
        self.mouse.motion(dx, dy, now_ms);
    }

    /// Records a mouse button event.
    ///
    /// Returns false when the router is unfocused or when the button has no
    /// binding, and then nothing changes.
    pub fn mouse_button(&mut self, button: u8, down: bool, _now_ms: u64) -> bool {
        // Button events carry no time: only motion decays.
        if self.held || self.swallowed_buttons.contains(&button) {
            if down {
                self.swallowed_buttons.insert(button);
            } else {
                self.swallowed_buttons.remove(&button);
            }
            return false;
        }
        if !self.focused {
            return false;
        }
        let accepted = self.mouse.button(button, down);
        if accepted && down {
            self.active = SourceId::KeyboardMouse;
        }
        accepted
    }

    /// Tracks a device.
    ///
    /// Returns the slot the device occupies. A device that is already tracked
    /// keeps its slot. A new device takes the lowest free slot, and a device
    /// that cannot be tracked returns nothing.
    pub fn connect_device(&mut self, id: u64) -> Option<u8> {
        if let Some(slot) = self.device_slot(id) {
            return Some(slot);
        }
        for (slot, entry) in self.devices.iter_mut().enumerate() {
            if entry.is_none() {
                *entry = Some(Device {
                    id,
                    state: PadState::default(),
                });
                return Some(slot as u8);
            }
        }
        None
    }

    /// Stops tracking a device.
    ///
    /// Returns false when the device is not tracked. A tracked device that was
    /// the active source hands that role back to the keyboard and the mouse.
    pub fn disconnect_device(&mut self, id: u64) -> bool {
        let Some(slot) = self.device_slot(id) else {
            return false;
        };
        self.devices[slot as usize] = None;
        if self.active == SourceId::Device(id) {
            self.active = SourceId::KeyboardMouse;
        }
        true
    }

    /// Records the snapshot a device reports.
    ///
    /// Returns false when the router is unfocused or when the device is not
    /// tracked, and then nothing changes.
    pub fn device_state(&mut self, id: u64, state: PadState, _now_ms: u64) -> bool {
        // A device snapshot is what the device holds now; its time is unused.
        if self.held || !self.focused {
            return false;
        }
        let Some(slot) = self.device_slot(id) else {
            return false;
        };
        let Some(device) = self.devices[slot as usize].as_mut() else {
            return false;
        };
        let changed = device.state != state;
        device.state = state;
        if changed && !state.is_neutral() {
            self.active = SourceId::Device(id);
        }
        true
    }

    /// The slot a device occupies.
    pub fn device_slot(&self, id: u64) -> Option<u8> {
        self.devices
            .iter()
            .position(|device| device.is_some_and(|device| device.id == id))
            .map(|slot| slot as u8)
    }

    /// Assigns a source to a slot.
    ///
    /// A slot above 3 does not exist and is refused. Assigning nothing removes
    /// the assignment. The assignment survives a disconnect. At most
    /// sixteen sources hold an assignment; a new source beyond that is
    /// refused, while a known source can still be moved or removed.
    pub fn assign(&mut self, source: SourceId, slot: Option<u8>) -> bool {
        match slot {
            Some(slot) => {
                if slot as usize >= SLOTS {
                    return false;
                }
                if let Some(entry) = self
                    .assignments
                    .iter_mut()
                    .find(|(other, _)| *other == source)
                {
                    entry.1 = slot;
                    return true;
                }
                if self.assignments.len() >= MAX_ASSIGNMENTS {
                    return false;
                }
                self.assignments.push((source, slot));
                true
            }
            None => {
                self.assignments.retain(|(other, _)| *other != source);
                true
            }
        }
    }

    /// The slot a source is assigned to.
    pub fn assignment(&self, source: SourceId) -> Option<u8> {
        self.assignments
            .iter()
            .find(|(other, _)| *other == source)
            .map(|(_, slot)| *slot)
    }

    /// The source that most recently produced new non-neutral input.
    pub fn active_source(&self) -> SourceId {
        self.active
    }

    /// The gamepad snapshots of the four slots for the given time, in
    /// milliseconds.
    ///
    /// A slot without a connected source reads as nothing.
    pub fn output(&self, now_ms: u64) -> [Option<PadState>; SLOTS] {
        // `output` runs once per guest poll, so it builds no heap value:
        // sources are merged from fixed-size stack arrays, and a source
        // the mode does not read is never sampled.
        let out = match self.config.mode {
            RoutingMode::KeyboardMouseOnly => [Some(self.keyboard_mouse(now_ms)), None, None, None],
            RoutingMode::PhysicalOnly => {
                let mut out = [None; SLOTS];
                for slot in 0..SLOTS {
                    out[slot] = self.devices[slot].map(|device| device.state);
                }
                out
            }
            RoutingMode::Automatic => {
                let mut out = [None; SLOTS];
                let keyboard_mouse = self.keyboard_mouse(now_ms);
                out[0] = Some(match self.devices[0] {
                    Some(device) => merge_pair(&keyboard_mouse, &device.state),
                    None => keyboard_mouse,
                });
                for slot in 1..SLOTS {
                    out[slot] = self.devices[slot].map(|device| device.state);
                }
                out
            }
            RoutingMode::Combined => {
                let mut states = [PadState::default(); SLOTS + 1];
                states[0] = self.keyboard_mouse(now_ms);
                let mut count = 1;
                for device in self.devices.iter().flatten() {
                    states[count] = device.state;
                    count += 1;
                }
                let mut out = [None; SLOTS];
                out[0] = Some(merge(&states[..count]));
                out
            }
            RoutingMode::LastActive => {
                let mut out = [None; SLOTS];
                out[0] = match self.active {
                    SourceId::KeyboardMouse => Some(self.keyboard_mouse(now_ms)),
                    SourceId::Device(id) => self.device_state_of(id),
                };
                out
            }
            RoutingMode::Explicit => {
                // Each source's slot is looked up once, in the merge
                // order the slots were always built in (keyboard/mouse
                // first, then devices in slot order), and each slot is
                // merged from a stack array.
                let mut by_slot = [[PadState::default(); SLOTS + 1]; SLOTS];
                let mut counts = [0_usize; SLOTS];
                if let Some(slot) = self.assignment(SourceId::KeyboardMouse) {
                    let slot = slot as usize;
                    by_slot[slot][counts[slot]] = self.keyboard_mouse(now_ms);
                    counts[slot] += 1;
                }
                for device in self.devices.iter().flatten() {
                    if let Some(slot) = self.assignment(SourceId::Device(device.id)) {
                        let slot = slot as usize;
                        by_slot[slot][counts[slot]] = device.state;
                        counts[slot] += 1;
                    }
                }
                let mut out = [None; SLOTS];
                for (slot, entry) in out.iter_mut().enumerate() {
                    if counts[slot] > 0 {
                        *entry = Some(merge(&by_slot[slot][..counts[slot]]));
                    }
                }
                out
            }
        };
        if self.held {
            // Neutral, never disconnected: a still-connected slot stays
            // `Some` so the guest sees a connected neutral pad (the
            // menu-hold shape), and an unconnected slot stays `None`.
            out.map(|slot| slot.map(|_| PadState::default()))
        } else {
            out
        }
    }

    /// The merged keyboard-and-mouse snapshot for the given time.
    fn keyboard_mouse(&self, now_ms: u64) -> PadState {
        merge_pair(&self.keyboard.state(now_ms), &self.mouse.state(now_ms))
    }

    /// The snapshot a tracked device holds.
    fn device_state_of(&self, id: u64) -> Option<PadState> {
        self.devices
            .iter()
            .flatten()
            .find(|device| device.id == id)
            .map(|device| device.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buttons;
    use crate::keyboard::keycode;

    fn pad(buttons: u16) -> PadState {
        PadState {
            buttons,
            ..PadState::default()
        }
    }

    #[test]
    fn hold_neutralizes_connected_slots_without_disconnecting_them() {
        let mut input = Router::new(InputConfig::default());
        input.connect_device(7);
        input.device_state(7, pad(buttons::B), 0);
        input.key_down(keycode::SPACE, 0);
        input.set_input_hold(true);
        assert!(input.is_input_held());
        assert_eq!(
            input.output(1),
            [Some(PadState::default()), None, None, None]
        );
        assert!(!input.key_down(keycode::RETURN, 2));
        assert!(!input.device_state(7, pad(buttons::Y), 2));
        input.mouse_motion(40.0, 0.0, 2);
        assert_eq!(input.output(3)[0], Some(PadState::default()));
        // Devices are levels: a fresh snapshot after release is live.
        input.set_input_hold(false);
        assert!(!input.is_input_held());
        assert!(input.device_state(7, pad(buttons::Y), 4));
        assert_eq!(input.output(4)[0], Some(pad(buttons::Y)));
    }

    #[test]
    fn press_during_hold_never_reaches_the_guest_after_release() {
        let mut input = Router::new(InputConfig::default());
        input.set_input_hold(true);
        // Pressed and released entirely inside the hold.
        assert!(!input.key_down(keycode::RETURN, 0));
        assert!(!input.key_up(keycode::RETURN, 1));
        assert!(!input.mouse_button(0, true, 1));
        assert!(!input.mouse_button(0, false, 2));
        input.set_input_hold(false);
        assert_eq!(input.output(3)[0], Some(PadState::default()));
        // Held across the release: repeats stay swallowed until key-up,
        // then a fresh press works again.
        input.set_input_hold(true);
        assert!(!input.key_down(keycode::SPACE, 4));
        input.set_input_hold(false);
        assert!(!input.key_down(keycode::SPACE, 5), "repeat is swallowed");
        assert_eq!(input.output(5)[0], Some(PadState::default()));
        assert!(!input.key_up(keycode::SPACE, 6));
        assert!(input.key_down(keycode::SPACE, 7));
        assert_eq!(input.output(7)[0], Some(pad(buttons::A)));
    }

    #[test]
    fn hold_is_independent_of_focus() {
        let mut input = Router::new(InputConfig::default());
        input.set_input_hold(true);
        input.set_focus(true);
        assert!(input.is_input_held());
        assert_eq!(input.output(0)[0], Some(PadState::default()));
        input.set_focus(false);
        input.set_input_hold(false);
        assert!(!input.is_focused());
        assert!(!input.key_down(keycode::SPACE, 1));
        input.set_focus(true);
        assert!(input.key_down(keycode::SPACE, 2));
        assert_eq!(input.output(2)[0], Some(pad(buttons::A)));
    }
}
