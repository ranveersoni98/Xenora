// SPDX-License-Identifier: GPL-3.0-or-later

//! GameController mouse (`GCMouse`) device model.
//!
//! # Verdict
//!
//! Adopt. `GCMouse` is Apple's native GameController access to a physical
//! mouse, available from macOS 11 on Apple Silicon, so it fits Xenora's
//! native-first rule with no compatibility layer. It is also the only
//! GameController mouse API: unlike `GCController` there is exactly one input
//! profile, [`GCMouseInput`](https://developer.apple.com/documentation/gamecontroller/gcmouseinput),
//! which exposes raw pointer deltas, a two-axis scroll cursor, the left
//! button, optional right and middle buttons and an optional array of
//! auxiliary buttons. The class reference is
//! <https://developer.apple.com/documentation/gamecontroller/gcmouse>, and the
//! primary interface is `GCMouse.h` in the macOS SDK
//! (`GameController.framework/Headers/GCMouse.h`), with `GCMouseInput.h` and
//! `GCDeviceCursor.h` beside it.
//!
//! # What this module is
//!
//! This is the CPU-testable half of the integration: a pure, host-agnostic
//! model that turns synthetic [`MouseEvent`]s into a guest-facing
//! [`GuestMouseInput`] snapshot, plus a discovery policy that mirrors the four
//! GameController notifications. It contains no Objective-C, no `unsafe` and
//! no GameController dependency, so it runs anywhere and is covered by a unit
//! test.
//!
//! The model keeps:
//!
//! - per-axis sensitivity and inversion, and a radial dead zone that gates the
//!   raw delta before scaling;
//! - fractional remainders for motion and scroll, so a sensitivity below one
//!   does not lose small deltas;
//! - the left, right and middle buttons and auxiliary buttons, of which only
//!   the first three have guest bits.
//!
//! # What stays in the platform layer
//!
//! The Objective-C connection is not implemented here. It belongs next to the
//! existing GameController binding in `crates/cli/src/controller_input.rs`:
//!
//! - `poll_native_into` (`crates/cli/src/controller_input.rs:2223` at the time
//!   of writing) is the `AnyClass::get` plus `msg_send` idiom, guarded by
//!   `respondsToSelector`. A `GCMouse` binding there would read `+[GCMouse mice]`
//!   and `GCMouse.current`, register the four notification names, and read
//!   `GCMouseInput.mouseMovedHandler`, `scroll`, `leftButton`, `rightButton`,
//!   `middleButton` and `auxiliaryButtons`.
//! - `poll_loop` (`crates/cli/src/controller_input.rs:1873`) is the poll thread
//!   that would drain those events, feed [`GcMouse`] and [`MouseDiscovery`],
//!   and publish the result.
//!
//! Publishing is still missing on the guest side: the GameInput service
//! currently has no mouse device or mouse samples
//! (`crates/loader/src/services/gameinput_v0.rs:1716`), and the guest
//! structure to fill is `xenora_gameinput::MouseState`
//! (`crates/gameinput/src/lib.rs:223`). [`GuestMouseInput`] mirrors that
//! structure field for field because `xenora-input` has no dependencies; the
//! platform layer copies the four fields into the real `MouseState`.
//!
//! # Evidence scope
//!
//! The header documents the API surface, not numeric behaviour. It says the
//! moved-handler deltas are raw and "not affected by mouse sensitivity
//! settings", so the sensitivities here are Xenora's own scaling, not a
//! reproduction of a system setting. The header does not define the sign of
//! `deltaY`, so the model passes deltas through unchanged and the platform
//! layer owns any axis-convention adjustment. The scroll cursor's range is
//! explicitly undefined. No physical mouse has been tested with this model.

use crate::error::ConfigError;

/// Largest scale a sensitivity may carry.
const MAX_SENSITIVITY: f64 = 64.0;

/// Mouse button bit for the primary button, matching the guest model.
pub const MOUSE_BUTTON_LEFT: u8 = 1;
/// Mouse button bit for the secondary button, matching the guest model.
pub const MOUSE_BUTTON_RIGHT: u8 = 2;
/// Mouse button bit for the middle button, matching the guest model.
pub const MOUSE_BUTTON_MIDDLE: u8 = 4;

/// Highest auxiliary button index the held mask can carry.
pub const MAX_AUXILIARY_BUTTON: u8 = 28;

/// One mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// The primary (left) button, always present.
    Left,
    /// The optional secondary (right) button.
    Right,
    /// The optional middle button.
    Middle,
    /// One entry of the optional auxiliary button array, by index.
    Auxiliary(u8),
}

impl MouseButton {
    /// The bit this button occupies in the model's held mask, or `None` for
    /// an auxiliary index the 32-bit mask cannot hold.
    const fn held_mask(self) -> Option<u32> {
        match self {
            Self::Left => Some(1),
            Self::Right => Some(1 << 1),
            Self::Middle => Some(1 << 2),
            Self::Auxiliary(index) => {
                if index <= MAX_AUXILIARY_BUTTON {
                    Some(1 << (3 + index))
                } else {
                    None
                }
            }
        }
    }

    /// The guest `MouseState.buttons` bit this button sets, if any.
    ///
    /// The guest structure defines only the left, right and middle bits
    /// (`crates/gameinput/src/lib.rs:214`), so auxiliary buttons are tracked
    /// host-side and have no guest representation.
    pub const fn guest_bit(self) -> Option<u8> {
        match self {
            Self::Left => Some(MOUSE_BUTTON_LEFT),
            Self::Right => Some(MOUSE_BUTTON_RIGHT),
            Self::Middle => Some(MOUSE_BUTTON_MIDDLE),
            Self::Auxiliary(_) => None,
        }
    }
}

/// The mouse configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct MouseConfig {
    /// Guest x units per raw point of horizontal motion.
    pub sensitivity_x: f64,
    /// Guest y units per raw point of vertical motion.
    pub sensitivity_y: f64,
    /// Wheel units per raw scroll step.
    pub scroll_sensitivity: f64,
    /// Radial dead zone in raw points, applied before sensitivity.
    pub dead_zone: f64,
    /// True when horizontal motion is inverted.
    pub invert_x: bool,
    /// True when vertical motion is inverted.
    pub invert_y: bool,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            sensitivity_x: 1.0,
            sensitivity_y: 1.0,
            scroll_sensitivity: 1.0,
            dead_zone: 0.0,
            invert_x: false,
            invert_y: false,
        }
    }
}

impl MouseConfig {
    /// Checks the configuration against the rules of this module.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when a sensitivity is not a finite number from
    /// 0 to [`MAX_SENSITIVITY`], or when the dead zone is not a finite
    /// non-negative number.
    pub fn validate(&self) -> Result<(), ConfigError> {
        check_sensitivity("horizontal sensitivity", self.sensitivity_x)?;
        check_sensitivity("vertical sensitivity", self.sensitivity_y)?;
        check_sensitivity("scroll sensitivity", self.scroll_sensitivity)?;
        if !self.dead_zone.is_finite() || self.dead_zone < 0.0 {
            return Err(ConfigError::new(format!(
                "dead zone of {} is not a finite non-negative number",
                self.dead_zone
            )));
        }
        Ok(())
    }
}

/// Checks one sensitivity.
fn check_sensitivity(name: &str, value: f64) -> Result<(), ConfigError> {
    if !value.is_finite() || !(0.0..=MAX_SENSITIVITY).contains(&value) {
        return Err(ConfigError::new(format!(
            "{name} of {value} is not a number between 0.0 and {MAX_SENSITIVITY}"
        )));
    }
    Ok(())
}

/// One synthetic event from the platform layer.
///
/// The platform layer turns `GCMouseInput` callbacks into these: the moved
/// handler supplies [`Motion`](Self::Motion), the scroll cursor supplies
/// [`Scroll`](Self::Scroll), and the button inputs supply
/// [`Button`](Self::Button).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseEvent {
    /// Raw pointer motion, in the units the header delivers (see the module
    /// docs on the undocumented sign).
    Motion {
        /// Horizontal delta.
        dx: f64,
        /// Vertical delta.
        dy: f64,
    },
    /// Scroll cursor movement, whose range the header leaves undefined.
    Scroll {
        /// Horizontal scroll.
        dx: f64,
        /// Vertical scroll.
        dy: f64,
    },
    /// A button transition.
    Button {
        /// The button.
        button: MouseButton,
        /// True when the button went down, false when it went up.
        down: bool,
    },
}

/// One guest-facing mouse snapshot.
///
/// This mirrors `xenora_gameinput::MouseState`
/// (`crates/gameinput/src/lib.rs:223`) field for field. The mirror is
/// deliberate: `xenora-input` has no dependencies (see the crate docs), so the
/// platform layer copies the four fields into the real structure when it
/// publishes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GuestMouseInput {
    /// Horizontal pointer delta in guest units.
    pub x: i32,
    /// Vertical pointer delta in guest units.
    pub y: i32,
    /// Vertical wheel delta in guest units.
    pub wheel: i32,
    /// Independent mouse button bits.
    pub buttons: u8,
}

/// One `GCMouse`'s input profile as a pure model.
#[derive(Clone, Debug)]
pub struct GcMouse {
    config: MouseConfig,
    held: u32,
    motion_x: f64,
    motion_y: f64,
    scroll_x: f64,
    scroll_y: f64,
}

impl GcMouse {
    /// Builds a model from a configuration.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when the configuration is refused by
    /// [MouseConfig::validate].
    pub fn new(config: MouseConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self {
            config,
            held: 0,
            motion_x: 0.0,
            motion_y: 0.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
        })
    }

    /// The configuration in use.
    pub fn config(&self) -> &MouseConfig {
        &self.config
    }

    /// Applies one event.
    pub fn apply(&mut self, event: MouseEvent) {
        match event {
            MouseEvent::Motion { dx, dy } => self.motion(dx, dy),
            MouseEvent::Scroll { dx, dy } => self.scroll(dx, dy),
            MouseEvent::Button { button, down } => {
                self.button(button, down);
            }
        }
    }

    /// Records pointer motion.
    ///
    /// A delta that is not finite is ignored. Motion shorter than the dead
    /// zone is dropped whole; a motion exactly at the boundary passes, which
    /// matches the radial dead zone of [crate::mouse]. Surviving motion is
    /// inverted as configured, scaled by the sensitivities and accumulated.
    /// Whole units leave in [Self::state] and the fraction is kept.
    pub fn motion(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        if dx.hypot(dy) < self.config.dead_zone {
            return;
        }
        let mut x = dx * self.config.sensitivity_x;
        let mut y = dy * self.config.sensitivity_y;
        if self.config.invert_x {
            x = -x;
        }
        if self.config.invert_y {
            y = -y;
        }
        self.motion_x += x;
        self.motion_y += y;
    }

    /// Records scroll movement.
    ///
    /// A delta that is not finite is ignored. Both axes are scaled and
    /// accumulated; the guest structure has one wheel axis, so [Self::state]
    /// maps the vertical accumulator to `wheel` and discards the horizontal
    /// one.
    pub fn scroll(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        self.scroll_x += dx * self.config.scroll_sensitivity;
        self.scroll_y += dy * self.config.scroll_sensitivity;
    }

    /// Records a button transition.
    ///
    /// Returns true when the held state changed, false for an unrepeated
    /// event or an auxiliary index above [`MAX_AUXILIARY_BUTTON`].
    pub fn button(&mut self, button: MouseButton, down: bool) -> bool {
        let Some(mask) = button.held_mask() else {
            return false;
        };
        let before = self.held;
        if down {
            self.held |= mask;
        } else {
            self.held &= !mask;
        }
        self.held != before
    }

    /// True when the button is held.
    pub fn button_down(&self, button: MouseButton) -> bool {
        button.held_mask().is_some_and(|mask| self.held & mask != 0)
    }

    /// The guest button bits for the held buttons.
    pub fn buttons(&self) -> u8 {
        let mut out = 0;
        if self.held & 1 != 0 {
            out |= MOUSE_BUTTON_LEFT;
        }
        if self.held & (1 << 1) != 0 {
            out |= MOUSE_BUTTON_RIGHT;
        }
        if self.held & (1 << 2) != 0 {
            out |= MOUSE_BUTTON_MIDDLE;
        }
        out
    }

    /// Takes one guest snapshot: the whole accumulated deltas since the last
    /// snapshot, with the currently held buttons.
    ///
    /// The deltas are drained, the buttons are not. Fractional remainders stay
    /// for the next snapshot.
    pub fn state(&mut self) -> GuestMouseInput {
        let x = take_whole(&mut self.motion_x);
        let y = take_whole(&mut self.motion_y);
        // The guest structure has no horizontal wheel field.
        let _ = take_whole(&mut self.scroll_x);
        let wheel = take_whole(&mut self.scroll_y);
        GuestMouseInput {
            x,
            y,
            wheel,
            buttons: self.buttons(),
        }
    }

    /// Releases every button and drops the pending deltas.
    pub fn release_all(&mut self) {
        self.held = 0;
        self.motion_x = 0.0;
        self.motion_y = 0.0;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
    }
}

/// Takes the whole part of an accumulator, saturating at the `i32` range, and
/// leaves the fraction behind.
fn take_whole(accumulator: &mut f64) -> i32 {
    let units = accumulator
        .trunc()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX));
    let units = units as i32;
    *accumulator -= f64::from(units);
    units
}

/// Largest number of mice the discovery model tracks.
pub const MAX_MICE: usize = 8;

/// A stable host identity for one connected mouse.
///
/// The platform layer supplies it, for example from the `GCMouse` object's
/// address while it is retained, because GameController exposes no vendor or
/// product identifier on the mouse object itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MouseId(pub u64);

/// One discovery event, mirroring a GameController notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseNotification {
    /// A mouse connected; `GCMouseDidConnectNotification`.
    Connected(MouseId),
    /// A mouse disconnected; `GCMouseDidDisconnectNotification`.
    Disconnected(MouseId),
    /// A mouse became the most recently used one;
    /// `GCMouseDidBecomeCurrentNotification`.
    BecameCurrent(MouseId),
    /// A mouse stopped being the most recently used one;
    /// `GCMouseDidStopBeingCurrentNotification`.
    StoppedBeingCurrent(MouseId),
}

impl MouseNotification {
    /// The GameController notification name this event models.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Connected(_) => "GCMouseDidConnectNotification",
            Self::Disconnected(_) => "GCMouseDidDisconnectNotification",
            Self::BecameCurrent(_) => "GCMouseDidBecomeCurrentNotification",
            Self::StoppedBeingCurrent(_) => "GCMouseDidStopBeingCurrentNotification",
        }
    }

    /// The mouse the event is about.
    pub const fn mouse(self) -> MouseId {
        match self {
            Self::Connected(id)
            | Self::Disconnected(id)
            | Self::BecameCurrent(id)
            | Self::StoppedBeingCurrent(id) => id,
        }
    }
}

/// One tracked mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeviceEntry {
    id: MouseId,
    /// Connection order, oldest first.
    sequence: u64,
}

/// The discovery and notification policy for connected mice.
///
/// The policy follows the SDK header, not the shorter class-reference
/// summary: `GCMouse.current` is "the most recently used mouse device", and
/// "if a user actuates a mouse input, that mouse will become the current one".
/// Connecting a mouse therefore does not make it current; [Self::actuate]
/// does. The class reference summary says "the most recent mouse that the user
/// connects", which conflicts with the header, so this model documents which
/// source it follows.
///
/// The policy is deterministic:
///
/// - A connection adds the mouse and emits `Connected` only. A duplicate
///   connection and a connection beyond [`MAX_MICE`] emit nothing.
/// - Actuation of a connected mouse that is not current emits
///   `StoppedBeingCurrent` for the old current mouse, when there is one, then
///   `BecameCurrent` for the new one.
/// - A disconnection emits `Disconnected`, then `StoppedBeingCurrent` when the
///   mouse was current. No other mouse is promoted: the header gives no
///   evidence for that, and the next actuation picks one.
/// - [Self::reconcile] applies disconnections (oldest connection first) and
///   then connections (in snapshot order), so the same snapshot always yields
///   the same events.
///
/// Notification order is this host policy; Apple does not document an order
/// between independent notifications.
#[derive(Clone, Debug, Default)]
pub struct MouseDiscovery {
    devices: Vec<DeviceEntry>,
    current: Option<MouseId>,
    next_sequence: u64,
}

impl MouseDiscovery {
    /// Records a connected mouse.
    pub fn connect(&mut self, id: MouseId) -> Vec<MouseNotification> {
        let mut out = Vec::new();
        if self.is_connected(id) || self.devices.len() >= MAX_MICE {
            return out;
        }
        self.devices.push(DeviceEntry {
            id,
            sequence: self.next_sequence,
        });
        self.next_sequence = self.next_sequence.saturating_add(1);
        out.push(MouseNotification::Connected(id));
        out
    }

    /// Records input from a mouse, which makes it current as the header
    /// describes.
    ///
    /// An unknown mouse changes nothing.
    pub fn actuate(&mut self, id: MouseId) -> Vec<MouseNotification> {
        let mut out = Vec::new();
        if !self.is_connected(id) || self.current == Some(id) {
            return out;
        }
        if let Some(previous) = self.current {
            out.push(MouseNotification::StoppedBeingCurrent(previous));
        }
        self.current = Some(id);
        out.push(MouseNotification::BecameCurrent(id));
        out
    }

    /// Records a disconnected mouse.
    pub fn disconnect(&mut self, id: MouseId) -> Vec<MouseNotification> {
        let mut out = Vec::new();
        let Some(index) = self.devices.iter().position(|device| device.id == id) else {
            return out;
        };
        self.devices.remove(index);
        out.push(MouseNotification::Disconnected(id));
        if self.current == Some(id) {
            self.current = None;
            out.push(MouseNotification::StoppedBeingCurrent(id));
        }
        out
    }

    /// Applies one `+[GCMouse mice]` snapshot (or the notification-driven set
    /// when the platform layer has one).
    ///
    /// Missing mice disconnect in connection order; new mice connect in
    /// snapshot order. Known mice keep their connection order.
    pub fn reconcile(&mut self, present: &[MouseId]) -> Vec<MouseNotification> {
        let mut out = Vec::new();
        let mut missing: Vec<MouseId> = self
            .devices
            .iter()
            .filter(|device| !present.contains(&device.id))
            .map(|device| device.id)
            .collect();
        missing.sort_by_key(|id| self.sequence_of(*id).unwrap_or(u64::MAX));
        for id in missing {
            out.extend(self.disconnect(id));
        }
        for &id in present {
            if !self.is_connected(id) {
                out.extend(self.connect(id));
            }
        }
        out
    }

    /// The most recently actuated mouse, if any.
    pub fn current(&self) -> Option<MouseId> {
        self.current
    }

    /// True when the mouse is connected.
    pub fn is_connected(&self, id: MouseId) -> bool {
        self.devices.iter().any(|device| device.id == id)
    }

    /// The connected mice in connection order.
    pub fn connected(&self) -> impl Iterator<Item = MouseId> + '_ {
        self.devices.iter().map(|device| device.id)
    }

    /// The connection order of a tracked mouse.
    fn sequence_of(&self, id: MouseId) -> Option<u64> {
        self.devices
            .iter()
            .find(|device| device.id == id)
            .map(|device| device.sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GcMouse, GuestMouseInput, MAX_AUXILIARY_BUTTON, MOUSE_BUTTON_LEFT, MOUSE_BUTTON_MIDDLE,
        MouseButton, MouseConfig, MouseDiscovery, MouseEvent, MouseId, MouseNotification,
    };

    fn config() -> MouseConfig {
        MouseConfig {
            sensitivity_x: 0.5,
            sensitivity_y: 2.0,
            scroll_sensitivity: 0.5,
            dead_zone: 0.5,
            invert_x: false,
            invert_y: false,
        }
    }

    #[test]
    fn synthetic_events_drive_the_mouse_and_discovery() {
        let mut mouse = GcMouse::new(config()).expect("configuration is valid");

        // Radial dead zone: 0.4 points is below 0.5 and changes nothing.
        mouse.apply(MouseEvent::Motion { dx: 0.4, dy: 0.0 });
        assert_eq!(mouse.state(), GuestMouseInput::default());

        // Whole units are emitted and the fraction is kept: 4 * 0.5 = 2, then
        // two motions of 0.5 each reach the next whole unit (3 in total).
        mouse.apply(MouseEvent::Motion { dx: 4.0, dy: 0.0 });
        mouse.apply(MouseEvent::Motion { dx: 1.0, dy: 0.0 });
        mouse.apply(MouseEvent::Motion { dx: 1.0, dy: 0.0 });
        // 2 * 2.0 = 4.
        mouse.apply(MouseEvent::Motion { dx: 0.0, dy: 2.0 });
        // Two half notches make one wheel unit; horizontal scroll has no guest field.
        mouse.apply(MouseEvent::Scroll { dx: 2.0, dy: 1.0 });
        mouse.apply(MouseEvent::Scroll { dx: 0.0, dy: 1.0 });

        // Left and middle reach the guest; auxiliary buttons stay host-side.
        assert!(mouse.button(MouseButton::Left, true));
        assert!(mouse.button(MouseButton::Middle, true));
        assert!(mouse.button(MouseButton::Auxiliary(1), true));
        assert!(!mouse.button(MouseButton::Auxiliary(MAX_AUXILIARY_BUTTON + 1), true));
        assert!(mouse.button_down(MouseButton::Auxiliary(1)));

        assert_eq!(
            mouse.state(),
            GuestMouseInput {
                x: 3,
                y: 4,
                wheel: 1,
                buttons: MOUSE_BUTTON_LEFT | MOUSE_BUTTON_MIDDLE,
            }
        );
        // The snapshot drained the deltas but the buttons stay held.
        assert_eq!(
            mouse.state(),
            GuestMouseInput {
                x: 0,
                y: 0,
                wheel: 0,
                buttons: MOUSE_BUTTON_LEFT | MOUSE_BUTTON_MIDDLE,
            }
        );
        mouse.release_all();
        assert_eq!(mouse.state(), GuestMouseInput::default());

        // Discovery follows the SDK header: current follows actuation, not connection.
        let one = MouseId(1);
        let two = MouseId(2);
        let mut discovery = MouseDiscovery::default();
        assert_eq!(
            discovery.connect(one),
            vec![MouseNotification::Connected(one)]
        );
        assert_eq!(discovery.current(), None);
        assert_eq!(
            discovery.actuate(one),
            vec![MouseNotification::BecameCurrent(one)]
        );
        assert_eq!(
            discovery.connect(two),
            vec![MouseNotification::Connected(two)]
        );
        assert_eq!(
            discovery.actuate(two),
            vec![
                MouseNotification::StoppedBeingCurrent(one),
                MouseNotification::BecameCurrent(two),
            ]
        );
        // Repeating the event for the mouse already current changes nothing.
        assert!(discovery.actuate(two).is_empty());
        // A mice() snapshot keeps the known mouse, drops the missing current
        // one and adds the new one in snapshot order.
        assert_eq!(
            discovery.reconcile(&[one, MouseId(3)]),
            vec![
                MouseNotification::Disconnected(two),
                MouseNotification::StoppedBeingCurrent(two),
                MouseNotification::Connected(MouseId(3)),
            ]
        );
        assert_eq!(discovery.current(), None);
        assert_eq!(
            discovery.connected().collect::<Vec<_>>(),
            vec![one, MouseId(3)]
        );
    }
}
