// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyboard to gamepad translation.

use crate::error::ConfigError;
use crate::pad::{Direction, PadState, Target, axis, buttons, is_valid_button};

/// macOS virtual key codes, as published in Carbon `Events.h`.
///
/// A binding names the physical key, not the character it produces. The same
/// physical key drives the same target on every keyboard layout, and modifier
/// state does not change the binding.
pub mod keycode {
    /// `kVK_ANSI_A`.
    pub const ANSI_A: u16 = 0x00;
    /// `kVK_ANSI_S`.
    pub const ANSI_S: u16 = 0x01;
    /// `kVK_ANSI_D`.
    pub const ANSI_D: u16 = 0x02;
    /// `kVK_ANSI_F`.
    pub const ANSI_F: u16 = 0x03;
    /// `kVK_ANSI_G`.
    pub const ANSI_G: u16 = 0x05;
    /// `kVK_ANSI_H`.
    pub const ANSI_H: u16 = 0x04;
    /// `kVK_ANSI_Z`.
    pub const ANSI_Z: u16 = 0x06;
    /// `kVK_ANSI_X`.
    pub const ANSI_X: u16 = 0x07;
    /// `kVK_ANSI_C`.
    pub const ANSI_C: u16 = 0x08;
    /// `kVK_ANSI_V`.
    pub const ANSI_V: u16 = 0x09;
    /// `kVK_ANSI_B`.
    pub const ANSI_B: u16 = 0x0B;
    /// `kVK_ANSI_Q`.
    pub const ANSI_Q: u16 = 0x0C;
    /// `kVK_ANSI_W`.
    pub const ANSI_W: u16 = 0x0D;
    /// `kVK_ANSI_E`.
    pub const ANSI_E: u16 = 0x0E;
    /// `kVK_ANSI_R`.
    pub const ANSI_R: u16 = 0x0F;
    /// `kVK_ANSI_Y`.
    pub const ANSI_Y: u16 = 0x10;
    /// `kVK_ANSI_T`.
    pub const ANSI_T: u16 = 0x11;
    /// `kVK_ANSI_O`.
    pub const ANSI_O: u16 = 0x1F;
    /// `kVK_ANSI_U`.
    pub const ANSI_U: u16 = 0x20;
    /// `kVK_ANSI_I`.
    pub const ANSI_I: u16 = 0x22;
    /// `kVK_ANSI_P`.
    pub const ANSI_P: u16 = 0x23;
    /// `kVK_ANSI_L`.
    pub const ANSI_L: u16 = 0x25;
    /// `kVK_ANSI_J`.
    pub const ANSI_J: u16 = 0x26;
    /// `kVK_ANSI_K`.
    pub const ANSI_K: u16 = 0x28;
    /// `kVK_ANSI_N`.
    pub const ANSI_N: u16 = 0x2D;
    /// `kVK_ANSI_M`.
    pub const ANSI_M: u16 = 0x2E;
    /// `kVK_Return`.
    pub const RETURN: u16 = 0x24;
    /// `kVK_Tab`.
    pub const TAB: u16 = 0x30;
    /// `kVK_Space`.
    pub const SPACE: u16 = 0x31;
    /// `kVK_Delete`, the backspace key.
    pub const DELETE: u16 = 0x33;
    /// `kVK_Escape`.
    pub const ESCAPE: u16 = 0x35;
    /// `kVK_Shift`, the left shift key.
    pub const SHIFT: u16 = 0x38;
    /// `kVK_CapsLock`.
    pub const CAPS_LOCK: u16 = 0x39;
    /// `kVK_Option`, the left Option key.
    pub const OPTION: u16 = 0x3A;
    /// `kVK_Control`, the left Control key.
    pub const CONTROL: u16 = 0x3B;
    /// `kVK_RightShift`.
    pub const RIGHT_SHIFT: u16 = 0x3C;
    /// `kVK_RightOption`.
    pub const RIGHT_OPTION: u16 = 0x3D;
    /// `kVK_RightControl`.
    pub const RIGHT_CONTROL: u16 = 0x3E;
    /// `kVK_ANSI_KeypadPlus`, the numeric keypad's `+`.
    pub const KEYPAD_ADD: u16 = 0x45;
    /// `kVK_ANSI_KeypadEnter`, the numeric keypad's Enter key.
    pub const KP_ENTER: u16 = 0x4C;
    /// `kVK_ANSI_KeypadMinus`, the numeric keypad's `-`.
    pub const KEYPAD_SUBTRACT: u16 = 0x4E;
    /// `kVK_ANSI_Keypad0`.
    pub const KEYPAD_0: u16 = 0x52;
    /// `kVK_ANSI_Keypad4`.
    pub const KEYPAD_4: u16 = 0x56;
    /// `kVK_ANSI_Keypad5`.
    pub const KEYPAD_5: u16 = 0x57;
    /// `kVK_ANSI_Keypad6`.
    pub const KEYPAD_6: u16 = 0x58;
    /// `kVK_ANSI_Keypad7`.
    pub const KEYPAD_7: u16 = 0x59;
    /// `kVK_ANSI_Keypad8`.
    pub const KEYPAD_8: u16 = 0x5B;
    /// `kVK_ANSI_Keypad9`.
    pub const KEYPAD_9: u16 = 0x5C;
    /// `kVK_LeftArrow`.
    pub const LEFT_ARROW: u16 = 0x7B;
    /// `kVK_RightArrow`.
    pub const RIGHT_ARROW: u16 = 0x7C;
    /// `kVK_DownArrow`.
    pub const DOWN_ARROW: u16 = 0x7D;
    /// `kVK_UpArrow`.
    pub const UP_ARROW: u16 = 0x7E;
}

/// Which of the Wine reference launcher's keyboard tables a configuration reproduces.
///
/// the Wine reference launcher (the reference port studied for the Xenora input layer) keeps three
/// layouts: its legacy stand-in pad table, the pre-PR #21 launcher's fixed
/// "Xbox" table, and the editable "Classic PC" profile read from
/// `controls.ini`. [`KeyboardLayout::Pc`] is Xenora's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyboardLayout {
    /// The editable PC profile: `controls.ini`'s defaults, which are LARP's
    /// "Classic PC" profile, mapped to the pad controls the title's prompts
    /// name. This is the comprehensive table.
    #[default]
    Pc,
    /// The pre-PR #21 launcher's fixed keyboard-to-Xbox mapping.
    Xbox,
    /// The original stand-in pad table (`FALLBACK_BUTTONS`).
    Legacy,
}

/// Environment variable selecting a keyboard layout by name
/// (`pc`, `xbox` or `legacy`).
pub const KEYMAP_ENV_VAR: &str = "XENORA_KEYMAP";

impl KeyboardLayout {
    /// Stable lowercase name, as [`Self::parse`] accepts it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pc => "pc",
            Self::Xbox => "xbox",
            Self::Legacy => "legacy",
        }
    }

    /// Parses a layout name, ignoring surrounding whitespace and ASCII case.
    /// An empty or unknown name is the default, [`Self::Pc`], matching
    /// the Wine reference launcher's `WINE_KEYMAP` spelling (its own default is its legacy
    /// table, but Xenora standardizes on the comprehensive PC profile).
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "xbox" => Self::Xbox,
            "legacy" => Self::Legacy,
            _ => Self::Pc,
        }
    }

    /// The layout named by [`KEYMAP_ENV_VAR`], or the default when it is
    /// unset or names nothing known.
    #[must_use]
    pub fn from_env() -> Self {
        Self::parse(&std::env::var(KEYMAP_ENV_VAR).unwrap_or_default())
    }
}

/// The pad controls one key drives in a layout.
type Binding = (u16, Target);

/// The original stand-in pad table: the Wine reference launcher's `FALLBACK_BUTTONS` with its
/// WASD/IJKL sticks, `Z`/`C` triggers and mouse look.
const LEGACY_BINDINGS: &[Binding] = &[
    (keycode::ESCAPE, Target::Button(buttons::START)),
    (keycode::TAB, Target::Button(buttons::BACK)),
    (keycode::RETURN, Target::Button(buttons::A)),
    (keycode::DELETE, Target::Button(buttons::B)),
    (keycode::ANSI_X, Target::Button(buttons::X)),
    (keycode::ANSI_Y, Target::Button(buttons::Y)),
    (keycode::UP_ARROW, Target::Button(buttons::DPAD_UP)),
    (keycode::DOWN_ARROW, Target::Button(buttons::DPAD_DOWN)),
    (keycode::LEFT_ARROW, Target::Button(buttons::DPAD_LEFT)),
    (keycode::RIGHT_ARROW, Target::Button(buttons::DPAD_RIGHT)),
    (keycode::ANSI_Q, Target::Button(buttons::LEFT_SHOULDER)),
    (keycode::ANSI_E, Target::Button(buttons::RIGHT_SHOULDER)),
    (keycode::ANSI_F, Target::Button(buttons::LEFT_THUMB)),
    (keycode::ANSI_H, Target::Button(buttons::RIGHT_THUMB)),
    (keycode::ANSI_Z, Target::LeftTrigger),
    (keycode::ANSI_C, Target::RightTrigger),
    (keycode::ANSI_W, Target::LeftStick(Direction::Up)),
    (keycode::ANSI_A, Target::LeftStick(Direction::Left)),
    (keycode::ANSI_S, Target::LeftStick(Direction::Down)),
    (keycode::ANSI_D, Target::LeftStick(Direction::Right)),
    (keycode::ANSI_I, Target::RightStick(Direction::Up)),
    (keycode::ANSI_J, Target::RightStick(Direction::Left)),
    (keycode::ANSI_K, Target::RightStick(Direction::Down)),
    (keycode::ANSI_L, Target::RightStick(Direction::Right)),
];

/// The pre-PR #21 launcher table: the Wine reference launcher's `XBOX_BUTTONS` with its
/// WASD/IJKL sticks.
const XBOX_BINDINGS: &[Binding] = &[
    (keycode::ESCAPE, Target::Button(buttons::START)),
    (keycode::ANSI_P, Target::Button(buttons::START)),
    (keycode::ANSI_V, Target::Button(buttons::BACK)),
    (keycode::SHIFT, Target::Button(buttons::A)),
    (keycode::RIGHT_SHIFT, Target::Button(buttons::A)),
    (keycode::RETURN, Target::Button(buttons::A)),
    (keycode::ANSI_R, Target::Button(buttons::B)),
    (keycode::DELETE, Target::Button(buttons::B)),
    (keycode::SPACE, Target::Button(buttons::X)),
    (keycode::ANSI_F, Target::Button(buttons::Y)),
    (keycode::TAB, Target::Button(buttons::LEFT_SHOULDER)),
    (keycode::ANSI_Q, Target::Button(buttons::RIGHT_SHOULDER)),
    (keycode::ANSI_E, Target::Button(buttons::RIGHT_SHOULDER)),
    (keycode::CONTROL, Target::Button(buttons::LEFT_THUMB)),
    (keycode::ANSI_C, Target::Button(buttons::LEFT_THUMB)),
    (keycode::ANSI_Z, Target::Button(buttons::RIGHT_THUMB)),
    (keycode::UP_ARROW, Target::Button(buttons::DPAD_UP)),
    (keycode::DOWN_ARROW, Target::Button(buttons::DPAD_DOWN)),
    (keycode::LEFT_ARROW, Target::Button(buttons::DPAD_LEFT)),
    (keycode::RIGHT_ARROW, Target::Button(buttons::DPAD_RIGHT)),
    (keycode::ANSI_W, Target::LeftStick(Direction::Up)),
    (keycode::ANSI_A, Target::LeftStick(Direction::Left)),
    (keycode::ANSI_S, Target::LeftStick(Direction::Down)),
    (keycode::ANSI_D, Target::LeftStick(Direction::Right)),
    (keycode::ANSI_I, Target::RightStick(Direction::Up)),
    (keycode::ANSI_J, Target::RightStick(Direction::Left)),
    (keycode::ANSI_K, Target::RightStick(Direction::Down)),
    (keycode::ANSI_L, Target::RightStick(Direction::Right)),
];

/// The PC profile as a context-free keyboard table.
///
/// Each entry is a `controls.ini` default mapped to the pad control the
/// title's prompt for that action shows (the Wine reference launcher's `prompt_keys` table in
/// `gameinput.rs`), plus the mode-specific keys that do not collide with a
/// walking binding. the Wine reference launcher applies these through title state (driving,
/// flying, map, weapon wheel); Xenora's translator has no title state, so
/// the on-foot prompt meaning wins when one key means different things in
/// different modes. The ambiguous keys are listed in
/// `docs/coordination/input-campaign.md`.
const PC_BINDINGS: &[Binding] = &[
    // menu, pause
    (keycode::ESCAPE, Target::Button(buttons::START)),
    (keycode::ANSI_P, Target::Button(buttons::START)),
    // view, map
    (keycode::ANSI_M, Target::Button(buttons::BACK)),
    // confirm, sprint, handbrake (the keypad Enter is VK_RETURN on Windows,
    // so the Wine reference launcher's `confirm = ENTER` covers it too)
    (keycode::RETURN, Target::Button(buttons::A)),
    (keycode::KP_ENTER, Target::Button(buttons::A)),
    (keycode::SPACE, Target::Button(buttons::A)),
    // cancel, reload
    (keycode::DELETE, Target::Button(buttons::B)),
    (keycode::CONTROL, Target::Button(buttons::B)),
    // jump
    (keycode::ANSI_B, Target::Button(buttons::X)),
    // enter_vehicle
    (keycode::ANSI_F, Target::Button(buttons::Y)),
    (keycode::ANSI_E, Target::Button(buttons::Y)),
    // dpad_up/down/left/right
    (keycode::UP_ARROW, Target::Button(buttons::DPAD_UP)),
    (keycode::ANSI_T, Target::Button(buttons::DPAD_UP)),
    (keycode::DOWN_ARROW, Target::Button(buttons::DPAD_DOWN)),
    (keycode::ANSI_U, Target::Button(buttons::DPAD_DOWN)),
    (keycode::LEFT_ARROW, Target::Button(buttons::DPAD_LEFT)),
    (keycode::ANSI_O, Target::Button(buttons::DPAD_LEFT)),
    (keycode::RIGHT_ARROW, Target::Button(buttons::DPAD_RIGHT)),
    (keycode::ANSI_Y, Target::Button(buttons::DPAD_RIGHT)),
    // weapon_wheel
    (keycode::TAB, Target::Button(buttons::LEFT_SHOULDER)),
    // cover
    (keycode::ANSI_Q, Target::Button(buttons::RIGHT_SHOULDER)),
    // crouch (both Shift keys stand for either side)
    (keycode::SHIFT, Target::Button(buttons::LEFT_THUMB)),
    (keycode::RIGHT_SHIFT, Target::Button(buttons::LEFT_THUMB)),
    // look_behind
    (keycode::ANSI_N, Target::Button(buttons::RIGHT_THUMB)),
    // aim
    (keycode::ANSI_Z, Target::LeftTrigger),
    // focus: both sticks pressed, on X and Caps Lock
    (keycode::ANSI_X, Target::Button(buttons::LEFT_THUMB)),
    (keycode::ANSI_X, Target::Button(buttons::RIGHT_THUMB)),
    (keycode::CAPS_LOCK, Target::Button(buttons::LEFT_THUMB)),
    (keycode::CAPS_LOCK, Target::Button(buttons::RIGHT_THUMB)),
    // move/sticks
    (keycode::ANSI_W, Target::LeftStick(Direction::Up)),
    (keycode::ANSI_A, Target::LeftStick(Direction::Left)),
    (keycode::ANSI_S, Target::LeftStick(Direction::Down)),
    (keycode::ANSI_D, Target::LeftStick(Direction::Right)),
    (keycode::ANSI_I, Target::RightStick(Direction::Up)),
    (keycode::ANSI_J, Target::RightStick(Direction::Left)),
    (keycode::ANSI_K, Target::RightStick(Direction::Down)),
    (keycode::ANSI_L, Target::RightStick(Direction::Right)),
    // horn / flight_gear, headlights
    (keycode::ANSI_G, Target::Button(buttons::LEFT_THUMB)),
    (keycode::ANSI_H, Target::Button(buttons::X)),
    // spin: the sticks pushed towards each other
    (keycode::ANSI_V, Target::LeftStick(Direction::Right)),
    (keycode::ANSI_V, Target::RightStick(Direction::Left)),
    // flight throttle and keypad controls
    (keycode::KEYPAD_ADD, Target::RightTrigger),
    (keycode::KEYPAD_SUBTRACT, Target::LeftTrigger),
    (keycode::KEYPAD_0, Target::Button(buttons::RIGHT_SHOULDER)),
    (keycode::KEYPAD_4, Target::LeftStick(Direction::Left)),
    (keycode::KEYPAD_6, Target::LeftStick(Direction::Right)),
    (keycode::KEYPAD_7, Target::Button(buttons::X)),
    (keycode::KEYPAD_9, Target::Button(buttons::B)),
    (keycode::KEYPAD_8, Target::LeftStick(Direction::Down)),
    (keycode::KEYPAD_5, Target::LeftStick(Direction::Up)),
];

/// The largest number of bindings a keyboard configuration may hold.
const MAX_BINDINGS: usize = 64;

/// The largest ramp length a keyboard configuration may hold, in milliseconds.
const MAX_RAMP_MS: u32 = 10_000;

/// The largest macOS virtual key code.
const MAX_KEY_CODE: u16 = 0x7F;

/// The number of key-code slots in the by-key binding index.
const KEY_SLOTS: usize = MAX_KEY_CODE as usize + 1;

/// The number of 64-bit words in the held-key bitmap.
const KEY_WORDS: usize = KEY_SLOTS.div_ceil(64);

/// One binding: a physical macOS key and the gamepad target it drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyBinding {
    /// The macOS virtual key code of the physical key.
    pub key: u16,
    /// What the key drives while it is held.
    pub target: Target,
}

/// The keyboard configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyboardConfig {
    /// The bindings, in the order the caller listed them.
    pub bindings: Vec<KeyBinding>,
    /// The linear ramp time for stick directions, in milliseconds. Zero means
    /// an instant deflection.
    pub ramp_ms: u32,
    /// The scale applied to keyboard stick deflection, from 0.0 to 1.0.
    pub stick_magnitude: f64,
}

impl Default for KeyboardConfig {
    /// The PC layout ([`KeyboardLayout::Pc`]), Xenora's default.
    fn default() -> Self {
        Self::for_layout(KeyboardLayout::default())
    }
}

impl KeyboardConfig {
    /// The bindings of one of the Wine reference launcher's keyboard layouts, with no ramp and
    /// full stick magnitude.
    ///
    /// [`KeyboardLayout::Pc`] is the comprehensive profile; the other two
    /// reproduce the Wine reference launcher's fixed stand-in tables. Each table's docs name its
    /// source.
    #[must_use]
    pub fn for_layout(layout: KeyboardLayout) -> Self {
        let table: &[Binding] = match layout {
            KeyboardLayout::Pc => PC_BINDINGS,
            KeyboardLayout::Xbox => XBOX_BINDINGS,
            KeyboardLayout::Legacy => LEGACY_BINDINGS,
        };
        let bindings = table
            .iter()
            .map(|&(key, target)| KeyBinding { key, target })
            .collect();
        Self {
            bindings,
            ramp_ms: 0,
            stick_magnitude: 1.0,
        }
    }
}

impl KeyboardConfig {
    /// Checks the configuration against the rules of this crate.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when there are more than 64 bindings, when a key
    /// code is above 0x7F, when a button target does not name exactly one
    /// public XInput bit, when the ramp is longer than ten seconds, or when the
    /// stick magnitude is not a number from 0.0 to 1.0.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.bindings.len() > MAX_BINDINGS {
            return Err(ConfigError::new(format!(
                "a keyboard configuration holds at most {MAX_BINDINGS} bindings, this one holds {}",
                self.bindings.len()
            )));
        }
        for binding in &self.bindings {
            if binding.key > MAX_KEY_CODE {
                return Err(ConfigError::new(format!(
                    "key code {:#04X} is above the macOS virtual key range",
                    binding.key
                )));
            }
            if let Target::Button(bit) = binding.target
                && !is_valid_button(bit)
            {
                return Err(ConfigError::new(format!(
                    "button target {bit:#06X} does not name exactly one public XInput bit"
                )));
            }
        }
        if self.ramp_ms > MAX_RAMP_MS {
            return Err(ConfigError::new(format!(
                "ramp of {} ms is longer than the {MAX_RAMP_MS} ms limit",
                self.ramp_ms
            )));
        }
        if !self.stick_magnitude.is_finite() || !(0.0..=1.0).contains(&self.stick_magnitude) {
            return Err(ConfigError::new(format!(
                "stick magnitude {} is not a number from 0.0 to 1.0",
                self.stick_magnitude
            )));
        }
        Ok(())
    }

    /// The keys that drive more than one target.
    ///
    /// A key bound twice to the same target is not a duplicate. Two keys that
    /// share one target are not duplicates either. The list is sorted and holds
    /// each key once, so a settings screen can warn about it.
    pub fn duplicate_keys(&self) -> Vec<u16> {
        let mut keys: Vec<u16> = Vec::new();
        for binding in &self.bindings {
            let conflicting = self
                .bindings
                .iter()
                .any(|other| other.key == binding.key && other.target != binding.target);
            if conflicting && !keys.contains(&binding.key) {
                keys.push(binding.key);
            }
        }
        keys.sort_unstable();
        keys
    }
}

/// Turns keyboard events into a gamepad snapshot.
///
/// The translator holds no clock of its own: every call carries the current
/// time in milliseconds, so the same event script always produces the same
/// snapshot.
pub struct KeyboardTranslator {
    config: KeyboardConfig,
    /// Bit `k` of word `k / 64` is set while key `k` is held.
    ///
    /// A bitmap makes the held test, the press and the release O(1), and
    /// `state` walks exactly the held keys. The walk order is key-code
    /// order, which is no significant order: every snapshot rule (button
    /// OR, trigger set, per-direction maximum) is order-independent.
    held: [u64; KEY_WORDS],
    /// The press time of each held key, in milliseconds, indexed by key
    /// code. Only entries whose `held` bit is set are meaningful.
    pressed_at: [u64; KEY_SLOTS],
    /// The bindings grouped by key code, preserving configuration order
    /// within each key.
    grouped: [Option<KeyBinding>; MAX_BINDINGS],
    /// `(start, count)` of each key code's bindings in `grouped`.
    spans: [(u8, u8); KEY_SLOTS],
}

impl KeyboardTranslator {
    /// Builds a translator from a configuration.
    ///
    /// # Errors
    ///
    /// Returns a [ConfigError] when the configuration is refused by
    /// [KeyboardConfig::validate].
    pub fn try_new(config: KeyboardConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        // Group the bindings by key code once, here, so the per-poll
        // snapshot reads only the bindings of keys actually held
        // instead of scanning every binding for every held key.
        let mut spans = [(0_u8, 0_u8); KEY_SLOTS];
        for binding in &config.bindings {
            spans[binding.key as usize].1 += 1;
        }
        let mut start = 0_u16;
        for span in &mut spans {
            span.0 = start as u8;
            start += u16::from(span.1);
        }
        let mut grouped = [None; MAX_BINDINGS];
        let mut cursors = [0_usize; KEY_SLOTS];
        for (index, span) in spans.iter().enumerate() {
            cursors[index] = usize::from(span.0);
        }
        for binding in &config.bindings {
            let at = &mut cursors[binding.key as usize];
            grouped[*at] = Some(*binding);
            *at += 1;
        }
        Ok(Self {
            config,
            held: [0; KEY_WORDS],
            pressed_at: [0; KEY_SLOTS],
            grouped,
            spans,
        })
    }

    /// Builds a translator from a configuration, panicking on an invalid one.
    ///
    /// # Panics
    ///
    /// Panics when the configuration is refused by [KeyboardConfig::validate].
    pub fn new(config: KeyboardConfig) -> Self {
        match Self::try_new(config) {
            Ok(translator) => translator,
            Err(error) => panic!("invalid keyboard configuration: {error}"),
        }
    }

    /// The configuration in use.
    pub fn config(&self) -> &KeyboardConfig {
        &self.config
    }

    /// True when the key has a binding.
    pub(crate) fn is_bound(&self, key: u16) -> bool {
        (key as usize) < KEY_SLOTS && self.spans[key as usize].1 > 0
    }

    /// The bindings of one key, in configuration order.
    fn bindings_of(&self, key: u16) -> &[Option<KeyBinding>] {
        if (key as usize) >= KEY_SLOTS {
            return &[];
        }
        let (start, count) = self.spans[key as usize];
        &self.grouped[start as usize..start as usize + count as usize]
    }

    /// True when the key is currently held.
    pub(crate) fn is_held(&self, key: u16) -> bool {
        let index = key as usize;
        index < KEY_SLOTS && self.held[index / 64] & (1 << (index % 64)) != 0
    }

    /// Records a key-down event.
    ///
    /// Returns false when the key has no binding, and then nothing changes. A
    /// repeated key-down for a key that is already held keeps the original
    /// press time, so it does not restart the ramp.
    pub fn key_down(&mut self, key: u16, now_ms: u64) -> bool {
        if !self.is_bound(key) {
            return false;
        }
        if self.is_held(key) {
            return true;
        }
        let index = key as usize;
        self.held[index / 64] |= 1 << (index % 64);
        self.pressed_at[index] = now_ms;
        true
    }

    /// Records a key-up event.
    ///
    /// Returns false when the key has no binding, and then nothing changes. A
    /// key-up for a key that is not held changes nothing.
    pub fn key_up(&mut self, key: u16, _now_ms: u64) -> bool {
        // A released key drives nothing, so the release time is unused.
        if !self.is_bound(key) {
            return false;
        }
        let index = key as usize;
        self.held[index / 64] &= !(1 << (index % 64));
        true
    }

    /// Releases every held key.
    pub fn release_all(&mut self) {
        self.held = [0; KEY_WORDS];
    }

    /// True when at least one bound key is held.
    pub fn is_active(&self) -> bool {
        self.held != [0; KEY_WORDS]
    }

    /// The gamepad snapshot for the given time, in milliseconds.
    pub fn state(&self, now_ms: u64) -> PadState {
        let mut state = PadState::default();
        let mut left = [0.0_f64; 4];
        let mut right = [0.0_f64; 4];

        for (word_index, mut bits) in self.held.iter().copied().enumerate() {
            while bits != 0 {
                let key = (word_index * 64 + bits.trailing_zeros() as usize) as u16;
                bits &= bits - 1;
                // Only stick directions read the ramp factor, so it is
                // computed at most once per held key and never for a key
                // that drives only buttons or triggers. Without a ramp it
                // is the constant 1.0 and `pressed_at` is not read at all.
                let mut factor = None;
                for binding in self.bindings_of(key).iter().flatten() {
                    match binding.target {
                        Target::Button(bit) => state.buttons |= bit,
                        Target::LeftTrigger => state.left_trigger = u8::MAX,
                        Target::RightTrigger => state.right_trigger = u8::MAX,
                        Target::LeftStick(direction) => {
                            let factor = *factor.get_or_insert_with(|| self.ramp(now_ms, key));
                            let index = direction_index(direction);
                            left[index] = left[index].max(factor);
                        }
                        Target::RightStick(direction) => {
                            let factor = *factor.get_or_insert_with(|| self.ramp(now_ms, key));
                            let index = direction_index(direction);
                            right[index] = right[index].max(factor);
                        }
                    }
                }
            }
        }

        // All-zero factors give exactly (0, 0) on both sticks, so a
        // button-only snapshot skips the axis shaping entirely.
        if left != [0.0; 4] || right != [0.0; 4] {
            let (left_x, left_y) = stick_vector(&left, self.config.stick_magnitude);
            let (right_x, right_y) = stick_vector(&right, self.config.stick_magnitude);
            state.left_x = left_x;
            state.left_y = left_y;
            state.right_x = right_x;
            state.right_y = right_y;
        }
        state
    }

    /// The ramp share of one held key, with the no-ramp case folded in.
    fn ramp(&self, now_ms: u64, key: u16) -> f64 {
        if self.config.ramp_ms == 0 {
            1.0
        } else {
            self.ramp_factor(now_ms, self.pressed_at[key as usize])
        }
    }

    /// The share of a full deflection a key has reached at the given time.
    fn ramp_factor(&self, now_ms: u64, pressed_at: u64) -> f64 {
        if self.config.ramp_ms == 0 {
            return 1.0;
        }
        let elapsed = now_ms.saturating_sub(pressed_at) as f64;
        (elapsed / f64::from(self.config.ramp_ms)).min(1.0)
    }
}

/// The index of a direction in the per-direction factor arrays.
fn direction_index(direction: Direction) -> usize {
    match direction {
        Direction::Up => 0,
        Direction::Down => 1,
        Direction::Left => 2,
        Direction::Right => 3,
    }
}

/// Turns per-direction factors into one thumb stick pair.
///
/// Opposite directions cancel, a diagonal is normalized to unit length and the
/// magnitude scales the result.
fn stick_vector(factors: &[f64; 4], magnitude: f64) -> (i16, i16) {
    let mut x = factors[3] - factors[2];
    let mut y = factors[0] - factors[1];
    // Factors lie in 0..=1 (see `ramp_factor`), so an axis-aligned
    // vector has length at most 1 and never normalizes; skipping the
    // `hypot` there gives the identical result.
    if x != 0.0 && y != 0.0 {
        let length = x.hypot(y);
        if length > 1.0 {
            x /= length;
            y /= length;
        }
    }
    (axis(x * magnitude), axis(y * magnitude))
}

#[cfg(test)]
mod tests {
    use super::{KeyBinding, KeyboardConfig, KeyboardTranslator, Target, keycode};
    use crate::pad::buttons;

    #[test]
    fn keypad_enter_is_bound_to_a_like_return() {
        let config = KeyboardConfig::default();
        assert!(
            config
                .bindings
                .iter()
                .any(|binding| binding.key == keycode::KP_ENTER
                    && binding.target == Target::Button(buttons::A)),
            "default config binds KP_ENTER (0x4C) to A"
        );
        let mut translator = KeyboardTranslator::new(config);
        assert!(translator.key_down(keycode::KP_ENTER, 0));
        assert_eq!(translator.state(0).buttons, buttons::A);
        assert!(translator.key_up(keycode::KP_ENTER, 8));
        assert_eq!(translator.state(8).buttons, 0);
    }

    #[test]
    fn pc_layout_follows_the_wine-reference_prompt_table() {
        // Pinned against the guest bit widths in `crate::pad::buttons`:
        // the PC profile maps controls.ini's defaults to the controls the
        // title prompts show. Tab is the weapon wheel (LB), Esc is the menu
        // (Start), F enters a vehicle (Y), H is headlights (X), Q is cover
        // (RB) and M is the view (Back).
        let mut translator = KeyboardTranslator::new(KeyboardConfig::default());
        assert!(translator.key_down(keycode::TAB, 0));
        assert_eq!(translator.state(0).buttons, buttons::LEFT_SHOULDER);
        assert!(translator.key_up(keycode::TAB, 1));
        assert!(translator.key_down(keycode::ESCAPE, 1));
        assert_eq!(translator.state(1).buttons, buttons::START);
        assert!(translator.key_up(keycode::ESCAPE, 2));
        assert!(translator.key_down(keycode::ANSI_F, 2));
        assert_eq!(translator.state(2).buttons, buttons::Y);
        assert!(translator.key_up(keycode::ANSI_F, 3));
        assert!(translator.key_down(keycode::ANSI_H, 3));
        assert_eq!(translator.state(3).buttons, buttons::X);
        assert!(translator.key_up(keycode::ANSI_H, 4));
        assert!(translator.key_down(keycode::ANSI_Q, 4));
        assert_eq!(translator.state(4).buttons, buttons::RIGHT_SHOULDER);
        assert!(translator.key_up(keycode::ANSI_Q, 5));
        assert!(translator.key_down(keycode::ANSI_M, 5));
        assert_eq!(translator.state(5).buttons, buttons::BACK);
    }

    #[test]
    fn layout_names_select_their_tables() {
        use super::KeyboardLayout;
        assert_eq!(KeyboardLayout::parse(""), KeyboardLayout::Pc);
        assert_eq!(KeyboardLayout::parse(" PC "), KeyboardLayout::Pc);
        assert_eq!(KeyboardLayout::parse("xbox"), KeyboardLayout::Xbox);
        assert_eq!(KeyboardLayout::parse("Legacy"), KeyboardLayout::Legacy);
        assert_eq!(KeyboardLayout::parse("bogus"), KeyboardLayout::Pc);
        for layout in [
            KeyboardLayout::Pc,
            KeyboardLayout::Xbox,
            KeyboardLayout::Legacy,
        ] {
            KeyboardConfig::for_layout(layout).validate().unwrap();
        }
        // The legacy table is the Wine reference launcher's stand-in pad: Tab is View, F and H
        // are the stick clicks, Z and C the triggers.
        let legacy = KeyboardConfig::for_layout(KeyboardLayout::Legacy);
        let mut translator = KeyboardTranslator::new(legacy);
        translator.key_down(keycode::TAB, 0);
        translator.key_down(keycode::ANSI_F, 0);
        translator.key_down(keycode::ANSI_Z, 0);
        let state = translator.state(0);
        assert_eq!(state.buttons, buttons::BACK | buttons::LEFT_THUMB);
        assert_eq!(state.left_trigger, u8::MAX);
        // The Xbox table presses A with both Shift keys and X with Space.
        let mut translator =
            KeyboardTranslator::new(KeyboardConfig::for_layout(KeyboardLayout::Xbox));
        translator.key_down(keycode::SHIFT, 0);
        translator.key_down(keycode::SPACE, 0);
        assert_eq!(translator.state(0).buttons, buttons::A | buttons::X);
    }

    #[test]
    fn releasing_keys_out_of_press_order_leaves_the_others_held() {
        // Mixed words of the held bitmap (0x0D and 0x31 are in word 0,
        // 0x7B and 0x7E in word 1) and mixed target kinds: a release must
        // clear exactly its own key, whatever position it had.
        let mut translator = KeyboardTranslator::new(KeyboardConfig::default());
        for key in [
            keycode::ANSI_W,
            keycode::UP_ARROW,
            keycode::SPACE,
            keycode::LEFT_ARROW,
            keycode::ANSI_Z,
        ] {
            assert!(translator.key_down(key, 0), "key {key:#x} is bound");
        }
        // Release the most recent keys first, then an older one.
        assert!(translator.key_up(keycode::ANSI_Z, 1));
        assert!(translator.key_up(keycode::LEFT_ARROW, 1));
        assert!(translator.key_up(keycode::UP_ARROW, 1));
        let state = translator.state(1);
        assert_eq!(state.buttons, buttons::A);
        assert_eq!(state.left_trigger, 0);
        assert_eq!((state.left_x, state.left_y), (0, 32767));
        assert!(translator.is_active());
        // A repeat of a held key changes nothing, and the last releases
        // empty the set.
        assert!(translator.key_down(keycode::ANSI_W, 2));
        assert!(translator.key_up(keycode::ANSI_W, 1));
        assert!(translator.key_up(keycode::SPACE, 1));
        assert!(!translator.is_active());
        assert_eq!(translator.state(1).left_y, 0);
    }

    #[test]
    fn a_full_binding_table_is_tracked_across_both_bitmap_words() {
        // 64 bindings at even key codes 0x00..=0x7E: the exact capacity,
        // spread over both 64-bit words of the held bitmap.
        let bindings = (0..64)
            .map(|index| KeyBinding {
                key: index * 2,
                target: Target::Button(buttons::A),
            })
            .collect();
        let mut translator = KeyboardTranslator::new(KeyboardConfig {
            bindings,
            ..KeyboardConfig::default()
        });
        for index in 0..64 {
            assert!(translator.key_down(index * 2, 0));
        }
        assert_eq!(translator.state(0).buttons, buttons::A);
        // Releasing the keys of the second word leaves the first word set.
        for index in 32..64 {
            assert!(translator.key_up(index * 2, 1));
        }
        for index in 0..32 {
            assert!(translator.is_held(index * 2), "key {:#x}", index * 2);
        }
        for index in 32..64 {
            assert!(!translator.is_held(index * 2), "key {:#x}", index * 2);
        }
        assert_eq!(translator.state(1).buttons, buttons::A);
        for index in 0..32 {
            assert!(translator.key_up(index * 2, 2));
        }
        assert!(!translator.is_active());
    }

    /// The held-key walk before the optimization, kept as the oracle the
    /// equivalence tests compare the current walk with.
    fn state_reference(translator: &KeyboardTranslator, now_ms: u64) -> crate::pad::PadState {
        use super::{direction_index, stick_vector};
        let mut state = crate::pad::PadState::default();
        let mut left = [0.0_f64; 4];
        let mut right = [0.0_f64; 4];
        for (word_index, mut bits) in translator.held.iter().copied().enumerate() {
            while bits != 0 {
                let key = (word_index * 64 + bits.trailing_zeros() as usize) as u16;
                bits &= bits - 1;
                let factor = translator.ramp_factor(now_ms, translator.pressed_at[key as usize]);
                for binding in translator.bindings_of(key).iter().flatten() {
                    match binding.target {
                        Target::Button(bit) => state.buttons |= bit,
                        Target::LeftTrigger => state.left_trigger = u8::MAX,
                        Target::RightTrigger => state.right_trigger = u8::MAX,
                        Target::LeftStick(direction) => {
                            let index = direction_index(direction);
                            left[index] = left[index].max(factor);
                        }
                        Target::RightStick(direction) => {
                            let index = direction_index(direction);
                            right[index] = right[index].max(factor);
                        }
                    }
                }
            }
        }
        let (left_x, left_y) = stick_vector(&left, translator.config.stick_magnitude);
        let (right_x, right_y) = stick_vector(&right, translator.config.stick_magnitude);
        state.left_x = left_x;
        state.left_y = left_y;
        state.right_x = right_x;
        state.right_y = right_y;
        state
    }

    /// Compares the optimized walk with the reference walk at one time.
    fn assert_same_walk(translator: &KeyboardTranslator, now_ms: u64, context: &str) {
        assert_eq!(
            translator.state(now_ms),
            state_reference(translator, now_ms),
            "{context} at {now_ms} ms"
        );
    }

    #[test]
    fn optimized_walk_matches_the_reference_walk() {
        use super::KeyboardLayout;
        let times = [0_u64, 1, 50, 100, 1000];
        for layout in [
            KeyboardLayout::Pc,
            KeyboardLayout::Xbox,
            KeyboardLayout::Legacy,
        ] {
            for ramp_ms in [0_u32, 100] {
                for magnitude in [1.0, 0.5] {
                    let config = KeyboardConfig {
                        ramp_ms,
                        stick_magnitude: magnitude,
                        ..KeyboardConfig::for_layout(layout)
                    };
                    let context =
                        format!("layout {layout:?}, ramp {ramp_ms}, magnitude {magnitude}");
                    let mut unique: Vec<u16> =
                        config.bindings.iter().map(|binding| binding.key).collect();
                    unique.sort_unstable();
                    unique.dedup();
                    // Every bound key alone, pressed at its own time so a
                    // ramp gives each key a different factor.
                    for (index, &key) in unique.iter().enumerate() {
                        let mut translator = KeyboardTranslator::new(config.clone());
                        assert!(translator.key_down(key, index as u64 % 7));
                        for now in times {
                            assert_same_walk(&translator, now, &context);
                        }
                    }
                    // Every pair of bound keys, the second pressed later.
                    for (index, &first) in unique.iter().enumerate() {
                        for &second in &unique[index + 1..] {
                            let mut translator = KeyboardTranslator::new(config.clone());
                            assert!(translator.key_down(first, 0));
                            assert!(translator.key_down(second, 30));
                            for now in times {
                                assert_same_walk(&translator, now, &context);
                            }
                        }
                    }
                    // Every bound key at once, with releases in reverse.
                    let mut translator = KeyboardTranslator::new(config.clone());
                    for (index, &key) in unique.iter().enumerate() {
                        assert!(translator.key_down(key, index as u64 * 3));
                    }
                    for now in times {
                        assert_same_walk(&translator, now, &context);
                    }
                    for &key in unique.iter().rev() {
                        assert!(translator.key_up(key, 500));
                        assert_same_walk(&translator, 500, &context);
                    }
                }
            }
        }
    }

    #[test]
    fn optimized_walk_matches_the_reference_walk_over_a_random_event_script() {
        let mut translator = KeyboardTranslator::new(KeyboardConfig {
            ramp_ms: 100,
            ..KeyboardConfig::default()
        });
        let mut seed = 0x1234_5678_9ABC_DEF0_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        for step in 0..5_000 {
            let key = (next() % 0x80) as u16;
            let now = step as u64 * 3;
            if next() % 2 == 0 {
                translator.key_down(key, now);
            } else {
                translator.key_up(key, now);
            }
            assert_same_walk(&translator, now, &format!("script step {step}"));
        }
    }

    #[test]
    fn release_all_clears_the_held_set_and_a_late_key_up_changes_nothing() {
        let mut translator = KeyboardTranslator::new(KeyboardConfig {
            ramp_ms: 100,
            ..KeyboardConfig::default()
        });
        assert!(translator.key_down(keycode::ANSI_D, 0));
        assert!(translator.key_down(keycode::SPACE, 0));
        translator.release_all();
        assert!(!translator.is_active());
        assert_eq!(translator.state(50).left_x, 0);
        // A key-up for a key released by `release_all` is a no-op.
        assert!(translator.key_up(keycode::ANSI_D, 60));
        assert!(!translator.is_active());
        // A fresh press restarts the ramp from its own time.
        assert!(translator.key_down(keycode::ANSI_D, 100));
        assert_eq!(translator.state(150).left_x, 16384);
    }
}
