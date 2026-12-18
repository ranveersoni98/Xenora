// SPDX-License-Identifier: GPL-3.0-or-later

//! Which button labels the guest should present.
//!
//! A title draws one set of prompt icons for the input device the player is
//! actually using: Xbox letters for an Xbox pad, a PlayStation pad's symbols
//! for a DualShock or DualSense, Nintendo labels for a Switch Pro, and key caps
//! for the keyboard and the mouse. [`Tracker`] follows that deliberate input
//! and ignores what is not deliberate: a held button, a resting stick's drift
//! or a key that is still down does not switch the prompts again. It is a port
//! of the Wine reference launcher's `gameinput_prompts::Tracker` rule (rising button edges, axis
//! motion past a threshold, newly pressed keys), extended to carry one
//! [`Family`] per pad.
//!
//! [`PromptFeed`] wraps the tracker with the host-facing bookkeeping (held
//! keys, mouse buttons and the menu flag), resolves the configured
//! [`PromptStyle`] and publishes the result in [`current_look`]'s atomic. The
//! atomic is a process-wide hint read from another thread (the CLI poll loop,
//! later the loader), so it uses relaxed ordering: it carries no data that
//! depends on it.
//!
//! Scripted input is deliberately not a device change: a scheduled or
//! synthetic press never enters the tracker's held-key set, because callers
//! feed it only physical key codes (the CLI's `SharedState::pressed_keys` and
//! the app's key events). Xenora already distinguishes scripted buttons from
//! physical input at the pad level, so there is nothing to filter here.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::controller::Family;
use crate::pad::PadState;

/// The environment variable selecting the prompt style.
pub const PROMPTS_ENV_VAR: &str = "XENORA_PROMPTS";

/// The number of pad slots [`Tracker`] follows: the four guest XInput slots.
const MAX_PADS: usize = 4;

/// One set of button labels a title can draw.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Look {
    /// The title's own Xbox face-button letters.
    #[default]
    Xbox = 0,
    /// Key caps of the keys the keyboard stand-in binds.
    KeyCaps = 1,
    /// Keyboard labels for the front end, pause menu and map.
    MenuKeys = 2,
    /// A PlayStation pad's symbols.
    PlayStation = 3,
    /// Nintendo labels.
    Nintendo = 4,
}

impl Look {
    /// Every look, in wire order.
    pub const ALL: [Look; 5] = [
        Look::Xbox,
        Look::KeyCaps,
        Look::MenuKeys,
        Look::PlayStation,
        Look::Nintendo,
    ];

    /// The stable wire value (also the value the atomic stores).
    #[must_use]
    pub const fn wire(self) -> u8 {
        self as u8
    }

    /// The look with the given wire value, if any.
    #[must_use]
    pub const fn from_wire(value: u8) -> Option<Look> {
        match value {
            0 => Some(Look::Xbox),
            1 => Some(Look::KeyCaps),
            2 => Some(Look::MenuKeys),
            3 => Some(Look::PlayStation),
            4 => Some(Look::Nintendo),
            _ => None,
        }
    }

    /// The stable lowercase name used in diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Look::Xbox => "xbox",
            Look::KeyCaps => "keycaps",
            Look::MenuKeys => "menukeys",
            Look::PlayStation => "playstation",
            Look::Nintendo => "nintendo",
        }
    }

    /// True for the two keyboard looks.
    #[must_use]
    pub const fn is_keyboard(self) -> bool {
        matches!(self, Look::KeyCaps | Look::MenuKeys)
    }
}

/// The look a pad family asks for.
///
/// Xbox pads, and the generic or micro pads that report the Xbox positional
/// layout, keep the Xbox letters. DualShock and DualSense pads ask for
/// PlayStation symbols and the Switch Pro for Nintendo labels. The host
/// framework has no public product category for the Switch Pro, so it is only
/// recognized when the caller already knows the family.
#[must_use]
pub const fn look_for_family(family: Family) -> Look {
    match family {
        Family::DualShock4 | Family::DualSense => Look::PlayStation,
        Family::SwitchPro => Look::Nintendo,
        Family::XboxSeries
        | Family::XboxOne
        | Family::XboxElite
        | Family::GenericExtended
        | Family::Micro => Look::Xbox,
    }
}

/// One pad's latest snapshot and the family the host reported for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PadSample {
    /// The family of the physical pad.
    pub family: Family,
    /// Its current snapshot, in the public XInput units.
    pub state: PadState,
}

/// What the configured prompt style asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PromptStyle {
    /// Follow the device the player last used (the default).
    #[default]
    Auto,
    /// Always show key caps (menu keys while a menu is open).
    Keys,
    /// Always show PlayStation symbols.
    PlayStation,
    /// Always show Nintendo labels.
    Nintendo,
    /// Always show Xbox letters.
    Xbox,
}

impl PromptStyle {
    /// Parses a `XENORA_PROMPTS` value: `auto`, `keys`, `ps`, `nintendo` or
    /// `xbox`, ignoring surrounding whitespace and ASCII case. Empty text is
    /// `auto`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "keys" => Ok(Self::Keys),
            "ps" => Ok(Self::PlayStation),
            "nintendo" => Ok(Self::Nintendo),
            "xbox" => Ok(Self::Xbox),
            other => Err(format!(
                "invalid prompt style {other:?}; expected auto, keys, ps, nintendo or xbox"
            )),
        }
    }

    /// The style named by an environment value; unset or unrecognized text is
    /// [`PromptStyle::Auto`], so a typo never hides the prompts.
    #[must_use]
    pub fn from_env_value(value: Option<&str>) -> Self {
        value.map_or(Self::Auto, |value| Self::parse(value).unwrap_or_default())
    }

    /// The look this style asks for, given the tracker's automatic look and
    /// whether a menu is open.
    #[must_use]
    pub const fn resolve(self, automatic: Look, menu: bool) -> Look {
        match self {
            Self::Auto => {
                if menu && matches!(automatic, Look::KeyCaps) {
                    Look::MenuKeys
                } else {
                    automatic
                }
            }
            Self::Keys => {
                if menu {
                    Look::MenuKeys
                } else {
                    Look::KeyCaps
                }
            }
            Self::PlayStation => Look::PlayStation,
            Self::Nintendo => Look::Nintendo,
            Self::Xbox => Look::Xbox,
        }
    }
}

/// The process's prompt style from [`PROMPTS_ENV_VAR`], read once and latched.
#[must_use]
pub fn prompt_style() -> PromptStyle {
    static STYLE: OnceLock<PromptStyle> = OnceLock::new();
    *STYLE
        .get_or_init(|| PromptStyle::from_env_value(std::env::var(PROMPTS_ENV_VAR).ok().as_deref()))
}

/// The currently published look.
static LOOK: AtomicU8 = AtomicU8::new(Look::Xbox as u8);

/// The look last published by a tracker or set by the host.
///
/// An unknown atomic value (impossible through this module) reads as
/// [`Look::Xbox`].
#[must_use]
pub fn current_look() -> Look {
    Look::from_wire(LOOK.load(Ordering::Relaxed)).unwrap_or_default()
}

/// Publishes a look for readers of [`current_look`].
pub fn publish_look(look: Look) {
    LOOK.store(look.wire(), Ordering::Relaxed);
}

/// True when a pad's snapshot carries deliberate new input: a button that was
/// not down, or an axis or trigger that moved past the threshold.
///
/// This is the Wine reference launcher's rule: any rising button edge counts, and an axis counts
/// when its magnitude passes 0.3 and either the old value was inside 0.3 or
/// the change itself is larger than 0.15. A resting stick's small drift and a
/// held button therefore change nothing.
fn moved(before: PadState, after: PadState) -> bool {
    if after.buttons & !before.buttons != 0 {
        return true;
    }
    let axes = |state: PadState| {
        [
            f64::from(state.left_x) / 32768.0,
            f64::from(state.left_y) / 32768.0,
            f64::from(state.right_x) / 32768.0,
            f64::from(state.right_y) / 32768.0,
            f64::from(state.left_trigger) / 255.0,
            f64::from(state.right_trigger) / 255.0,
        ]
    };
    axes(after)
        .into_iter()
        .zip(axes(before))
        .any(|(now, old)| now.abs() > 0.3 && (old.abs() <= 0.3 || (now - old).abs() > 0.15))
}

/// Follows the device behind the player's deliberate input.
///
/// One update takes the current pad snapshots (with families), the held
/// physical key codes, the held mouse-button bits and whether the mouse moved
/// since the previous update. It returns the automatic [`Look`], without the
/// menu adjustment ([`Tracker::look`] applies that) and without the configured
/// style override ([`PromptStyle::resolve`] applies that).
///
/// The pads are compared with [`moved`], keys and mouse buttons only on rising
/// edges. Callers filter scripted keys out before the call, as documented at
/// the module level.
#[derive(Clone, Debug, Default)]
pub struct Tracker {
    pads: [Option<PadSample>; MAX_PADS],
    keys: Vec<u16>,
    mouse_buttons: u32,
    last: Look,
}

impl Tracker {
    /// The look of the last deliberate device, before the menu adjustment.
    #[must_use]
    pub fn look(&self, menu: bool) -> Look {
        if menu && self.last == Look::KeyCaps {
            Look::MenuKeys
        } else {
            self.last
        }
    }

    /// Records one poll's worth of input and returns the automatic look.
    ///
    /// `pads` holds at most one sample per guest slot (entries past the fourth
    /// are ignored), `keys` the held physical key codes and `mouse_buttons`
    /// the held mouse buttons as bits. `mouse_moved` is true when a motion
    /// event arrived since the previous update, so fast motion is activity
    /// while a resting cursor is not.
    pub fn update(
        &mut self,
        pads: &[Option<PadSample>],
        keys: &[u16],
        mouse_buttons: u32,
        mouse_moved: bool,
    ) -> Look {
        let mut appeared = None;
        let mut disappeared = false;
        let mut moved_family = None;
        for (slot, stored) in self.pads.iter_mut().enumerate() {
            let now = pads.get(slot).copied().flatten();
            match (*stored, now) {
                (None, Some(sample)) => {
                    appeared.get_or_insert(sample.family);
                    if moved(PadState::default(), sample.state) {
                        moved_family.get_or_insert(sample.family);
                    }
                }
                (Some(old), Some(sample)) => {
                    if moved(old.state, sample.state) {
                        moved_family.get_or_insert(sample.family);
                    }
                }
                (Some(_), None) => disappeared = true,
                (None, None) => {}
            }
            *stored = now;
        }
        // A pad appearing or leaving is a connection change: the prompts
        // switch to the family still present, like the Wine reference launcher's tracker, unless
        // the keyboard is the last deliberate device. A reconnect compares
        // its buttons against a resting pad above, so held buttons still
        // count as deliberate input.
        if appeared.is_some() || disappeared {
            if !self.last.is_keyboard() {
                self.last = appeared
                    .or_else(|| pads.iter().flatten().next().map(|sample| sample.family))
                    .map_or(Look::Xbox, look_for_family);
            }
        }
        let key_pressed = keys.iter().any(|key| !self.keys.contains(key));
        if key_pressed || mouse_moved || mouse_buttons & !self.mouse_buttons != 0 {
            self.last = Look::KeyCaps;
        } else if let Some(family) = moved_family {
            self.last = look_for_family(family);
        }
        self.keys.clear();
        self.keys.extend_from_slice(keys);
        self.mouse_buttons = mouse_buttons;
        self.last
    }
}

/// The tracker plus the host bookkeeping around it.
///
/// A host records events (pads, keys, mouse, menu state) and calls
/// [`PromptFeed::refresh`] when it reaches a poll boundary. Refresh resolves
/// the configured [`PromptStyle`], publishes the look and reports a change
/// exactly once, so a caller can log it without repeating itself every tick.
#[derive(Debug)]
pub struct PromptFeed {
    tracker: Tracker,
    pads: [Option<PadSample>; MAX_PADS],
    keys: Vec<u16>,
    mouse_buttons: u32,
    mouse_moved: bool,
    menu: bool,
    look: Look,
}

impl Default for PromptFeed {
    fn default() -> Self {
        Self {
            tracker: Tracker::default(),
            pads: [None; MAX_PADS],
            keys: Vec::new(),
            mouse_buttons: 0,
            mouse_moved: false,
            menu: false,
            look: current_look(),
        }
    }
}

impl PromptFeed {
    /// Builds a feed that starts from the currently published look.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one pad's snapshot; a slot above the fourth is ignored.
    pub fn pad(&mut self, slot: usize, family: Family, state: PadState) {
        if let Some(entry) = self.pads.get_mut(slot) {
            *entry = Some(PadSample { family, state });
        }
    }

    /// Removes one pad, as on a disconnect.
    pub fn unplug(&mut self, slot: usize) {
        if let Some(entry) = self.pads.get_mut(slot) {
            *entry = None;
        }
    }

    /// Records a physical key going down.
    pub fn key_down(&mut self, key: u16) {
        if let Err(index) = self.keys.binary_search(&key) {
            self.keys.insert(index, key);
        }
    }

    /// Records a physical key going up.
    pub fn key_up(&mut self, key: u16) {
        if let Ok(index) = self.keys.binary_search(&key) {
            self.keys.remove(index);
        }
    }

    /// Replaces the held physical key set with one sorted snapshot.
    pub fn keys(&mut self, keys: &[u16]) {
        self.keys.clear();
        self.keys.extend_from_slice(keys);
        self.keys.sort_unstable();
        self.keys.dedup();
    }

    /// Records mouse motion since the previous refresh.
    pub fn mouse_motion(&mut self) {
        self.mouse_moved = true;
    }

    /// Records a mouse button going down or up.
    pub fn mouse_button(&mut self, button: u8, down: bool) {
        let mask = 1_u32 << u32::from(button & 31);
        if down {
            self.mouse_buttons |= mask;
        } else {
            self.mouse_buttons &= !mask;
        }
    }

    /// Sets whether a menu (front end, pause menu or map) is open.
    pub fn set_menu(&mut self, menu: bool) {
        self.menu = menu;
    }

    /// The look this feed last published.
    #[must_use]
    pub fn look(&self) -> Look {
        self.look
    }

    /// Recomputes, publishes and returns the look when it changed.
    pub fn refresh(&mut self) -> Option<Look> {
        let automatic =
            self.tracker
                .update(&self.pads, &self.keys, self.mouse_buttons, self.mouse_moved);
        self.mouse_moved = false;
        let look = prompt_style().resolve(automatic, self.menu);
        publish_look(look);
        let changed = (look != self.look).then_some(look);
        self.look = look;
        changed
    }
}
