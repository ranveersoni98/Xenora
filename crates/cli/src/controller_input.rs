// SPDX-License-Identifier: GPL-3.0-or-later

//! Physical Mac game controller input for `xenora run --present-window`.
//!
//! A dedicated polling thread reads connected `GCController` gamepads at
//! about 125 Hz (8 ms polls) without blocking the guest or window threads.
//! Short physical taps are kept published for a bounded window (see
//! [`TapRetention`]) and, in `auto` mode with no pad connected, guest
//! slot 0 is published as a neutral pad rather than disconnected —
//! except that the latched physical keyboard snapshot is forwarded
//! there in full (Enter/Space/KP-Enter = A, arrows = D-pad, Esc =
//! Start, Tab = Back, and the snapshot's other buttons, triggers and
//! sticks; see `auto_fallback_keyboard_state`), so a title/profile
//! picker that waits for an accept press stays passable on a machine
//! with no pad. In `auto` mode (the bare `--controller` flag, also
//! spelled `gamepad`) each pad is
//! pushed into the guest's XInput slots through the loader's public
//! `ServicesState::set_xinput_controller`, which is the same state the
//! guest-facing `XInputGetState` and GameInput v0 services serialize. In
//! `keyboard` mode pad buttons additionally become synthetic Mac key
//! events posted to this process's window by the present-window loop,
//! and the physical keyboard is published as a virtual pad in guest
//! XInput slot 0: the window loop records held key codes in
//! [`SharedState`] (`record_key`), the poll thread maps them with
//! [`pressed_keys_to_xinput`] (the `xenora-input` default bindings:
//! WASD left stick, Enter/Space A, arrows D-pad, Esc Start, Tab Back) and
//! publishes through the same setter, so a guest polling
//! XInput/GameInput sees keyboard input with no guest keyboard
//! service. `off` (the default) normally starts no thread, with one
//! exception: setting any scripted-input variable (`XENORA_KEYS`,
//! `XENORA_KEYS_FILE`, or `XENORA_SYNTH_START_PRESS=1`) starts the poll
//! thread in a scripted-only mode that publishes slot 0 with no
//! physical pads and no keyboard fallback, so unattended and headless
//! runs receive the scripted presses exactly like windowed ones.
//! Explicit `--controller off` keeps the no-thread behaviour only
//! when no scripted-input variable is set.
//!
//! Scheduled key presses (`XENORA_KEYS` / `XENORA_KEYS_FILE`) are an
//! opt-in "press A to continue" originator for titles whose first
//! screen waits for a button press: entries
//! `<seconds>:<Key>[:<hold-seconds>]` (comma/semicolon/newline
//! separated) are timed from the first poll (the controller start),
//! and during each entry's hold window its buttons are OR-ed into the
//! published slot-0 XInput state alongside live input, in both
//! `auto` (the fallback pad slot 0) and `keyboard` modes, and as the
//! only input in `off` scripted-only mode. Injection is
//! straight into the published XInput state, so it is
//! focus-independent — no window key events are synthesized. It is
//! default OFF: with neither variable set no schedule exists. Keys
//! are named as on the keyboard (Enter/Space = A, Esc = Start,
//! Tab = Back, Backspace/Delete = B, arrows = D-pad — the
//! `pressed_keys_to_xinput` bindings) or as pad buttons (`A`/`B`/`X`/
//! `Y`/`Start`/`Back`, shoulders, thumb-stick clicks, Guide); see
//! [`parse_key_schedule`]. Stick-direction and trigger names are not
//! accepted there: a schedule entry carries only a button word, so
//! axes and triggers have no representation in it (see
//! `key_name_to_buttons`). `XENORA_KEYS_FILE`
//! names a file in the same format: the poll thread stats it at most
//! every 100 ms and, when its stamp changes, tolerantly re-parses it
//! (bad entries skipped, the previous schedule kept if the file
//! cannot be read) and restarts that file's timeline from the reload
//! instant — publish the file atomically (write-temp-then-rename) so
//! a reload never observes a partial write. The pre-existing
//! `XENORA_SYNTH_START_PRESS` supercycle composes with scheduled
//! presses on the same publication path, and (like scheduled presses)
//! merges into slot 0 whenever no physical pad button is active
//! instead of being suppressed by a merely-present idle pad.
//!
//! Scripted-origin presses (scheduled or synthetic supercycle) are
//! latched host-side: after the nominal window ends they stay
//! published down until the guest's read acknowledgement
//! (`ServicesState::last_read_ordinal`, advanced by a successful
//! guest read of the carrying publication) reaches that
//! publication's ordinal, or until a bounded timeout
//! (`LATCHED_HOLD_MS` after the last scripted-down sample) —
//! whichever comes first. A 192 ms synth pulse therefore cannot
//! fall between once-per-frame title reads: it is held until the
//! title actually reads it. Manual taps keep their separate fixed
//! `TAP_HOLD_MS` retention.
//!
//! With `XENORA_SYNTH_START_PRESS=1`, synthetic presses are also
//! state-gated ([`MenuGate`]): no menu press is published until a
//! start screen is detected from the loader's presented-frame
//! counters (`FramePresentation.frame_index` / `.draw_count`, read
//! without cloning the presented-frame history) — 30 consecutive
//! presented frames with at least 6 draws. After detection the
//! gate presses its configured button sequence (`XENORA_MENU_GATE_BUTTONS`,
//! e.g. `Down,A` for screens that need a navigation press before the
//! accept press; default A only) for 200 ms every 3 s — a sequence is
//! split evenly inside the 200 ms window, one button at a time —
//! then stops permanently on
//! the first presented frame with more than 50 draws (gameplay
//! has begun) or 180 s after detection, whichever comes first.
//! The timed supercycle remains as the fallback only until the
//! first presented frame is ever observed (headless runs and runs
//! where the counters never advance); scheduled `XENORA_KEYS`
//! presses are unaffected and always compose as an additional
//! timed fallback.
//!
//! The poll hot path is allocation-free in steady state and O(1)
//! per button / per tick for scripted tracking: tap and scripted
//! latch state are fixed `[ButtonTap; 16]` arrays per slot, the
//! menu gate is a handful of scalars, pad and key-edge buffers are
//! reused across ticks, and the keyboard latch maps straight into
//! a translator without collecting a key vector. (First ticks may
//! grow those reused buffers to their working capacity.)
//!
//! macOS access follows the `doctor_devices` idiom: `AnyClass::get` plus
//! `msg_send`, guarded by `respondsToSelector`, so no
//! `objc2-game-controller` crate is needed (none is vendored). Mapping
//! from raw host readings to XInput units is a pure function over the
//! positional element bits of `xenora-input`, mirroring the Swift app's
//! `ControllerInput.swift` extended-gamepad mapping.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use xenora_input::PadState;
use xenora_input::controller::{Family, HostDescription, element, recognize};
use xenora_input::keyboard::{KeyboardConfig, KeyboardLayout, KeyboardTranslator};
use xenora_input::prompts::PromptFeed;
use xenora_loader::FramePresentation;
use xenora_loader::ServicesState;
use xenora_loader::services::XInputControllerState;

/// Environment variable consulted when `--controller` is absent.
pub const CONTROLLER_ENV_VAR: &str = "XENORA_CONTROLLER";

/// How a physical Mac game controller reaches the run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControllerMode {
    /// No physical polling; the default when neither flag nor env is
    /// set. A scripted-input env var (`XENORA_KEYS`,
    /// `XENORA_KEYS_FILE`, `XENORA_SYNTH_START_PRESS=1`) still starts
    /// the poll thread in scripted-only mode (see
    /// [`Self::poll_requested`]).
    #[default]
    Off,
    /// Poll `GCController` pads into guest XInput/GameInput slots 0..3.
    Auto,
    /// Poll pads into synthetic Mac key events for this process's window,
    /// and publish the physical keyboard as a virtual pad in guest
    /// XInput slot 0 (see [`pressed_keys_to_xinput`]).
    Keyboard,
}

impl ControllerMode {
    /// Stable lowercase option value. `Auto` always names itself `auto`,
    /// even when spelled `gamepad` on the command line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Keyboard => "keyboard",
        }
    }

    /// Parses an option value. Empty or whitespace-only text means `off`;
    /// `gamepad` is an accepted alias of `auto`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "" | "off" => Ok(Self::Off),
            "auto" | "gamepad" => Ok(Self::Auto),
            "keyboard" => Ok(Self::Keyboard),
            other => Err(format!(
                "invalid controller mode {other:?}; expected auto, off, gamepad or keyboard"
            )),
        }
    }

    /// Mode from the `XENORA_CONTROLLER` environment variable; unset means
    /// `off`. An explicit `--controller` flag overrides this.
    pub fn from_env() -> Result<Self, String> {
        mode_from_env_value(std::env::var(CONTROLLER_ENV_VAR).ok().as_deref())
    }

    /// Whether the user asked for any controller behaviour.
    #[must_use]
    pub const fn requested(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether the poll thread should start at all. A requested mode
    /// always starts it; `Off` starts it only for scripted-only
    /// publishing when a scripted-input env var is set
    /// (`scripted_env`, from [`scripted_input_requested_from_env`]),
    /// so unattended/headless runs with `XENORA_KEYS` or
    /// `XENORA_SYNTH_START_PRESS=1` still publish slot 0 while a
    /// plain `--controller off` starts no thread.
    #[must_use]
    pub const fn poll_requested(self, scripted_env: bool) -> bool {
        self.requested() || scripted_env
    }
}

/// Parses a value in the shape [`ControllerMode::from_env`] receives.
pub fn mode_from_env_value(value: Option<&str>) -> Result<ControllerMode, String> {
    value.map_or(Ok(ControllerMode::Off), ControllerMode::parse)
}

/// One physical pad's raw host readings: positional element bits (see
/// `xenora_input::controller::element`), thumb axes in -1..=1 with Y
/// positive upward, triggers in 0..=1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RawPad {
    pub elements: u32,
    /// The family the host reported, when it could recognize one; `None` is
    /// an unknown pad and keeps the Xbox prompt look.
    pub family: Option<Family>,
    pub left_stick: [f64; 2],
    pub right_stick: [f64; 2],
    pub left_trigger: f64,
    pub right_trigger: f64,
}

/// What [`recognize`] matches on: the framework's product category plus the
/// capability flags. Equal identities always recognize to the same family,
/// so the poll loop can memoize the answer instead of rebuilding the category
/// string and re-matching it every 8 ms tick.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ControllerIdentity {
    product_category: String,
    extended: bool,
    has_paddles: bool,
    has_share: bool,
}

/// Per-slot memo of the last controller identity and its family (see
/// [`ControllerIdentity`]). The poll thread owns one; a hot-plugged different
/// controller at a slot replaces that slot's entry.
#[derive(Default)]
struct FamilyCache {
    slots: [Option<(ControllerIdentity, Family)>; MAX_PADS],
}

impl FamilyCache {
    /// The family for one controller at `slot`, re-recognizing only when its
    /// identity changed since the previous tick. `product_category` is
    /// borrowed: an unchanged identity costs no allocation.
    fn family(
        &mut self,
        slot: usize,
        product_category: &str,
        extended: bool,
        has_paddles: bool,
        has_share: bool,
    ) -> Family {
        cached_family(
            &mut self.slots[slot],
            product_category,
            extended,
            has_paddles,
            has_share,
            |product_category, extended, has_paddles, has_share| {
                recognize(&HostDescription {
                    product_category,
                    extended,
                    has_paddles,
                    has_share,
                })
            },
        )
    }
}

/// [`FamilyCache::family`] over one slot entry, with the recognizer injected
/// so tests can count how often it runs. A miss stores the identity (one
/// owned copy of the category) and the family; a hit reuses both.
fn cached_family(
    cached: &mut Option<(ControllerIdentity, Family)>,
    product_category: &str,
    extended: bool,
    has_paddles: bool,
    has_share: bool,
    recognize: impl FnOnce(&str, bool, bool, bool) -> Family,
) -> Family {
    if let Some((identity, family)) = cached
        && identity.product_category == product_category
        && identity.extended == extended
        && identity.has_paddles == has_paddles
        && identity.has_share == has_share
    {
        return *family;
    }
    let family = recognize(product_category, extended, has_paddles, has_share);
    *cached = Some((
        ControllerIdentity {
            product_category: product_category.to_owned(),
            extended,
            has_paddles,
            has_share,
        },
        family,
    ));
    family
}

/// One synthetic key transition for `keyboard` mode: a Carbon virtual key
/// code and whether it went down (`true`) or up (`false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEdge {
    pub keycode: u16,
    pub down: bool,
}

/// Clamps a raw axis reading into public XInput units: non-finite reads as
/// zero, negatives scale by 32768 and non-negatives by 32767, rounded half
/// away from zero (the Swift app's `rawXInputAxis` rule; no deadzone, since
/// the loader service applies none either).
fn axis_units(value: f64) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    let clamped = value.clamp(-1.0, 1.0);
    let scaled = if clamped < 0.0 {
        clamped * 32768.0
    } else {
        clamped * 32767.0
    };
    scaled
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Clamps a raw trigger reading to 0..=255.
fn trigger_units(value: f64) -> u8 {
    if !value.is_finite() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Maps one raw pad snapshot to the guest's XInput state. Positional
/// elements map to the Xbox layout exactly as the Swift app does: the
/// bottom face button is A, right is B, left is X, top is Y; the framework
/// menu button is Start and its options button is Back.
#[must_use]
pub fn raw_to_xinput(raw: &RawPad) -> XInputControllerState {
    use xenora_input::buttons;
    let mut out = XInputControllerState {
        left_trigger: trigger_units(raw.left_trigger),
        right_trigger: trigger_units(raw.right_trigger),
        left_x: axis_units(raw.left_stick[0]),
        left_y: axis_units(raw.left_stick[1]),
        right_x: axis_units(raw.right_stick[0]),
        right_y: axis_units(raw.right_stick[1]),
        ..XInputControllerState::default()
    };
    let map: [(u32, u16); 15] = [
        (element::SOUTH, buttons::A),
        (element::EAST, buttons::B),
        (element::WEST, buttons::X),
        (element::NORTH, buttons::Y),
        (element::LEFT_SHOULDER, buttons::LEFT_SHOULDER),
        (element::RIGHT_SHOULDER, buttons::RIGHT_SHOULDER),
        (element::LEFT_STICK, buttons::LEFT_THUMB),
        (element::RIGHT_STICK, buttons::RIGHT_THUMB),
        (element::MENU, buttons::START),
        (element::VIEW, buttons::BACK),
        (element::HOME, buttons::GUIDE),
        (element::DPAD_UP, buttons::DPAD_UP),
        (element::DPAD_DOWN, buttons::DPAD_DOWN),
        (element::DPAD_LEFT, buttons::DPAD_LEFT),
        (element::DPAD_RIGHT, buttons::DPAD_RIGHT),
    ];
    for (bit, xinput_bit) in map {
        if raw.elements & bit != 0 {
            out.buttons |= xinput_bit;
        }
    }
    out
}

/// Maps one translated guest XInput state to the `xenora-input` pad snapshot
/// the prompt tracker compares. The fields are the same public XInput units.
fn pad_state(state: XInputControllerState) -> PadState {
    PadState {
        buttons: state.buttons,
        left_trigger: state.left_trigger,
        right_trigger: state.right_trigger,
        left_x: state.left_x,
        left_y: state.left_y,
        right_x: state.right_x,
        right_y: state.right_y,
    }
}

/// Carbon virtual key codes for the buttons `keyboard` mode synthesizes:
/// arrows for the D-pad, Return (south), Escape (east and menu), Space
/// (west), Forward Delete (north), Delete (view), and Tab (shoulders and
/// stick clicks map to nothing; they have no natural key).
const KEY_FOR_ELEMENT: [(u32, u16); 10] = [
    (element::DPAD_UP, 126),
    (element::DPAD_DOWN, 125),
    (element::DPAD_LEFT, 123),
    (element::DPAD_RIGHT, 124),
    (element::SOUTH, 36),
    (element::EAST, 51),
    (element::WEST, 49),
    (element::NORTH, 117),
    (element::MENU, 53),
    (element::VIEW, 51),
];

/// The key transitions between two snapshots of one pad. `prev` is `None`
/// for a pad seen for the first time, so every held button goes down.
#[must_use]
pub fn key_edges(prev: Option<&RawPad>, cur: &RawPad) -> Vec<KeyEdge> {
    let mut edges = Vec::new();
    key_edges_into(&mut edges, prev, cur);
    edges
}

/// Appends the key transitions between two snapshots of one pad to a
/// caller-owned buffer (the poll loop reuses one buffer across
/// ticks). Down edges come first in ascending key-code order, then
/// up edges the same way — the same order the set-based
/// [`key_edges`] produces — computed over fixed-size stack arrays
/// over the 10-entry [`KEY_FOR_ELEMENT`] table, so it allocates
/// nothing itself.
pub fn key_edges_into(out: &mut Vec<KeyEdge>, prev: Option<&RawPad>, cur: &RawPad) {
    let mut before = [0u16; KEY_FOR_ELEMENT.len()];
    let before_len = prev.map_or(0, |pad| pressed_keycodes_sorted(pad, &mut before));
    let mut now = [0u16; KEY_FOR_ELEMENT.len()];
    let now_len = pressed_keycodes_sorted(cur, &mut now);
    for &keycode in &now[..now_len] {
        if !before[..before_len].contains(&keycode) {
            out.push(KeyEdge {
                keycode,
                down: true,
            });
        }
    }
    for &keycode in &before[..before_len] {
        if !now[..now_len].contains(&keycode) {
            out.push(KeyEdge {
                keycode,
                down: false,
            });
        }
    }
}

/// Maps the currently held physical keyboard keys (Carbon virtual key
/// codes) to one guest XInput snapshot for the virtual keyboard pad.
///
/// The binding table is the `xenora-input` default configuration, by
/// physical key position so it does not depend on the keyboard layout:
/// `W`/`A`/`S`/`D` drive the left stick at full deflection, with
/// diagonals normalized to unit length and opposite directions
/// cancelling; Return and Space press A; Escape presses Start and
/// Delete presses B; `X` and `Y` press the X and Y buttons; the arrow
/// keys press the D-pad; `Q`/`E` are the left/right shoulders; `Z`/`C`
/// are full left/right triggers; Tab and `V` are Back, and the
/// left/right Shift keys plus `F`/`H` are the left/right thumb-stick
/// clicks; `I`/`J`/`K`/`L` drive the right stick. The Guide button has
/// no key binding and stays neutral. Unbound keys (including the
/// present window's `1`/`2` shortcuts) and repeated key codes change
/// nothing. The default configuration has no stick
/// ramp, so the snapshot does not depend on time.
#[must_use]
pub fn pressed_keys_to_xinput(pressed: &[u16]) -> XInputControllerState {
    let mut translator = KeyboardTranslator::new(KeyboardConfig::default());
    for &key in pressed {
        translator.key_down(key, 0);
    }
    translator_to_xinput(&translator)
}

fn translator_to_xinput(translator: &KeyboardTranslator) -> XInputControllerState {
    let pad = translator.state(0);
    XInputControllerState {
        buttons: pad.buttons,
        left_trigger: pad.left_trigger,
        right_trigger: pad.right_trigger,
        left_x: pad.left_x,
        left_y: pad.left_y,
        right_x: pad.right_x,
        right_y: pad.right_y,
    }
}

/// The distinct mapped key codes of one pad snapshot, sorted
/// ascending in `out` (capacity [`KEY_FOR_ELEMENT`].len()), returning
/// how many entries were written. Stack-only: no set allocation on
/// the poll hot path.
fn pressed_keycodes_sorted(raw: &RawPad, out: &mut [u16; KEY_FOR_ELEMENT.len()]) -> usize {
    let mut len = 0;
    for &(bit, keycode) in &KEY_FOR_ELEMENT {
        if raw.elements & bit != 0 && !out[..len].contains(&keycode) {
            out[len] = keycode;
            len += 1;
        }
    }
    out[..len].sort_unstable();
    len
}

/// Poll cadence: about 125 Hz.
const POLL_PERIOD: Duration = Duration::from_millis(8);
/// Guest XInput slots this process fills.
const MAX_PADS: usize = 4;

/// Advances one poll deadline on a fixed grid and returns `(next, sleep)`.
///
/// The next deadline is the *previous* deadline plus exactly one `period`,
/// never `now` plus one period, so a tick's work time cannot accumulate into
/// drift. When the work overran one or more deadlines they are skipped: the
/// returned deadline is the first grid point after `now` and `sleep` is zero
/// (the caller starts the next tick immediately instead of replaying a
/// backlog). `next` and `now` are monotonic elapsed times with the same
/// origin.
fn advance_poll_deadline(next: Duration, now: Duration, period: Duration) -> (Duration, Duration) {
    if period.is_zero() {
        return (next, Duration::ZERO);
    }
    let mut next = next.saturating_add(period);
    if now > next {
        let behind = now - next;
        let skipped = behind.as_nanos() / period.as_nanos() + 1;
        let step = u32::try_from(skipped).unwrap_or(u32::MAX);
        next = period
            .checked_mul(step)
            .and_then(|advance| next.checked_add(advance))
            .unwrap_or_else(|| now.saturating_add(period));
        if next <= now {
            next = now.saturating_add(period);
        }
    }
    (next, next.saturating_sub(now))
}

/// Last guest-facing publication per XInput slot. Re-publishing an identical
/// snapshot is a no-op in the loader (no state change, no ordinal advance)
/// but still takes the slot lock, so the poll loop compares here first and
/// skips the call when nothing changed. The outer `Option` is `None` until a
/// slot's first publication, so an initial neutral snapshot is never skipped.
#[derive(Clone, Copy, Debug, Default)]
struct PublishedSlots {
    published: [Option<Option<XInputControllerState>>; MAX_PADS],
}

impl PublishedSlots {
    /// Publishes `publication` to `slot` unless it equals the last one sent.
    /// Returns whether the loader setter ran.
    fn publish(
        &mut self,
        state: &ServicesState,
        slot: usize,
        publication: Option<XInputControllerState>,
    ) -> bool {
        if self.published[slot] == Some(publication) {
            return false;
        }
        state.set_xinput_controller(slot as u32, publication);
        self.published[slot] = Some(publication);
        true
    }
}

/// Observed down duration (rising-edge sample to release sample) below
/// which a press counts as a tap for retention purposes.
const TAP_MAX_DOWN_MS: u64 = 150;
/// How long a tap stays published down after the last physical down
/// sample. The host cannot know when (or whether) the guest reads a
/// tap, so this is a fixed host-side window, not a read acknowledgement.
const TAP_HOLD_MS: u64 = 3_000;
/// Length of the forced-up window published before a re-press that
/// arrives while a tap is still being retained, so the guest samples
/// an up before the new down edge. 200 ms spans roughly twelve frames
/// at 60 Hz, so a polling guest reliably samples the up edge even
/// when its frame loop is slow or stalled; a release that lands
/// inside the window stays published up until the window completes
/// (see [`ButtonTap::pending_retained_after_lift`]).
const LIFT_BEFORE_PRESS_MS: u64 = 200;
/// Outer bound on how long a latched press (scripted, synthetic or
/// keyboard-origin) stays published down after its last latched-down sample while waiting
/// for the guest's read acknowledgement (see [`TapRetention`]). The
/// acknowledgement normally releases the press within a few poll
/// ticks of the guest's next read; this timeout only keeps a
/// never-read press from sticking down forever (e.g. a title that
/// never polls the controller). It is deliberately several synth
/// supercycle phases long (A pulses repeat every 4.8 s), so a title
/// that polls only occasionally still gets its read inside the
/// window unless the next pulse supersedes the latch first.
const LATCHED_HOLD_MS: u64 = 10_000;

/// Per-button tap-retention state for one published slot.
#[derive(Clone, Copy, Debug, Default)]
struct ButtonTap {
    /// Timestamp of the current physical press's rising-edge sample.
    down_since_ms: Option<u64>,
    /// Timestamp of the most recent sample that saw the button down.
    last_down_ms: Option<u64>,
    /// The most recently released press was a tap eligible for retention.
    retention_eligible: bool,
    /// The last state published to the guest for this button.
    published_down: bool,
    /// Start of an in-progress lift-before-press window, if any.
    lift_started_ms: Option<u64>,
    /// A tap-eligible release landed during the lift window. The
    /// button keeps publishing up until the lift completes, then the
    /// pending tap retention publishes down instead of dropping the
    /// press the guest never got to sample.
    pending_retained_after_lift: bool,
    /// The current physical press included a latched button
    /// (scripted, synthetic or keyboard-origin) on at least one
    /// sample. Latched origin — not the observed <150 ms tap duration
    /// — is what makes a press retention-eligible past its nominal
    /// window (a 192 ms synth pulse, an explicit 500 ms scheduled hold
    /// or a keyboard tap all count).
    press_was_latched: bool,
    /// Most recent sample that saw this button down with latched
    /// origin in the current episode; `None` when no latched
    /// episode is pending. The ack-wait deadline is measured from
    /// here, so a long nominal scheduled hold is not cut short by
    /// the timeout while its window is still open.
    latched_last_down_ms: Option<u64>,
    /// Ordinal of the first guest-facing down publication carrying
    /// the current latched episode, captured on the first tick
    /// after that publication (the poll loop hands the retention
    /// the loader's `(current, last_read)` ordinal pair each tick).
    /// `0` means not yet captured — either the down publication has
    /// not happened (e.g. still inside a lift window, publishing
    /// up) or the slot was disconnected. The episode is
    /// read-acknowledged once `last_read_ordinal >= latched_ordinal`
    /// with a nonzero captured ordinal.
    latched_ordinal: u64,
}

/// Host-side tap retention over one slot's XInput button word.
///
/// A physical press that is released after an observed down duration
/// under [`TAP_MAX_DOWN_MS`] stays published down while
/// `now - last_down < TAP_HOLD_MS`; longer presses publish the physical
/// state. If the button is physically pressed again while retention is
/// still holding the guest-facing state down, one lift window of
/// [`LIFT_BEFORE_PRESS_MS`] is published up first, so a guest polling
/// for a fresh rising edge sees up-then-down instead of a held button.
/// A release inside that lift window does not cancel it: the button
/// stays published up until the window completes, and only then does
/// the interrupted tap's retention publish down again.
///
/// Latched presses (the `latched_buttons` word of
/// [`TapRetention::apply_with_latched`], always a subset of the
/// physical word) are retention-eligible regardless of observed
/// duration: scripted and synthetic presses, and keyboard presses
/// published by the keyboard stand-in. A 192 ms synth pulse, a
/// 500 ms scheduled hold or a keyboard tap counts exactly like a
/// sub-150 ms manual tap, but their retention is
/// acknowledgement-driven instead of purely timed: the press stays
/// published down after its nominal window until the guest's read
/// ack reaches the ordinal of the publication that first carried it
/// down, or [`LATCHED_HOLD_MS`] elapses since the last latched-down
/// sample, whichever comes first. A press already read-acknowledged
/// by its release publishes up immediately. The ordinal pair comes
/// from the loader (`ServicesState::xinput_ordinals`); manual-only
/// slots pass `(0, 0)` through [`TapRetention::apply`] and keep the
/// fixed tap window above.
#[derive(Clone, Copy, Debug, Default)]
struct TapRetention {
    buttons: [ButtonTap; 16],
}

impl TapRetention {
    fn latched_acked(state: &ButtonTap, last_read_ordinal: u64) -> bool {
        state.latched_ordinal != 0 && last_read_ordinal >= state.latched_ordinal
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_button(
        state: &mut ButtonTap,
        physical_down: bool,
        latched_down: bool,
        now_ms: u64,
        current_ordinal: u64,
        last_read_ordinal: u64,
    ) -> bool {
        if latched_down {
            state.latched_last_down_ms = Some(now_ms);
            state.press_was_latched = true;
        }
        // Capture the carrying publication's ordinal on the first
        // tick after it published down: previous tick's guest-facing
        // state was down for this scripted episode and the loader
        // now reports that publication as current. A rising-edge
        // tick is excluded — its down publication has not happened
        // yet, and any ordinal visible then belongs to the previous
        // (possibly retained) press the lift is about to supersede.
        let rising_edge = physical_down && state.down_since_ms.is_none();
        if !rising_edge
            && state.published_down
            && state.latched_last_down_ms.is_some()
            && state.latched_ordinal == 0
            && current_ordinal != 0
        {
            state.latched_ordinal = current_ordinal;
        }
        let acked = Self::latched_acked(state, last_read_ordinal);
        if physical_down {
            state.last_down_ms = Some(now_ms);
            if let Some(lift_start) = state.lift_started_ms {
                if now_ms.saturating_sub(lift_start) < LIFT_BEFORE_PRESS_MS {
                    state.published_down = false;
                    return false;
                }
                // The lift completed with the button still down: this
                // press publishes normally now, superseding any tap
                // released during the lift.
                state.lift_started_ms = None;
                state.pending_retained_after_lift = false;
                state.published_down = true;
                return true;
            }
            if state.down_since_ms.is_none() {
                // Rising edge. If the guest-facing state is still down,
                // only tap retention can have held it there while the
                // physical button was up, so lift before the new press.
                state.down_since_ms = Some(now_ms);
                state.retention_eligible = false;
                // A fresh press starts a fresh scripted episode: the
                // previous episode's captured ordinal acked the old
                // publication, not this press's (still unpublished,
                // or about to be lifted). A manual-only rising edge
                // also ends any pending scripted episode the lift
                // below supersedes — the manual down that follows
                // the lift is itself guest-visible.
                state.press_was_latched = latched_down;
                state.latched_ordinal = 0;
                if !latched_down {
                    state.latched_last_down_ms = None;
                }
                if state.published_down {
                    state.lift_started_ms = Some(now_ms);
                    state.pending_retained_after_lift = false;
                    state.published_down = false;
                    return false;
                }
            }
            state.published_down = true;
            true
        } else {
            if let Some(lift_start) = state.lift_started_ms {
                if now_ms.saturating_sub(lift_start) < LIFT_BEFORE_PRESS_MS {
                    // Released during the lift: keep publishing up
                    // until the lift completes. Remember a
                    // tap-eligible release so its retention publishes
                    // down at completion instead of being lost.
                    if let Some(since) = state.down_since_ms.take() {
                        let duration = now_ms.saturating_sub(since);
                        // Tap-eligible like a manual tap, or
                        // scripted-origin at any observed duration:
                        // its retention publishes down at lift
                        // completion instead of being lost.
                        if (duration < TAP_MAX_DOWN_MS || state.press_was_latched)
                            && state.last_down_ms.is_some()
                        {
                            state.pending_retained_after_lift = true;
                        }
                    }
                    state.published_down = false;
                    return false;
                }
                // The lift window elapsed with the button up.
                state.lift_started_ms = None;
                if state.pending_retained_after_lift {
                    state.pending_retained_after_lift = false;
                    state.retention_eligible = true;
                    state.published_down = true;
                    return true;
                }
                // Otherwise fall through: a press held through the
                // lift ends here as a normal release below.
            }
            if let Some(since) = state.down_since_ms.take() {
                // The press just ended. Observed duration is measured
                // from its rising-edge sample to this release sample.
                let duration = now_ms.saturating_sub(since);
                // Manual taps are eligible under TAP_MAX_DOWN_MS;
                // a press that included scripted origin is eligible
                // at any duration (192 ms synth pulse, explicit
                // scheduled holds) unless the guest already read-
                // acknowledged its down publication — then there is
                // nothing left to latch for.
                let eligible = state.last_down_ms.is_some()
                    && !(state.press_was_latched && acked)
                    && (duration < TAP_MAX_DOWN_MS || state.press_was_latched);
                if eligible {
                    state.retention_eligible = true;
                    state.published_down = true;
                    return true;
                }
                state.retention_eligible = false;
                state.published_down = false;
                if acked || !state.press_was_latched {
                    state.latched_last_down_ms = None;
                    state.latched_ordinal = 0;
                    state.press_was_latched = false;
                }
                return false;
            }
            // Manual tap retention is the fixed TAP_HOLD_MS window.
            // A pending scripted episode extends retention until
            // the guest read-acks the carrying publication or
            // LATCHED_HOLD_MS elapses since its last scripted-down
            // sample — the latch that keeps a short synth pulse
            // visible to a title polling once per (slow) frame.
            let latched_retained = !acked
                && state
                    .latched_last_down_ms
                    .is_some_and(|last| now_ms.saturating_sub(last) < LATCHED_HOLD_MS);
            // An acked scripted episode releases under both
            // clauses: the guest already holds the down
            // publication, so the blind tap window must not keep
            // it published after the ack either.
            let retained = latched_retained
                || (!acked
                    && state.retention_eligible
                    && state
                        .last_down_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) < TAP_HOLD_MS));
            if retained {
                state.published_down = true;
            } else {
                state.retention_eligible = false;
                state.pending_retained_after_lift = false;
                state.published_down = false;
                // Episode over (acked, timed out, or never
                // scripted): clear the latch so the next press
                // starts uncaptured.
                state.latched_last_down_ms = None;
                state.latched_ordinal = 0;
                state.press_was_latched = false;
            }
            retained
        }
    }

    /// Maps one physical button word to the guest-facing one at `now_ms`
    /// (a monotonic millisecond clock owned by the poll loop), with no
    /// scripted-origin buttons and no read-ack information: manual
    /// taps only.
    fn apply(&mut self, physical_buttons: u16, now_ms: u64) -> u16 {
        self.apply_with_latched(physical_buttons, 0, now_ms, 0, 0)
    }

    /// As [`TapRetention::apply`], but `latched_buttons` names the
    /// subset of `physical_buttons` that is down with
    /// scheduled/synthetic origin this tick, and
    /// `(current_ordinal, last_read_ordinal)` is the loader's
    /// read-ack pair for the publishing slot (see
    /// `ServicesState::xinput_ordinals`), sampled before this tick's
    /// publication. Scripted-origin presses are retained until the
    /// ack reaches the carrying publication's ordinal or
    /// [`LATCHED_HOLD_MS`] elapses; see the type docs.
    fn apply_with_latched(
        &mut self,
        physical_buttons: u16,
        latched_buttons: u16,
        now_ms: u64,
        current_ordinal: u64,
        last_read_ordinal: u64,
    ) -> u16 {
        let mut out = 0u16;
        for (index, state) in self.buttons.iter_mut().enumerate() {
            let mask = 1u16 << index;
            if Self::apply_button(
                state,
                physical_buttons & mask != 0,
                latched_buttons & mask != 0,
                now_ms,
                current_ordinal,
                last_read_ordinal,
            ) {
                out |= mask;
            }
        }
        out
    }
}

/// Rewrites a snapshot's button word through one slot's tap retention;
/// sticks and triggers keep their physical values.
fn retained_snapshot(
    retention: &mut TapRetention,
    mut state: XInputControllerState,
    now_ms: u64,
) -> XInputControllerState {
    state.buttons = retention.apply(state.buttons, now_ms);
    state
}

/// As [`retained_snapshot`], for the slot-0 publication that carries
/// scripted buttons: `latched_buttons` is the scheduled/synthetic
/// subset of the snapshot's button word this tick and
/// `(current_ordinal, last_read_ordinal)` is the publishing slot's
/// loader read-ack pair, sampled before this tick's publication.
fn retained_snapshot_latched(
    retention: &mut TapRetention,
    mut state: XInputControllerState,
    latched_buttons: u16,
    now_ms: u64,
    current_ordinal: u64,
    last_read_ordinal: u64,
) -> XInputControllerState {
    state.buttons = retention.apply_with_latched(
        state.buttons,
        latched_buttons,
        now_ms,
        current_ordinal,
        last_read_ordinal,
    );
    state
}

/// The slot-0 snapshot published in `Off` scripted-only mode: a
/// neutral pad carrying only the scripted buttons (scheduled and/or
/// synthetic) for this tick, rewritten through scripted tap retention
/// exactly like the `auto` fallback slot-0 publication, so an
/// unattended/headless run observes the same latch-until-read-acked
/// behaviour as a windowed one. `(current_ordinal, last_read_ordinal)`
/// is the slot's loader read-ack pair, sampled before publication.
fn off_mode_scripted_snapshot(
    retention: &mut TapRetention,
    latched_buttons: u16,
    now_ms: u64,
    current_ordinal: u64,
    last_read_ordinal: u64,
) -> XInputControllerState {
    let mut state = XInputControllerState::default();
    state.buttons = latched_buttons;
    retained_snapshot_latched(
        retention,
        state,
        latched_buttons,
        now_ms,
        current_ordinal,
        last_read_ordinal,
    )
}

/// The full latched keyboard snapshot for `auto` slot 0 when no
/// physical pad is present, and the button word the caller should hand
/// tap retention as read-ack-latched; the latched-keys snapshot is
/// consumed exactly once per call.
///
/// The present-window loop already records physical keys whenever a
/// controller was requested, but only `keyboard` mode consumed them,
/// so in the default `auto` mode keyboard input never reached the
/// guest and a picker waiting for an accept press was stuck on a
/// pad-less machine. The fallback therefore forwards the whole
/// latched snapshot (per [`pressed_keys_to_xinput`]: the PC profile's
/// key table, see `xenora_input::keyboard`), merged into slot 0 before
/// tap retention, so a tap released between polls publishes one down
/// sample and retention holds it until the guest reads it. The latch
/// is drained on every call even when a pad is present (returning a
/// neutral snapshot and a zero button word then, which the caller
/// discards), so a tap made while a pad was connected cannot leak onto
/// slot 0 later when the pad unplugs; still-held keys keep publishing
/// via held set.
fn auto_fallback_keyboard_state(
    shared: &SharedState,
    pad_present: bool,
) -> (XInputControllerState, u16) {
    let snapshot = shared.keyboard_xinput_state_latched_direct();
    if pad_present {
        (XInputControllerState::default(), 0)
    } else {
        (snapshot, snapshot.buttons)
    }
}

/// Snapshot `auto` mode publishes for one slot. Slot 0 with no physical
/// pad publishes a neutral pad (`Some(default)`) every tick instead of
/// `None`, so the fallback stand-in stays connected in exactly the
/// state the loader publishes for it (the loader also ignores a `None`
/// republication against an adopted stand-in; publishing the neutral
/// state keeps slot 0 connected even before any adoption, and is
/// byte-identical to the stand-in publication). When a physical pad
/// is present its snapshot passes through unchanged — real pads only,
/// no synthetic slot-0 pad alongside them. Slots 1..3 keep `None` when
/// no pad is present.
///
/// Slot 0 is therefore one continuous publication for the whole run:
/// stand-in (no pad) and pad snapshots simply succeed each other in
/// the same connected slot, never through a `None` gap. That is the
/// CLI half of the loader's merged slot-0 device (one guest device,
/// keyed by slot): a pad hot-plugging into an already-published
/// stand-in merges into the device the guest latched onto instead of
/// disconnecting it, and a pad leaving falls back to the neutral
/// stand-in the same way. Publishing `None` for slot 0 on either edge
/// would reintroduce a guest-visible disconnect for that device.
fn auto_slot_snapshot(
    slot: usize,
    physical: Option<XInputControllerState>,
) -> Option<XInputControllerState> {
    match (slot, physical) {
        (0, None) => Some(XInputControllerState::default()),
        (_, snapshot) => snapshot,
    }
}

/// Length of one synthetic pulse, in 8 ms poll ticks (192 ms).
const SYNTH_PULSE_TICKS: u64 = 24;
/// One synthetic supercycle, in poll ticks (9.6 s). A-only pulses fire
/// at phases 0 and 600 (every 4.8 s) and a MENU-only pulse at phase 300
/// (every 9.6 s), so accept-shaped presses stay twice as frequent as
/// Start presses and the two never form an A|START chord.
const SYNTH_CYCLE_TICKS: u64 = 1_200;
const SYNTH_MENU_PHASE: u64 = 300;
const SYNTH_SECOND_A_PHASE: u64 = 600;

/// Synthetic buttons for one poll tick of `XENORA_SYNTH_START_PRESS`
/// pulses: A-only and MENU-only (Start), never both at once.
fn synth_pulse_buttons(tick: u64) -> u16 {
    let phase = tick % SYNTH_CYCLE_TICKS;
    let in_a_pulse = phase < SYNTH_PULSE_TICKS
        || (SYNTH_SECOND_A_PHASE..SYNTH_SECOND_A_PHASE + SYNTH_PULSE_TICKS).contains(&phase);
    let in_menu_pulse = (SYNTH_MENU_PHASE..SYNTH_MENU_PHASE + SYNTH_PULSE_TICKS).contains(&phase);
    if in_a_pulse {
        xenora_input::buttons::A
    } else if in_menu_pulse {
        xenora_input::buttons::START
    } else {
        0
    }
}

/// The synthetic buttons to merge into a slot-0 publication this
/// tick: the supercycle pulse, unless a physical pad button is
/// currently active. Mere pad *presence* no longer suppresses the
/// pulses — an idle connected pad merges them exactly like the
/// pad-less fallback stand-in — but while the user is actually
/// pressing pad buttons the scripted A/Start pulses stay out of
/// the published word so they cannot chord with live play. The
/// supercycle tick itself advances every tick in the poll loop
/// regardless, so a pulse that falls entirely inside active play
/// is skipped rather than deferred into a stale half-pulse when
/// the pad goes idle again.
fn synth_buttons_for_tick(enabled: bool, pad_buttons: u16, tick: u64) -> u16 {
    if enabled && pad_buttons == 0 {
        synth_pulse_buttons(tick)
    } else {
        0
    }
}

/// Log label for the tick a synthetic pulse starts on, if any.
fn synth_pulse_started(tick: u64) -> Option<&'static str> {
    match tick % SYNTH_CYCLE_TICKS {
        0 | SYNTH_SECOND_A_PHASE => Some("A"),
        SYNTH_MENU_PHASE => Some("Start"),
        _ => None,
    }
}

/// Consecutive presented frames with at least [`MENU_MIN_DRAWS`]
/// draws that mark a start screen for [`MenuGate`]. At 30 fps that
/// is one second of steady menu-shaped presentation.
const MENU_DETECT_FRAMES: u32 = 30;
/// Minimum draw count for a presented frame to count toward menu
/// detection.
const MENU_MIN_DRAWS: u64 = 6;
/// A presented frame with *more* than this many draws after
/// detection stops the menu gate permanently (the title is in a
/// heavy scene; scripted A presses there would trigger gameplay
/// actions). Before detection such a frame only resets the
/// detection streak.
const MENU_HEAVY_DRAWS: u64 = 50;
/// Cadence of menu presses after detection.
const MENU_PRESS_INTERVAL_MS: u64 = 3_000;
/// Nominal hold of one menu press (the read-ack latch in
/// [`TapRetention`] may extend the published press past this; the
/// nominal window is what the gate itself asks for).
const MENU_PRESS_HOLD_MS: u64 = 200;
/// Menu pressing stops permanently this long after detection.
const MENU_ACTIVE_WINDOW_MS: u64 = 180_000;

/// Overridable menu-detection draw threshold (`XENORA_MENU_GATE_DRAWS`).
/// The reference ports press A blindly every 2 s to cover the account
/// picker; Xenora's gate instead needs a menu-shaped frame, and its
/// front end averages ~3 draws per present, below the 6 default, so the
/// gate never detects without an override.
fn menu_min_draws() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("XENORA_MENU_GATE_DRAWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MENU_MIN_DRAWS)
    })
}

/// Overridable stop window after detection (`XENORA_MENU_GATE_WINDOW_MS`):
/// the boot's screens can stall for minutes between presses on this
/// runtime, so the 180 s default may expire before the picker accepts.
fn menu_active_window_ms() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("XENORA_MENU_GATE_WINDOW_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MENU_ACTIVE_WINDOW_MS)
    })
}

/// The log line for a detected start screen, naming the draw threshold
/// actually in force: the caller passes [`menu_min_draws`], which
/// `XENORA_MENU_GATE_DRAWS` may override, so a run's log never reports a
/// threshold the gate is not using.
fn menu_detected_message(menu_gate_label: &str, min_draws: u64) -> String {
    format!(
        "[controller] menu mode: start screen detected ({MENU_DETECT_FRAMES} consecutive \
         presented frames with >= {min_draws} draws); pressing {menu_gate_label} every {} s",
        MENU_PRESS_INTERVAL_MS / 1_000
    )
}

/// The log line for the gate stopping after its active window, naming
/// the window actually in force: the caller passes
/// [`menu_active_window_ms`], which `XENORA_MENU_GATE_WINDOW_MS` may
/// override.
fn menu_timeout_message(window_ms: u64) -> String {
    format!(
        "[controller] menu mode: stopped permanently ({} s after first detected screen)",
        window_ms / 1_000
    )
}

/// The button a menu press asks for by default: A (accept).
const MENU_BUTTONS: u16 = xenora_input::buttons::A;
/// Environment variable naming the menu-gate press sequence: button
/// names (the [`key_name_to_buttons`] vocabulary) separated by commas
/// or semicolons, e.g. `Down,A` for a setup screen that needs a
/// navigation press before the accept press. Unset, blank, or
/// all-invalid values keep the default A-only press.
pub const MENU_GATE_BUTTONS_ENV_VAR: &str = "XENORA_MENU_GATE_BUTTONS";
/// Maximum buttons in one menu-gate press sequence; extra names in
/// `XENORA_MENU_GATE_BUTTONS` are dropped.
const MAX_MENU_GATE_BUTTONS: usize = 4;

/// Parses a `XENORA_MENU_GATE_BUTTONS` value into the ordered button
/// sequence one menu press walks through. Names follow
/// [`key_name_to_buttons`]; blank and unknown names are skipped, at
/// most [`MAX_MENU_GATE_BUTTONS`] buttons are kept, and an empty
/// result (unset, blank, or all-invalid) defaults to the single
/// accept button ([`MENU_BUTTONS`]).
#[must_use]
pub fn parse_menu_gate_buttons(value: Option<&str>) -> Vec<u16> {
    let mut buttons = Vec::new();
    if let Some(value) = value {
        for token in value.split([',', ';']) {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if let Some(word) = key_name_to_buttons(token) {
                buttons.push(word);
                if buttons.len() == MAX_MENU_GATE_BUTTONS {
                    break;
                }
            }
        }
    }
    if buttons.is_empty() {
        buttons.push(MENU_BUTTONS);
    }
    buttons
}

/// The configured menu-gate press sequence from
/// `XENORA_MENU_GATE_BUTTONS`; see [`parse_menu_gate_buttons`].
#[must_use]
pub fn menu_gate_buttons_from_env() -> Vec<u16> {
    parse_menu_gate_buttons(std::env::var(MENU_GATE_BUTTONS_ENV_VAR).ok().as_deref())
}

/// One-shot transitions [`MenuGate::update`] reports so the poll
/// loop can log them exactly once (bounded: detection and the two
/// stops fire once per run, presses once per 3 s press).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuGateEvent {
    None,
    /// The start screen was just detected; a press starts this tick.
    Detected,
    /// A new 200 ms press window just started.
    PressStarted,
    /// Stopped permanently: a >[`MENU_HEAVY_DRAWS`]-draw frame landed
    /// after detection.
    StoppedHeavy,
    /// Stopped permanently: [`MENU_ACTIVE_WINDOW_MS`] elapsed since
    /// detection.
    StoppedTimeout,
}

/// State-gated menu presses for `XENORA_SYNTH_START_PRESS=1`,
/// replacing the timed supercycle once presented frames exist.
///
/// Fed once per poll tick with the loader's latest presented-frame
/// sample (`(frame_index, draw_count)` from
/// `FramePresentation`, or `None` when unavailable) and the poll
/// monotonic clock. No button is published until
/// [`MENU_DETECT_FRAMES`] *consecutive distinct* presented frames
/// each carry at least [`MENU_MIN_DRAWS`] draws; repeated polls of
/// the same `frame_index` count once, and a frame below the draw
/// floor (or a >[`MENU_HEAVY_DRAWS`] frame before detection)
/// resets the streak. After detection it publishes the configured
/// press sequence ([`MenuGate::with_buttons`]; a multi-button
/// sequence such as Down-then-A is split evenly inside the one
/// press window, one button at a time) for [`MENU_PRESS_HOLD_MS`]
/// every [`MENU_PRESS_INTERVAL_MS`] (grid-aligned to the detection
/// tick, computed arithmetically so a stalled poll loop cannot
/// spin), until a presented frame over [`MENU_HEAVY_DRAWS`] draws
/// or [`MENU_ACTIVE_WINDOW_MS`] after detection stops it
/// permanently. All state is scalars: O(1) per tick, no allocation.
///
/// [`MenuGate::saw_presented_frame`] is the timed-mode fallback
/// switch: while no distinct presented frame has ever been
/// observed (headless runs, counters never advancing) the caller
/// keeps the timed supercycle; from the first presented frame on,
/// only this gate (plus any scheduled `XENORA_KEYS` presses)
/// originates synthetic input.
#[derive(Clone, Copy, Debug)]
struct MenuGate {
    /// Last distinct presented `frame_index` counted. `0` initially
    /// also matches the never-presented default sample, which is
    /// therefore ignored.
    last_frame_index: u64,
    saw_presented_frame: bool,
    consecutive_menu_frames: u32,
    detected: bool,
    screen_since_ms: u64,
    next_press_ms: u64,
    press_active: bool,
    stopped: bool,
    /// Ordered buttons one press walks through (see
    /// [`MenuGate::with_buttons`]); only the first
    /// `press_sequence_len` entries are live. The default is the
    /// single accept button.
    press_sequence: [u16; MAX_MENU_GATE_BUTTONS],
    press_sequence_len: usize,
}

impl Default for MenuGate {
    fn default() -> Self {
        Self {
            last_frame_index: 0,
            saw_presented_frame: false,
            consecutive_menu_frames: 0,
            detected: false,
            screen_since_ms: 0,
            next_press_ms: 0,
            press_active: false,
            stopped: false,
            press_sequence: [MENU_BUTTONS; MAX_MENU_GATE_BUTTONS],
            press_sequence_len: 1,
        }
    }
}

impl MenuGate {
    /// A gate pressing `buttons` in sequence within each press
    /// window (see [`parse_menu_gate_buttons`]). An empty slice
    /// keeps the default accept-only sequence; more than
    /// [`MAX_MENU_GATE_BUTTONS`] buttons are truncated.
    fn with_buttons(buttons: &[u16]) -> Self {
        let mut gate = Self::default();
        if !buttons.is_empty() {
            let len = buttons.len().min(MAX_MENU_GATE_BUTTONS);
            gate.press_sequence[..len].copy_from_slice(&buttons[..len]);
            gate.press_sequence_len = len;
        }
        gate
    }

    /// The sequence button published at `window_offset_ms` into the
    /// current press window: the window is split evenly between the
    /// sequence buttons, so the default single-button sequence
    /// publishes it for the whole window and a two-button sequence
    /// (Down, A) publishes the first button for the first half and
    /// the second for the second half.
    fn press_button_at(&self, window_offset_ms: u64) -> u16 {
        let len = self.press_sequence_len.clamp(1, MAX_MENU_GATE_BUTTONS);
        let step = usize::try_from(
            window_offset_ms.saturating_mul(u64::try_from(len).unwrap_or(1)) / MENU_PRESS_HOLD_MS,
        )
        .unwrap_or(0);
        self.press_sequence[step.min(len - 1)]
    }

    fn update(
        &mut self,
        sample: Option<(u64, u64)>,
        now_ms: u64,
        engaged: bool,
    ) -> (u16, MenuGateEvent) {
        if self.stopped {
            return (0, MenuGateEvent::None);
        }
        let mut event = MenuGateEvent::None;
        if let Some((frame_index, draw_count)) = sample
            && frame_index != 0
            && frame_index != self.last_frame_index
        {
            self.last_frame_index = frame_index;
            self.saw_presented_frame = true;
            if draw_count > MENU_HEAVY_DRAWS {
                if self.detected {
                    self.stopped = true;
                    self.press_active = false;
                    return (0, MenuGateEvent::StoppedHeavy);
                }
                self.consecutive_menu_frames = 0;
            } else if draw_count >= menu_min_draws() {
                self.consecutive_menu_frames = self.consecutive_menu_frames.saturating_add(1);
                if !self.detected && self.consecutive_menu_frames >= MENU_DETECT_FRAMES {
                    self.detected = true;
                    self.screen_since_ms = now_ms;
                    self.next_press_ms = now_ms;
                    event = MenuGateEvent::Detected;
                }
            } else {
                self.consecutive_menu_frames = 0;
            }
        }
        // The loader's engagement watch saw the account-picker callback
        // registered: the start screen is interactive now, whatever the
        // presented-frame draw counts say. Treat it exactly like the
        // draw-count detection below, once.
        if engaged && !self.detected {
            self.detected = true;
            self.screen_since_ms = now_ms;
            self.next_press_ms = now_ms;
            event = MenuGateEvent::Detected;
        }
        if !self.detected {
            return (0, event);
        }
        if now_ms.saturating_sub(self.screen_since_ms) >= menu_active_window_ms() {
            self.stopped = true;
            self.press_active = false;
            return (0, MenuGateEvent::StoppedTimeout);
        }
        if now_ms < self.next_press_ms {
            self.press_active = false;
            return (0, event);
        }
        // Locate the press window containing `now_ms` (or the next
        // one) on the detection-anchored grid arithmetically —
        // O(1) however long the poll loop stalled, and a tick that
        // lands inside a later window presses normally instead of
        // treating every window before it as missed.
        let since_next = now_ms.saturating_sub(self.next_press_ms);
        let window_offset = since_next % MENU_PRESS_INTERVAL_MS;
        let window_start = self.next_press_ms.saturating_add(
            (since_next / MENU_PRESS_INTERVAL_MS).saturating_mul(MENU_PRESS_INTERVAL_MS),
        );
        if window_offset < MENU_PRESS_HOLD_MS {
            if window_start > self.next_press_ms {
                // A later window than the last tick observed: a
                // fresh press, however stale `press_active` is.
                self.press_active = false;
            }
            self.next_press_ms = window_start;
            if !self.press_active {
                self.press_active = true;
                if event == MenuGateEvent::None {
                    event = MenuGateEvent::PressStarted;
                }
            }
            return (self.press_button_at(window_offset), event);
        }
        self.press_active = false;
        self.next_press_ms = window_start.saturating_add(MENU_PRESS_INTERVAL_MS);
        (0, event)
    }
}

/// The latest presented-frame counters `(frame_index, draw_count)`
/// from the loader's `FramePresentation`, without cloning the
/// presented-frame history. The `Arc<Mutex<FramePresentation>>` is
/// fetched out of the graphics context exactly once and cached in
/// `cache` (the context never replaces that Arc after
/// construction): the one-time fetch takes the graphics lock
/// briefly, steady-state ticks take only the short presentation
/// lock and copy two integers out. `None` when the state is gone
/// or a lock is poisoned.
fn presented_frame_sample(
    cache: &mut Option<Arc<Mutex<FramePresentation>>>,
    state: &ServicesState,
) -> Option<(u64, u64)> {
    if cache.is_none() {
        *cache = state
            .graphics
            .lock()
            .ok()
            .map(|graphics| Arc::clone(&graphics.last_presentation));
    }
    let presentation = cache.as_ref()?;
    presentation.lock().ok().map(|frame| {
        (
            frame.frame_index,
            u64::try_from(frame.draw_count).unwrap_or(u64::MAX),
        )
    })
}

/// Environment variable holding the scheduled-key list
/// (`<seconds>:<Key>[:<hold-seconds>],...`); see [`parse_key_schedule`].
pub const KEYS_ENV_VAR: &str = "XENORA_KEYS";
/// Environment variable naming a file with the same schedule format,
/// reloaded (and its timeline restarted) when its stamp changes.
pub const KEYS_FILE_ENV_VAR: &str = "XENORA_KEYS_FILE";
/// Environment variable enabling synthetic A/Start pulses
/// (`XENORA_SYNTH_START_PRESS=1` only; any other value is off).
pub const SYNTH_START_PRESS_ENV_VAR: &str = "XENORA_SYNTH_START_PRESS";

/// Whether a `XENORA_SYNTH_START_PRESS` value enables synthetic
/// presses: only exactly `1` does.
fn synth_press_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == std::ffi::OsStr::new("1"))
}

/// Whether any scripted-input env var is set with a usable value: a
/// non-blank `XENORA_KEYS` schedule text, a non-empty
/// `XENORA_KEYS_FILE` path (even before the file exists), or
/// `XENORA_SYNTH_START_PRESS=1`. A set var requests slot-0 scripted
/// publication even in `Off`/headless runs (see
/// [`ControllerMode::poll_requested`]); with none set, `Off` starts
/// no thread at all.
#[must_use]
pub fn scripted_input_requested_from_values(
    keys: Option<&str>,
    keys_file: Option<&std::ffi::OsStr>,
    synth: Option<&std::ffi::OsStr>,
) -> bool {
    keys.is_some_and(|value| !value.trim().is_empty())
        || keys_file.is_some_and(|value| !value.is_empty())
        || synth_press_enabled(synth)
}

/// Whether the process environment requests scripted slot-0
/// publication; see [`scripted_input_requested_from_values`].
#[must_use]
pub fn scripted_input_requested_from_env() -> bool {
    scripted_input_requested_from_values(
        std::env::var(KEYS_ENV_VAR).ok().as_deref(),
        std::env::var_os(KEYS_FILE_ENV_VAR).as_deref(),
        std::env::var_os(SYNTH_START_PRESS_ENV_VAR).as_deref(),
    )
}
/// Default hold when an entry omits it. 120 ms is under
/// [`TAP_MAX_DOWN_MS`] (150 ms), so a default scheduled press is
/// also a manual-shaped tap; either way its published press is
/// latched after the window (see [`TapRetention`]) until the guest
/// read-acks it or [`LATCHED_HOLD_MS`] elapses. An explicit hold
/// keeps its literal nominal window — and is latched the same way
/// afterward at any duration.
const SCHEDULED_KEY_DEFAULT_HOLD_MS: u64 = 120;
/// How often the poll thread may stat `XENORA_KEYS_FILE` (100 ms; the
/// poll itself runs every 8 ms and must not touch the disk that often).
const SCHEDULED_KEYS_STAT_INTERVAL_MS: u64 = 100;

/// One parsed schedule entry, relative to its anchor (the controller
/// start for `XENORA_KEYS`, the last file reload for the file).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyScheduleEntry {
    pub at_ms: u64,
    pub hold_ms: u64,
    pub buttons: u16,
}

impl KeyScheduleEntry {
    fn absolute(self, anchor_ms: u64) -> ScheduledKeyPress {
        let start_ms = anchor_ms.saturating_add(self.at_ms);
        ScheduledKeyPress {
            start_ms,
            end_ms: start_ms.saturating_add(self.hold_ms),
            buttons: self.buttons,
        }
    }
}

/// One schedule entry pinned to the poll loop's monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledKeyPress {
    pub start_ms: u64,
    pub end_ms: u64,
    pub buttons: u16,
}

/// Maps a schedule key name to its XInput buttons. Keyboard names
/// follow the [`pressed_keys_to_xinput`] bindings (Enter/Space = A,
/// Esc = Start, Tab = Back, Backspace/Delete = B, arrows = D-pad);
/// single letters and pad names name the buttons directly, so `A`
/// means the A button, not the WASD `A` key. Matching ignores case
/// and `-`/`_`/space separators (`UpArrow`, `up-arrow`, `DPAD_UP`
/// are one name). Shoulder, thumb-click and Guide names follow the
/// `xenora-input` profile naming (`left-shoulder`, `right-thumb`,
/// `guide`) plus their common abbreviations (`LB`, `RB`, `L3`, `R3`).
///
/// Stick-direction and trigger names (`LeftStickDown`/`LSDown`/`LSD`,
/// `RightStickUp`, `LT`/`LeftTrigger`, `RT`) are deliberately not
/// accepted: a schedule entry carries only a `u16` button word
/// ([`KeyScheduleEntry::buttons`]), while stick directions live in
/// the snapshot's `i16` axes and triggers in its `u8` trigger fields,
/// so neither is representable in the schedule state type. Such
/// entries are skipped by the tolerant parser like any unknown key.
fn key_name_to_buttons(name: &str) -> Option<u16> {
    use xenora_input::buttons;
    let normalized: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    Some(match normalized.as_str() {
        "enter" | "return" | "a" | "south" | "buttona" | "accept" | "sprint" | "confirm"
        | "handbrake" => buttons::A,
        "space" => buttons::A,
        "esc" | "escape" | "start" | "menu" | "pause" => buttons::START,
        "tab" | "back" | "view" | "map" => buttons::BACK,
        "backspace" | "delete" | "del" | "b" | "east" | "buttonb" | "cancel" | "reload" => {
            buttons::B
        }
        "x" | "west" | "buttonx" | "jump" | "melee" => buttons::X,
        "y" | "north" | "buttony" | "entervehicle" => buttons::Y,
        "up" | "uparrow" | "arrowup" | "dpadup" => buttons::DPAD_UP,
        "down" | "downarrow" | "arrowdown" | "dpaddown" => buttons::DPAD_DOWN,
        "left" | "leftarrow" | "arrowleft" | "dpadleft" => buttons::DPAD_LEFT,
        "right" | "rightarrow" | "arrowright" | "dpadright" | "interact" => buttons::DPAD_RIGHT,
        "leftshoulder" | "lb" | "l1" | "weaponwheel" | "wheel" => buttons::LEFT_SHOULDER,
        "rightshoulder" | "rb" | "r1" | "cover" => buttons::RIGHT_SHOULDER,
        "leftthumb"
        | "leftthumbstick"
        | "leftstickclick"
        | "leftthumbstickclick"
        | "l3"
        | "leftstick"
        | "crouch"
        | "shift" => buttons::LEFT_THUMB,
        "rightthumb"
        | "rightthumbstick"
        | "rightstickclick"
        | "rightthumbstickclick"
        | "r3"
        | "rightstick"
        | "lookbehind" => buttons::RIGHT_THUMB,
        // Focus presses both sticks; the result is still one button word.
        "focus" | "capslock" => buttons::LEFT_THUMB | buttons::RIGHT_THUMB,
        "guide" | "guidebutton" | "home" => buttons::GUIDE,
        _ => return None,
    })
}

/// Parses one schedule time field to milliseconds: a bare number is
/// seconds, a trailing `s` is seconds too, a trailing `ms` is
/// milliseconds. Negative and non-finite values are rejected (the
/// caller skips the entry).
fn parse_schedule_ms(field: &str) -> Option<u64> {
    let field = field.trim().to_ascii_lowercase();
    let (digits, scale) = if let Some(digits) = field.strip_suffix("ms") {
        (digits, 1.0)
    } else if let Some(digits) = field.strip_suffix('s') {
        (digits, 1_000.0)
    } else {
        (field.as_str(), 1_000.0)
    };
    let value: f64 = digits.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * scale).round() as u64)
}

/// Most presses one repeat entry may expand to. A typo such as
/// `0-1000000/0.001:Enter` would otherwise build millions of entries;
/// an entry past this bound is skipped like any other malformed one.
const MAX_REPEAT_ENTRIES: u64 = 4_096;

/// Parses one schedule time field to the press times it names: a
/// single time ([`parse_schedule_ms`]), or a repeat
/// `<start>-<end>[/<step>]` with each time in the same forms and the
/// step defaulting to one second. The end is inclusive and a range
/// whose start is past its end, whose step is zero, or that expands
/// past [`MAX_REPEAT_ENTRIES`] is rejected (`None`, so the caller
/// skips only that entry). A field that parses as one time is always
/// one time: `1e-3` stays 1 ms rather than reading as a range.
fn parse_schedule_times(field: &str) -> Option<Vec<u64>> {
    if let Some(single) = parse_schedule_ms(field) {
        return Some(vec![single]);
    }
    let (range, step_ms) = match field.split_once('/') {
        Some((range, step)) => (range, parse_schedule_ms(step)?),
        None => (field, 1_000),
    };
    let (start, end) = range.split_once('-')?;
    let start = parse_schedule_ms(start)?;
    let end = parse_schedule_ms(end)?;
    if step_ms == 0 || start > end {
        return None;
    }
    let count = (end - start) / step_ms + 1;
    if count > MAX_REPEAT_ENTRIES {
        return None;
    }
    Some((0..count).map(|i| start + i * step_ms).collect())
}

/// Parses a schedule text (the `XENORA_KEYS` value or the
/// `XENORA_KEYS_FILE` contents): entries `<seconds>:<Key>`
/// or `<seconds>:<Key>:<hold-seconds>` separated by commas,
/// semicolons or newlines. A time may repeat:
/// `<start>-<end>[/<step>]:<Key>[:<hold-seconds>]` presses the key at
/// every step from start to end (both inclusive, step one second
/// unless given), e.g. `4-80/2:Enter` for the reference port's press
/// every two seconds from 4 s to 80 s. Parsing is tolerant — blank
/// fields, unknown keys and unparseable/negative times skip only
/// their own entry, so one malformed entry never drops the rest of a
/// (possibly half-written, despite the atomic-publish guidance)
/// schedule. A missing hold defaults to
/// [`SCHEDULED_KEY_DEFAULT_HOLD_MS`]; a zero hold is kept literally
/// (an empty window that never publishes).
#[must_use]
pub fn parse_key_schedule(text: &str) -> Vec<KeyScheduleEntry> {
    let mut entries = Vec::new();
    for raw in text.split([',', ';', '\n', '\r']) {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let fields: Vec<&str> = raw.split(':').map(str::trim).collect();
        if !(2..=3).contains(&fields.len()) {
            continue;
        }
        let Some(times) = parse_schedule_times(fields[0]) else {
            continue;
        };
        let Some(buttons) = key_name_to_buttons(fields[1]) else {
            continue;
        };
        let hold_ms = if fields.len() == 3 {
            match parse_schedule_ms(fields[2]) {
                Some(hold_ms) => hold_ms,
                None => continue,
            }
        } else {
            SCHEDULED_KEY_DEFAULT_HOLD_MS
        };
        entries.extend(times.into_iter().map(|at_ms| KeyScheduleEntry {
            at_ms,
            hold_ms,
            buttons,
        }));
    }
    entries
}

/// The scheduled buttons held at `now_ms` (poll-loop monotonic clock):
/// the OR of every press whose `[start, end)` window contains it.
fn scheduled_buttons_at(presses: &[ScheduledKeyPress], now_ms: u64) -> u16 {
    let mut buttons = 0;
    for press in presses {
        if press.start_ms <= now_ms && now_ms < press.end_ms {
            buttons |= press.buttons;
        }
    }
    buttons
}

/// The active scheduled-key presses, from `XENORA_KEYS` (anchored at
/// construction — the first poll) plus `XENORA_KEYS_FILE` (anchored
/// at each reload). Default OFF: constructed with neither source it
/// never publishes a button and never touches the filesystem.
#[derive(Debug, Default)]
pub struct ScheduledKeys {
    env_presses: Vec<ScheduledKeyPress>,
    file_presses: Vec<ScheduledKeyPress>,
    file_path: Option<PathBuf>,
    /// `(mtime, len)` of the file contents currently published.
    file_stamp: Option<(SystemTime, u64)>,
    last_stat_ms: u64,
}

impl ScheduledKeys {
    /// Builds a schedule from an optional env text and file path,
    /// anchored at `now_ms`. A readable file is published at once;
    /// a missing/unreadable one simply starts empty and may appear
    /// on a later [`Self::refresh`].
    #[must_use]
    pub fn new(env_text: Option<&str>, file_path: Option<PathBuf>, now_ms: u64) -> Self {
        let env_presses = env_text.map_or_else(Vec::new, |text| {
            parse_key_schedule(text)
                .into_iter()
                .map(|entry| entry.absolute(now_ms))
                .collect()
        });
        let mut keys = Self {
            env_presses,
            file_presses: Vec::new(),
            file_path,
            file_stamp: None,
            last_stat_ms: now_ms,
        };
        keys.load_file(now_ms);
        keys
    }

    /// Builds the schedule from `XENORA_KEYS` / `XENORA_KEYS_FILE`,
    /// anchored at `now_ms` (the poll loop passes its first-poll
    /// clock reading, so `0` is the controller start).
    #[must_use]
    pub fn from_env(now_ms: u64) -> Self {
        let file_path = std::env::var_os(KEYS_FILE_ENV_VAR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self::new(
            std::env::var(KEYS_ENV_VAR).ok().as_deref(),
            file_path,
            now_ms,
        )
    }

    /// Whether any schedule source is configured (env entries present
    /// or a file path set, even before the file exists).
    #[must_use]
    pub fn is_configured(&self) -> bool {
        !self.env_presses.is_empty() || self.file_path.is_some()
    }

    /// Total published presses (env + file), for diagnostics.
    #[must_use]
    pub fn press_count(&self) -> usize {
        self.env_presses.len() + self.file_presses.len()
    }

    /// The file whose changes [`Self::refresh`] watches, if any.
    #[must_use]
    pub fn file_path(&self) -> Option<&std::path::Path> {
        self.file_path.as_deref()
    }

    /// Stats the watched file at most once per
    /// [`SCHEDULED_KEYS_STAT_INTERVAL_MS`]; on a stamp change,
    /// tolerantly re-parses it and restarts the file timeline at
    /// `now_ms`. A file that cannot be read keeps the previous
    /// schedule (and its stamp stays stale, so the next stat
    /// retries); a deleted file clears the file presses. Returns
    /// whether the published file schedule changed.
    pub fn refresh(&mut self, now_ms: u64) -> bool {
        if self.file_path.is_none()
            || now_ms.saturating_sub(self.last_stat_ms) < SCHEDULED_KEYS_STAT_INTERVAL_MS
        {
            return false;
        }
        self.last_stat_ms = now_ms;
        self.load_file(now_ms)
    }

    fn load_file(&mut self, now_ms: u64) -> bool {
        let Some(path) = self.file_path.clone() else {
            return false;
        };
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                if self.file_stamp.take().is_some() {
                    self.file_presses.clear();
                    return true;
                }
                return false;
            }
        };
        let stamp = metadata
            .modified()
            .ok()
            .map(|mtime| (mtime, metadata.len()));
        if stamp.is_some() && stamp == self.file_stamp {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        // Atomic publish from the reader's side: the whole parsed
        // file schedule replaces the old one in a single assignment,
        // restarted from this reload instant.
        self.file_presses = parse_key_schedule(&text)
            .into_iter()
            .map(|entry| entry.absolute(now_ms))
            .collect();
        self.file_stamp = stamp;
        true
    }

    /// Buttons to OR into the published slot-0 state at `now_ms`.
    #[must_use]
    pub fn buttons_at(&self, now_ms: u64) -> u16 {
        scheduled_buttons_at(&self.env_presses, now_ms)
            | scheduled_buttons_at(&self.file_presses, now_ms)
    }
}

/// State shared between the poll thread and the present-window loop.
pub struct SharedState {
    inner: Mutex<SharedInner>,
}

struct SharedInner {
    pads: Vec<RawPad>,
    key_edges: VecDeque<KeyEdge>,
    pressed_keys: BTreeSet<u16>,
    /// Keys seen down since the last latched snapshot was consumed.
    /// A tap that ends between two polls never appears in
    /// `pressed_keys` at poll time; latching it on key-down lets the
    /// next poll publish it once (see `pressed_keys_latched`).
    latched_keys: BTreeSet<u16>,
    /// The active keyboard table and one translator reused by every
    /// latched snapshot: the bindings are grouped by key once, at
    /// startup, instead of on every 8 ms poll.
    keyboard_config: KeyboardConfig,
    translator: KeyboardTranslator,
}

impl SharedState {
    pub fn new() -> Self {
        let keyboard_config = KeyboardConfig::default();
        let translator = KeyboardTranslator::new(keyboard_config.clone());
        Self {
            inner: Mutex::new(SharedInner {
                pads: Vec::new(),
                key_edges: VecDeque::new(),
                pressed_keys: BTreeSet::new(),
                latched_keys: BTreeSet::new(),
                keyboard_config,
                translator,
            }),
        }
    }

    /// Selects the keyboard table used by every later latched snapshot
    /// (see [`KeyboardLayout`]). Called once when the poll thread starts;
    /// the translator's bindings are re-grouped only here.
    pub fn set_keymap(&self, layout: KeyboardLayout) {
        let mut inner = self.lock();
        if inner.keyboard_config == KeyboardConfig::for_layout(layout) {
            return;
        }
        inner.keyboard_config = KeyboardConfig::for_layout(layout);
        inner.translator = KeyboardTranslator::new(inner.keyboard_config.clone());
    }

    /// The keyboard table currently in use.
    pub fn keymap(&self) -> KeyboardLayout {
        let inner = self.lock();
        if inner.keyboard_config == KeyboardConfig::for_layout(KeyboardLayout::Legacy) {
            KeyboardLayout::Legacy
        } else if inner.keyboard_config == KeyboardConfig::for_layout(KeyboardLayout::Xbox) {
            KeyboardLayout::Xbox
        } else {
            KeyboardLayout::Pc
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replaces the latest raw snapshots (poll thread only).
    pub fn store_pads(&self, pads: Vec<RawPad>) {
        self.lock().pads = pads;
    }

    /// Replaces the latest raw snapshots from a borrowed slice,
    /// reusing the stored buffer's capacity (poll thread hot path:
    /// no per-tick clone allocation after the first ticks grow the
    /// buffer to its working capacity).
    pub fn store_pads_slice(&self, pads: &[RawPad]) {
        let mut inner = self.lock();
        inner.pads.clear();
        inner.pads.extend_from_slice(pads);
    }

    /// Appends key transitions drained by the window loop (poll thread).
    pub fn push_key_edges(&self, edges: impl IntoIterator<Item = KeyEdge>) {
        self.lock().key_edges.extend(edges);
    }

    /// Removes and returns every queued key transition (window loop only).
    pub fn take_key_edges(&self) -> Vec<KeyEdge> {
        self.lock().key_edges.drain(..).collect()
    }

    /// Records one physical key transition fed by the present-window
    /// loop (`KeyDown`/`KeyUp`, repeats included: recording a held key
    /// again is a no-op for the held set). Every key-down also latches
    /// the key for the next [`Self::pressed_keys_latched`] snapshot, so
    /// a tap released before the next poll is still published once;
    /// a key-up removes the held entry but never the latch. Unbound
    /// keys are stored too; the mapping in [`pressed_keys_to_xinput`]
    /// ignores them.
    pub fn record_key(&self, keycode: u16, down: bool) {
        let mut inner = self.lock();
        let changed = if down {
            inner.latched_keys.insert(keycode);
            inner.pressed_keys.insert(keycode)
        } else {
            inner.pressed_keys.remove(&keycode)
        };
        if changed && std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
            eprintln!(
                "[event-trace] record_key keycode={keycode:#x} down={down} held={:?}",
                inner.pressed_keys
            );
        }
    }

    /// Snapshot of the currently held physical key codes, sorted.
    pub fn pressed_keys(&self) -> Vec<u16> {
        self.lock().pressed_keys.iter().copied().collect()
    }

    /// The held physical key codes appended to `out` (sorted), clearing it
    /// first. The poll thread reuses one buffer, so the prompt tracker costs
    /// no allocation in steady state.
    pub fn pressed_keys_into(&self, out: &mut Vec<u16>) {
        let inner = self.lock();
        out.clear();
        out.extend(inner.pressed_keys.iter().copied());
    }

    /// Held keys plus every key latched by a key-down since the last
    /// call (sorted), clearing the latch set. The keyboard poll tick
    /// consumes this once per tick: a key tapped entirely between two
    /// polls appears in exactly one snapshot, and a key still held
    /// keeps appearing through the held set on every tick.
    pub fn pressed_keys_latched(&self) -> Vec<u16> {
        let mut inner = self.lock();
        let latched = std::mem::take(&mut inner.latched_keys);
        inner.pressed_keys.union(&latched).copied().collect()
    }

    /// The guest XInput snapshot for the held physical keys; see
    /// [`pressed_keys_to_xinput`].
    #[must_use]
    pub fn keyboard_xinput_state(&self) -> XInputControllerState {
        pressed_keys_to_xinput(&self.pressed_keys())
    }

    /// The guest XInput snapshot for one keyboard poll tick: held keys
    /// plus taps latched since the previous tick (consuming the
    /// latch). See [`Self::pressed_keys_latched`].
    #[must_use]
    pub fn keyboard_xinput_state_latched(&self) -> XInputControllerState {
        pressed_keys_to_xinput(&self.pressed_keys_latched())
    }

    /// The same snapshot as [`Self::keyboard_xinput_state_latched`]
    /// (held keys plus taps latched since the previous call,
    /// consuming the latch), computed by feeding the held∪latched
    /// union straight into the translator under the lock — no
    /// intermediate key-code vector on the poll hot path.
    #[must_use]
    pub fn keyboard_xinput_state_latched_direct(&self) -> XInputControllerState {
        let mut inner = self.lock();
        let latched = std::mem::take(&mut inner.latched_keys);
        // Split the guard's fields so the key-set borrow and the
        // translator borrow are disjoint (a guard as a whole cannot be
        // borrowed both ways).
        let SharedInner {
            pressed_keys,
            translator,
            ..
        } = &mut *inner;
        // Reuse the one translator: clear the previous tick's held keys,
        // then feed this tick's union. No key vector, no per-tick
        // re-grouping of the bindings.
        translator.release_all();
        for &key in pressed_keys.union(&latched) {
            translator.key_down(key, 0);
        }
        translator_to_xinput(translator)
    }

    /// Number of pads in the latest snapshot.
    pub fn pad_count(&self) -> usize {
        self.lock().pads.len()
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII handle for the poll thread: dropping it signals the thread to stop
/// and joins it, so no polling outlives the run that started it.
pub struct ControllerPoll {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ControllerPoll {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Starts the dedicated `xenora-controller-poll` thread. `guest` is a weak
/// handle to the run's service state: the thread upgrades it each tick to
/// publish snapshots and exits when the state is gone. In `keyboard`
/// mode only slot 0 is published, from the keyboard snapshot in
/// `shared`; slots 1..3 are never touched.
pub fn start(
    guest: Weak<ServicesState>,
    shared: Arc<SharedState>,
    mode: ControllerMode,
) -> ControllerPoll {
    let stop = Arc::new(AtomicBool::new(false));
    // One read of XENORA_KEYMAP for the run; the shared translator groups
    // the selected table once here instead of on every poll.
    let layout = KeyboardLayout::from_env();
    shared.set_keymap(layout);
    if layout != KeyboardLayout::default() {
        eprintln!(
            "[controller] keyboard layout: {} ({} selected)",
            layout.name(),
            xenora_input::keyboard::KEYMAP_ENV_VAR
        );
    }
    if mode == ControllerMode::Keyboard {
        eprintln!(
            "[controller] keyboard mode: physical keyboard publishes to guest XInput slot 0 \
             (Enter/Space=A, WASD=left stick, arrows=D-pad, Esc=Start, Tab=Back); \
             physical pads still post synthetic Mac key events to this window only \
             (use --controller auto for guest gamepads)"
        );
    } else if mode.requested() {
        eprintln!(
            "[controller] polling physical game controllers for guest XInput slots 0-3 at ~125 Hz"
        );
    } else if scripted_input_requested_from_env() {
        eprintln!(
            "[controller] scripted-only mode: publishing scheduled/synthetic presses \
             to guest XInput slot 0 (no physical polling)"
        );
    }
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("xenora-controller-poll".into())
        .spawn(move || poll_loop(guest, shared, mode, thread_stop))
        .map_err(|error| eprintln!("[controller] poll thread not started: {error}"))
        .ok();
    ControllerPoll { stop, handle }
}

fn poll_loop(
    guest: Weak<ServicesState>,
    shared: Arc<SharedState>,
    mode: ControllerMode,
    stop: Arc<AtomicBool>,
) {
    // Reused across ticks (cleared/refilled, never reallocated in
    // steady state): current pads and the previous tick's pads for
    // keyboard-mode edge detection swap buffers each tick.
    let mut pads: Vec<RawPad> = Vec::new();
    let mut previous: Vec<RawPad> = Vec::new();
    // Reused keyboard-mode key-edge scratch, drained into the
    // shared queue each tick.
    let mut key_edge_scratch: Vec<KeyEdge> = Vec::new();
    // Prompt look: one tracker and one reused key buffer for the whole run.
    // It follows deliberate pad/keyboard/mouse input and publishes the result
    // for the rest of the process; changes are logged once here.
    let mut prompt_feed = PromptFeed::default();
    let mut prompt_keys: Vec<u16> = Vec::new();
    let mut logged_empty = false;
    let mut logged_count: Option<usize> = None;
    // Monotonic clock for tap retention timestamps.
    let started = std::time::Instant::now();
    // Deadline grid for the ~125 Hz poll: the next tick's deadline advances
    // by whole periods from this one, so slow work skips missed deadlines
    // instead of sliding the whole cadence later (see `advance_poll_deadline`).
    let mut next_poll = Duration::ZERO;
    // Last publication per slot: a tick whose snapshot is unchanged skips the
    // XInput setter (and its slot lock) entirely.
    let mut published_slots = PublishedSlots::default();
    // Per-slot controller-family memo for `poll_native_into`: the product
    // category is recognized once per identity, not on every 8 ms tick.
    let mut family_cache = FamilyCache::default();
    // One tap-retention tracker per guest slot (auto pads), plus one for
    // the keyboard virtual pad in keyboard mode.
    let mut auto_tap_retention = [TapRetention::default(); MAX_PADS];
    let mut keyboard_tap_retention = TapRetention::default();
    let mut off_tap_retention = TapRetention::default();
    // Opt-in synthetic A/Start pulses for titles whose idle/landing
    // screen waits for a first button press (measured shape for the title:
    // the idle screen waits for Start/A forever with no pad connected).
    let synth_press = synth_press_enabled(std::env::var_os(SYNTH_START_PRESS_ENV_VAR).as_deref());
    let mut synth_tick: u64 = 0;
    // State-gated menu presses (same opt-in): replaces the timed
    // supercycle once presented frames exist; the supercycle stays
    // as fallback until the first presented frame is observed.
    // The presented-frame Arc is cached on first use (see
    // `presented_frame_sample`); both are O(1) scalars per tick.
    // The press sequence defaults to A only; `XENORA_MENU_GATE_BUTTONS`
    // configures e.g. Down-then-A for setup screens.
    let menu_gate_buttons = menu_gate_buttons_from_env();
    let menu_gate_label = if menu_gate_buttons == [MENU_BUTTONS] {
        "A".to_owned()
    } else {
        std::env::var(MENU_GATE_BUTTONS_ENV_VAR)
            .map(|value| value.trim().to_owned())
            .unwrap_or_else(|_| "A".to_owned())
    };
    if menu_gate_label != "A" {
        eprintln!(
            "[controller] menu-gate press sequence configured via \
             XENORA_MENU_GATE_BUTTONS={menu_gate_label} (split evenly within each \
             {} ms state-gated press; timed supercycle unchanged)",
            MENU_PRESS_HOLD_MS
        );
    }
    let mut menu_gate = MenuGate::with_buttons(&menu_gate_buttons);
    let mut menu_presentation: Option<Arc<Mutex<FramePresentation>>> = None;
    // Opt-in scheduled presses (default OFF: no schedule unless
    // XENORA_KEYS / XENORA_KEYS_FILE is set), anchored at this first
    // poll — `started` was taken just above, so its clock reads ~0.
    // Focus-independent: the buttons merge into the published XInput
    // state below, never into window key events.
    let mut scheduled_keys = ScheduledKeys::from_env(0);
    if scheduled_keys.is_configured() {
        eprintln!(
            "[controller] scheduled key presses active ({} press(es){}); anchored at controller start",
            scheduled_keys.press_count(),
            scheduled_keys
                .file_path()
                .map_or_else(String::new, |path| format!(", watching {}", path.display()))
        );
    }
    while !stop.load(Ordering::Acquire) {
        // `Off` is scripted-only: never read physical pads, so the
        // reused pad buffer stays empty and every merge below sees
        // no physical input (explicit off stays off).
        if mode != ControllerMode::Off {
            poll_native_into(&mut pads, &mut family_cache);
        }
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // One menu-gate update per tick (only under the synth
        // opt-in, so the sampling lock is never taken otherwise).
        let menu_buttons = if synth_press {
            let guest_state = guest.upgrade();
            let engaged = guest_state.as_ref().is_some_and(|state| state.engagement());
            let sample = guest_state
                .as_ref()
                .and_then(|state| presented_frame_sample(&mut menu_presentation, state));
            let (buttons, event) = menu_gate.update(sample, now_ms, engaged);
            match event {
                MenuGateEvent::Detected => eprintln!(
                    "{}",
                    menu_detected_message(&menu_gate_label, menu_min_draws())
                ),
                MenuGateEvent::PressStarted => eprintln!(
                    "[controller] menu mode: {menu_gate_label} press (state-gated; latched until read-acked)"
                ),
                MenuGateEvent::StoppedHeavy => eprintln!(
                    "[controller] menu mode: stopped permanently (presented frame with > {MENU_HEAVY_DRAWS} draws)"
                ),
                MenuGateEvent::StoppedTimeout => {
                    eprintln!("{}", menu_timeout_message(menu_active_window_ms()))
                }
                MenuGateEvent::None => {}
            }
            buttons
        } else {
            0
        };
        // Timed supercycle fallback: keeps pressing until the menu gate
        // detects an interactive screen, not merely until the first
        // presented frame. A title that only presents a thin/black frame
        // while waiting for its first button press must still receive
        // the synthetic A/Start pulses.
        let timed_synth_enabled = synth_press && !menu_gate.detected;
        if scheduled_keys.refresh(now_ms) {
            eprintln!(
                "[controller] reloaded scheduled key presses from {}; schedule restarted",
                scheduled_keys
                    .file_path()
                    .map_or_else(|| "?".to_string(), |path| path.display().to_string())
            );
        }
        let scheduled_buttons = scheduled_keys.buttons_at(now_ms);
        if mode != ControllerMode::Off && pads.is_empty() && !logged_empty {
            logged_empty = true;
            eprintln!("[controller] no controller found (polling continues for hotplug)");
        }
        if logged_count != Some(pads.len()) {
            logged_count = Some(pads.len());
            if !pads.is_empty() {
                eprintln!("[controller] connected_pads={}", pads.len());
            }
        }
        // Prompt look: feed this tick's pads (with their families), the held
        // physical keys and the existing menu-gate state, then publish and log
        // only actual changes. Scripted presses never enter the tracker: they
        // are button words, not physical key codes.
        for slot in 0..MAX_PADS {
            match pads.get(slot) {
                Some(raw) => prompt_feed.pad(
                    slot,
                    raw.family.unwrap_or(Family::GenericExtended),
                    pad_state(raw_to_xinput(raw)),
                ),
                None => prompt_feed.unplug(slot),
            }
        }
        shared.pressed_keys_into(&mut prompt_keys);
        prompt_feed.keys(&prompt_keys);
        prompt_feed.set_menu(menu_gate.detected && !menu_gate.stopped);
        if let Some(look) = prompt_feed.refresh() {
            eprintln!("[controller] prompt look: {}", look.name());
        }
        match mode {
            ControllerMode::Auto => {
                let Some(state) = guest.upgrade() else {
                    break;
                };
                for slot in 0..MAX_PADS {
                    // Scheduled and synthetic presses are
                    // physical-level input for slot 0: OR them into the
                    // snapshot *before* tap retention, so a scheduled
                    // press landing during a lift-before-press window
                    // stays published up like any other re-press instead
                    // of bypassing the lift. Slot 0's physical snapshot
                    // is the pad's when present and the neutral stand-in
                    // when not, so scheduled presses also reach a waiting
                    // title through the fallback pad. The scripted mask
                    // is handed to retention separately so those presses
                    // latch until the guest read-acks them (see
                    // `TapRetention::apply_with_latched`).
                    let snapshot = if slot == 0 {
                        let pad_snapshot = pads.get(0).map(raw_to_xinput);
                        let mut physical = pad_snapshot.unwrap_or_default();
                        // Pad-less keyboard fallback (see
                        // `auto_fallback_keyboard_state`): the full
                        // latched keyboard snapshot, drained every
                        // tick, published only while no pad is
                        // present (a pad snapshot wins untouched).
                        let (keyboard_fallback, keyboard_buttons) =
                            auto_fallback_keyboard_state(&shared, !pads.is_empty());
                        if pads.is_empty() {
                            physical = keyboard_fallback;
                        }
                        // The supercycle advances every tick; the
                        // timed pulse (fallback only, see above) and
                        // the state-gated menu press merge unless a
                        // pad button is active (see
                        // `synth_buttons_for_tick`). Suppressed
                        // pulses are not scripted input this tick.
                        if synth_press {
                            synth_tick = synth_tick.wrapping_add(1);
                        }
                        let pad_buttons = pad_snapshot.map_or(0, |snapshot| snapshot.buttons);
                        let timed_buttons =
                            synth_buttons_for_tick(timed_synth_enabled, pad_buttons, synth_tick);
                        if timed_buttons != 0
                            && let Some(label) = synth_pulse_started(synth_tick)
                        {
                            eprintln!(
                                "[controller] synthetic {label} pulse (XENORA_SYNTH_START_PRESS=1)"
                            );
                        }
                        let menu_merged = if pad_buttons == 0 { menu_buttons } else { 0 };
                        let synth_buttons = timed_buttons | menu_merged;
                        // Keyboard presses join the read-ack-latched set:
                        // a held key is physical anyway, but a tap released
                        // between polls stays down until the guest reads it
                        // instead of for a blind fixed window.
                        let latched_buttons = scheduled_buttons | synth_buttons | keyboard_buttons;
                        physical.buttons |= scheduled_buttons | synth_buttons;
                        let (current_ordinal, last_read_ordinal) = state.xinput_ordinals(0);
                        Some(retained_snapshot_latched(
                            &mut auto_tap_retention[0],
                            physical,
                            latched_buttons,
                            now_ms,
                            current_ordinal,
                            last_read_ordinal,
                        ))
                    } else {
                        pads.get(slot).map(|raw| {
                            retained_snapshot(
                                &mut auto_tap_retention[slot],
                                raw_to_xinput(raw),
                                now_ms,
                            )
                        })
                    };
                    let publication = auto_slot_snapshot(slot, snapshot);
                    published_slots.publish(&state, slot, publication);
                }
            }
            ControllerMode::Keyboard => {
                key_edge_scratch.clear();
                let mut before = previous.iter();
                for pad in &pads {
                    key_edges_into(&mut key_edge_scratch, before.next(), pad);
                }
                for pad in before {
                    key_edges_into(&mut key_edge_scratch, Some(pad), &RawPad::default());
                }
                shared.push_key_edges(key_edge_scratch.drain(..));
                // Guest-visible virtual keyboard pad: slot 0 stays
                // connected for the whole mode (the keyboard is always
                // present) and neutral until keys are held. Re-publishing
                // an unchanged snapshot does not advance the guest packet
                // number, so this costs nothing while idle.
                if let Some(state) = guest.upgrade() {
                    // Latched snapshot (held keys plus taps released
                    // since the last tick), with scheduled/synthetic
                    // presses OR-ed in as physical-level input *before*
                    // tap retention, so they obey the same lift windows
                    // as a physical re-press instead of bypassing them.
                    let mut physical = shared.keyboard_xinput_state_latched_direct();
                    // The keyboard's own presses are read-ack-latched too
                    // (see `TapRetention`): a tap shorter than one poll
                    // window is not lost, and an acked press lifts at once.
                    let keyboard_buttons = physical.buttons;
                    if synth_press {
                        synth_tick = synth_tick.wrapping_add(1);
                    }
                    // No physical pad drives this slot, so there is
                    // no pad button to suppress the pulses by.
                    let timed_buttons = synth_buttons_for_tick(timed_synth_enabled, 0, synth_tick);
                    if timed_buttons != 0
                        && let Some(label) = synth_pulse_started(synth_tick)
                    {
                        eprintln!(
                            "[controller] synthetic {label} pulse (XENORA_SYNTH_START_PRESS=1)"
                        );
                    }
                    let synth_buttons = timed_buttons | menu_buttons;
                    let latched_buttons = scheduled_buttons | synth_buttons | keyboard_buttons;
                    physical.buttons |= scheduled_buttons | synth_buttons;
                    let (current_ordinal, last_read_ordinal) = state.xinput_ordinals(0);
                    let snapshot = retained_snapshot_latched(
                        &mut keyboard_tap_retention,
                        physical,
                        latched_buttons,
                        now_ms,
                        current_ordinal,
                        last_read_ordinal,
                    );
                    published_slots.publish(&state, 0, Some(snapshot));
                }
            }
            ControllerMode::Off => {
                // Scripted-only publishing: this thread runs in
                // `Off` only when a scripted-input env var requested
                // it (`poll_requested`), mainly headless/unattended
                // runs with no window. Publish the neutral slot-0
                // scripted snapshot every tick — scheduled presses,
                // the timed synthetic supercycle (fallback until the
                // first presented frame), and the state-gated menu
                // press merged exactly like the `auto` fallback
                // slot 0, minus any physical pad/keyboard input.
                if let Some(state) = guest.upgrade() {
                    if synth_press {
                        synth_tick = synth_tick.wrapping_add(1);
                    }
                    let timed_buttons = synth_buttons_for_tick(timed_synth_enabled, 0, synth_tick);
                    if timed_buttons != 0
                        && let Some(label) = synth_pulse_started(synth_tick)
                    {
                        eprintln!(
                            "[controller] synthetic {label} pulse (XENORA_SYNTH_START_PRESS=1)"
                        );
                    }
                    let latched_buttons = scheduled_buttons | timed_buttons | menu_buttons;
                    let (current_ordinal, last_read_ordinal) = state.xinput_ordinals(0);
                    let snapshot = off_mode_scripted_snapshot(
                        &mut off_tap_retention,
                        latched_buttons,
                        now_ms,
                        current_ordinal,
                        last_read_ordinal,
                    );
                    published_slots.publish(&state, 0, Some(snapshot));
                }
            }
        }
        shared.store_pads_slice(&pads);
        std::mem::swap(&mut previous, &mut pads);
        let (next, sleep) = advance_poll_deadline(next_poll, started.elapsed(), POLL_PERIOD);
        next_poll = next;
        if !sleep.is_zero() {
            std::thread::sleep(sleep);
        }
    }
    // Disconnect every slot this thread filled so a later run phase never
    // observes a stale pad through a still-live service state.
    if let Some(state) = guest.upgrade() {
        match mode {
            ControllerMode::Auto => {
                for slot in 0..MAX_PADS {
                    state.set_xinput_controller(slot as u32, None);
                }
            }
            ControllerMode::Keyboard => {
                state.set_xinput_controller(0, None);
            }
            ControllerMode::Off => {
                state.set_xinput_controller(0, None);
            }
        }
    }
}

/// Reads every connected extended or micro gamepad. On non-macOS builds
/// (and when the GameController class is unavailable) this is an empty
/// stub: the flag then degrades to the same silent no-controller no-op.
#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn poll_native_into(pads: &mut Vec<RawPad>, _family_cache: &mut FamilyCache) {
    pads.clear();
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn poll_native_into(pads: &mut Vec<RawPad>, family_cache: &mut FamilyCache) {
    pads.clear();
    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};

    // SAFETY (all calls below): every message is guarded by
    // respondsToSelector (or the class lookup), the objects are the
    // framework's own GCController/GCExtendedGamepad/GCMicroGamepad and
    // their element objects, and returns match the SDK declarations
    // (NSArray of GCController; element objects or nil; BOOL isPressed;
    // float value). Values are copied out as plain f64/u32 before the
    // autoreleasepool drains, so nothing borrows framework objects.
    // `msg_send!` needs literal selectors, hence the guarded macros:
    // `sub!` sends a no-argument object getter or yields None,
    // `has!` tells whether such a getter exists, `btn!` reads an
    // element's isPressed, `val!` reads an element's or axis's float
    // value, and `stick!` chains stick -> axis -> value.
    macro_rules! sub {
        ($owner:expr, $sel:ident) => {{
            if !unsafe { msg_send![$owner, respondsToSelector: objc2::sel!($sel)] } {
                None
            } else {
                unsafe { msg_send![$owner, $sel] }
            }
        }};
    }
    macro_rules! has {
        ($owner:expr, $sel:ident) => {{
            let element: Option<Retained<AnyObject>> = sub!($owner, $sel);
            element.is_some()
        }};
    }
    macro_rules! btn {
        ($owner:expr, $sel:ident) => {{
            let element: Option<Retained<AnyObject>> = sub!($owner, $sel);
            match element {
                Some(element)
                    if unsafe {
                        msg_send![&*element, respondsToSelector: objc2::sel!(isPressed)]
                    } =>
                {
                    unsafe { msg_send![&*element, isPressed] }
                }
                _ => false,
            }
        }};
    }
    macro_rules! val {
        ($owner:expr, $sel:ident) => {{
            let element: Option<Retained<AnyObject>> = sub!($owner, $sel);
            match element {
                Some(element)
                    if unsafe { msg_send![&*element, respondsToSelector: objc2::sel!(value)] } =>
                {
                    let value: f32 = unsafe { msg_send![&*element, value] };
                    f64::from(value)
                }
                _ => 0.0,
            }
        }};
    }
    macro_rules! stick {
        ($owner:expr, $sel_stick:ident, $sel_axis:ident) => {{
            let stick: Option<Retained<AnyObject>> = sub!($owner, $sel_stick);
            match stick {
                Some(stick) => val!(&*stick, $sel_axis),
                None => 0.0,
            }
        }};
    }

    autoreleasepool(|_| {
        let Some(class) = AnyClass::get(c"GCController") else {
            return;
        };
        if !unsafe { msg_send![class, respondsToSelector: objc2::sel!(controllers)] } {
            return;
        }
        // SAFETY: +[GCController controllers] returns NSArray<GCController*>.
        let controllers: Option<Retained<AnyObject>> = unsafe { msg_send![class, controllers] };
        let Some(controllers) = controllers else {
            return;
        };
        let count: usize = unsafe { msg_send![&*controllers, count] };
        for index in 0..count.min(MAX_PADS) {
            // SAFETY: objectAtIndex: with index < count cannot raise.
            let controller: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*controllers, objectAtIndex: index] };
            let Some(controller) = controller else {
                continue;
            };
            // The framework's product category, borrowed while the string is
            // alive: it is what `recognize` matches to name the family the
            // prompt look follows. A framework without the property (or a nil
            // category) reports the empty category, which recognizes as a
            // generic extended pad. `category` keeps the NSString retained for
            // as long as the borrowed `Cow` is used, so an unchanged identity
            // costs no allocation.
            let category: Option<Retained<AnyObject>> = {
                let responds = unsafe {
                    msg_send![&*controller, respondsToSelector: objc2::sel!(productCategory)]
                };
                if responds {
                    unsafe { msg_send![&*controller, productCategory] }
                } else {
                    None
                }
            };
            let product_category: std::borrow::Cow<'_, str> =
                category
                    .as_ref()
                    .map_or(std::borrow::Cow::Borrowed(""), |category| {
                        // SAFETY: -[NSString UTF8String] returns a
                        // NUL-terminated pointer owned by the string, which
                        // outlives this borrow.
                        let utf8: *const std::ffi::c_char =
                            unsafe { msg_send![&**category, UTF8String] };
                        if utf8.is_null() {
                            std::borrow::Cow::Borrowed("")
                        } else {
                            unsafe { std::ffi::CStr::from_ptr(utf8) }.to_string_lossy()
                        }
                    });
            // Prefer the framework's snapshot copy when offered, so element
            // reads below see one consistent moment.
            let captured: Option<Retained<AnyObject>> = sub!(&*controller, capture);
            let snapshot = captured.unwrap_or(controller);
            let owner: &AnyObject = &snapshot;
            let extended_pad: Option<Retained<AnyObject>> = sub!(owner, extendedGamepad);
            let extended = extended_pad.is_some();
            if let Some(pad) = extended_pad {
                let mut raw = RawPad {
                    left_stick: [
                        stick!(&*pad, leftThumbstick, xAxis),
                        stick!(&*pad, leftThumbstick, yAxis),
                    ],
                    right_stick: [
                        stick!(&*pad, rightThumbstick, xAxis),
                        stick!(&*pad, rightThumbstick, yAxis),
                    ],
                    left_trigger: val!(&*pad, leftTrigger),
                    right_trigger: val!(&*pad, rightTrigger),
                    ..RawPad::default()
                };
                macro_rules! bit {
                    ($sel:ident, $bit:expr) => {
                        if btn!(&*pad, $sel) {
                            raw.elements |= $bit;
                        }
                    };
                }
                bit!(buttonA, element::SOUTH);
                bit!(buttonB, element::EAST);
                bit!(buttonX, element::WEST);
                bit!(buttonY, element::NORTH);
                bit!(leftShoulder, element::LEFT_SHOULDER);
                bit!(rightShoulder, element::RIGHT_SHOULDER);
                bit!(leftThumbstickButton, element::LEFT_STICK);
                bit!(rightThumbstickButton, element::RIGHT_STICK);
                bit!(buttonMenu, element::MENU);
                bit!(buttonOptions, element::VIEW);
                bit!(buttonHome, element::HOME);
                let dpad_obj: Option<Retained<AnyObject>> = sub!(&*pad, dpad);
                if let Some(dpad) = dpad_obj {
                    if btn!(&*dpad, up) {
                        raw.elements |= element::DPAD_UP;
                    }
                    if btn!(&*dpad, down) {
                        raw.elements |= element::DPAD_DOWN;
                    }
                    if btn!(&*dpad, left) {
                        raw.elements |= element::DPAD_LEFT;
                    }
                    if btn!(&*dpad, right) {
                        raw.elements |= element::DPAD_RIGHT;
                    }
                }
                let has_paddles = has!(&*pad, paddleButton1) || has!(&*pad, paddleButton2);
                let has_share = has!(&*pad, buttonShare);
                raw.family = Some(family_cache.family(
                    index,
                    &product_category,
                    true,
                    has_paddles,
                    has_share,
                ));
                pads.push(raw);
            } else if let Some(pad) = {
                let micro: Option<Retained<AnyObject>> = sub!(owner, microGamepad);
                micro
            } {
                let mut raw = RawPad::default();
                if btn!(&*pad, buttonA) {
                    raw.elements |= element::SOUTH;
                }
                if btn!(&*pad, buttonX) {
                    raw.elements |= element::WEST;
                }
                if btn!(&*pad, buttonMenu) {
                    raw.elements |= element::MENU;
                }
                raw.family =
                    Some(family_cache.family(index, &product_category, false, false, false));
                let dpad_obj: Option<Retained<AnyObject>> = sub!(&*pad, dpad);
                if let Some(dpad) = dpad_obj {
                    if btn!(&*dpad, up) {
                        raw.elements |= element::DPAD_UP;
                    }
                    if btn!(&*dpad, down) {
                        raw.elements |= element::DPAD_DOWN;
                    }
                    if btn!(&*dpad, left) {
                        raw.elements |= element::DPAD_LEFT;
                    }
                    if btn!(&*dpad, right) {
                        raw.elements |= element::DPAD_RIGHT;
                    }
                }
                pads.push(raw);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        ControllerIdentity, ControllerMode, FamilyCache, KeyEdge, KeyScheduleEntry, MenuGate,
        MenuGateEvent, PublishedSlots, RawPad, ScheduledKeys, SharedState, TapRetention,
        advance_poll_deadline, auto_fallback_keyboard_state, auto_slot_snapshot, cached_family,
        key_edges, key_edges_into, mode_from_env_value, off_mode_scripted_snapshot,
        parse_key_schedule, parse_menu_gate_buttons, pressed_keys_to_xinput, raw_to_xinput,
        scripted_input_requested_from_values, synth_buttons_for_tick, synth_pulse_buttons,
        synth_pulse_started,
    };
    use xenora_input::controller::element;
    use xenora_loader::services::XInputControllerState;

    #[test]
    fn mode_parses_documented_values_and_the_gamepad_alias() {
        assert_eq!(ControllerMode::parse("").unwrap(), ControllerMode::Off);
        assert_eq!(ControllerMode::parse(" off ").unwrap(), ControllerMode::Off);
        assert_eq!(ControllerMode::parse("auto").unwrap(), ControllerMode::Auto);
        assert_eq!(
            ControllerMode::parse("gamepad").unwrap(),
            ControllerMode::Auto
        );
        assert_eq!(
            ControllerMode::parse("keyboard").unwrap(),
            ControllerMode::Keyboard
        );
        assert_eq!(ControllerMode::Auto.name(), "auto");
        assert!(ControllerMode::parse("bogus").is_err());
        assert!(ControllerMode::parse("AUTO").is_err());
        assert!(!ControllerMode::Off.requested());
        assert!(ControllerMode::Auto.requested());
        assert!(ControllerMode::Keyboard.requested());
    }

    #[test]
    fn env_value_defaults_off_and_rejects_unknown_values() {
        assert_eq!(mode_from_env_value(None).unwrap(), ControllerMode::Off);
        assert_eq!(
            mode_from_env_value(Some("auto")).unwrap(),
            ControllerMode::Auto
        );
        assert_eq!(
            mode_from_env_value(Some("gamepad")).unwrap(),
            ControllerMode::Auto
        );
        assert_eq!(
            mode_from_env_value(Some("off")).unwrap(),
            ControllerMode::Off
        );
        assert!(mode_from_env_value(Some("bogus")).is_err());
    }

    #[test]
    fn scripted_env_values_request_poll_even_when_mode_is_off() {
        use std::ffi::OsStr;
        // Nothing set: plain Off starts no thread, as before.
        assert!(!scripted_input_requested_from_values(None, None, None));
        assert!(!ControllerMode::Off.poll_requested(false));
        // Any scripted env var requests the poll thread even in Off
        // (headless/unattended runs), for each source alone.
        assert!(
            scripted_input_requested_from_values(Some("1:Enter"), None, None),
            "XENORA_KEYS"
        );
        assert!(
            scripted_input_requested_from_values(None, Some(OsStr::new("keys.txt")), None),
            "XENORA_KEYS_FILE (even before the file exists)"
        );
        assert!(
            scripted_input_requested_from_values(None, None, Some(OsStr::new("1"))),
            "XENORA_SYNTH_START_PRESS=1"
        );
        assert!(ControllerMode::Off.poll_requested(true));
        // Blank/unusable values request nothing.
        assert!(!scripted_input_requested_from_values(Some(""), None, None));
        assert!(!scripted_input_requested_from_values(
            Some("  "),
            None,
            None
        ));
        assert!(!scripted_input_requested_from_values(
            None,
            Some(OsStr::new("")),
            None
        ));
        assert!(!scripted_input_requested_from_values(
            None,
            None,
            Some(OsStr::new("0"))
        ));
        assert!(!scripted_input_requested_from_values(
            None,
            None,
            Some(OsStr::new(""))
        ));
        // A requested physical mode polls regardless of script envs.
        assert!(ControllerMode::Auto.poll_requested(false));
        assert!(ControllerMode::Keyboard.poll_requested(false));
    }

    #[test]
    fn off_mode_scripted_snapshot_publishes_scheduled_press_until_read_acked() {
        use xenora_input::buttons;
        // One scheduled A press in its default 120 ms hold window,
        // anchored at controller start like the poll loop anchors it.
        let keys = ScheduledKeys::new(Some("0:A"), None, 0);
        assert!(keys.is_configured());
        let mut retention = TapRetention::default();
        // Tick 0 (rising edge, ordinal not yet captured): A publishes.
        let at_down = off_mode_scripted_snapshot(&mut retention, keys.buttons_at(0), 0, 0, 0);
        assert_eq!(at_down.buttons, buttons::A);
        assert_eq!(
            at_down,
            XInputControllerState {
                buttons: buttons::A,
                ..XInputControllerState::default()
            }
        );
        // Tick 8: the down publication is current (ordinal 1) and
        // still inside the scheduled window.
        let still_down = off_mode_scripted_snapshot(&mut retention, keys.buttons_at(8), 8, 1, 0);
        assert_eq!(still_down.buttons, buttons::A);
        // The 120 ms window has ended (buttons_at is 0 again) but
        // the guest has not read the press yet: the scripted latch
        // keeps it published down, like auto/keyboard modes.
        assert_eq!(keys.buttons_at(192), 0);
        let latched = off_mode_scripted_snapshot(&mut retention, keys.buttons_at(192), 192, 1, 0);
        assert_eq!(latched.buttons, buttons::A);
        // Once the guest read-acks ordinal 1, the press releases.
        let released = off_mode_scripted_snapshot(&mut retention, keys.buttons_at(200), 200, 1, 1);
        assert_eq!(released.buttons, 0);
        assert_eq!(released, XInputControllerState::default());
    }

    #[test]
    fn raw_pad_maps_positional_buttons_to_the_xinput_layout() {
        use xenora_input::buttons;
        let raw = RawPad {
            elements: element::SOUTH
                | element::NORTH
                | element::DPAD_LEFT
                | element::MENU
                | element::LEFT_STICK
                | element::RIGHT_SHOULDER
                | element::HOME,
            left_stick: [-1.0, 0.5],
            right_stick: [0.25, f64::NAN],
            left_trigger: 1.0,
            right_trigger: 0.5,
            ..RawPad::default()
        };
        let mapped = raw_to_xinput(&raw);
        assert_eq!(
            mapped.buttons,
            buttons::A
                | buttons::Y
                | buttons::DPAD_LEFT
                | buttons::START
                | buttons::LEFT_THUMB
                | buttons::RIGHT_SHOULDER
                | buttons::GUIDE
        );
        assert_eq!(mapped.left_x, -32768);
        assert_eq!(mapped.left_y, 16384);
        assert_eq!(mapped.right_x, 8192);
        assert_eq!(mapped.right_y, 0);
        assert_eq!(mapped.left_trigger, 255);
        assert_eq!(mapped.right_trigger, 128);
    }

    #[test]
    fn raw_pad_clamps_out_of_range_readings() {
        let raw = RawPad {
            left_stick: [2.0, -2.0],
            left_trigger: 3.0,
            right_trigger: -1.0,
            ..RawPad::default()
        };
        let mapped = raw_to_xinput(&raw);
        assert_eq!(mapped.left_x, 32767);
        assert_eq!(mapped.left_y, -32768);
        assert_eq!(mapped.left_trigger, 255);
        assert_eq!(mapped.right_trigger, 0);
        assert_eq!(mapped.buttons, 0);
    }

    #[test]
    fn key_edges_report_only_transitions() {
        let first = RawPad {
            elements: element::SOUTH | element::DPAD_UP,
            ..RawPad::default()
        };
        assert_eq!(
            key_edges(None, &first),
            vec![
                KeyEdge {
                    keycode: 36,
                    down: true
                },
                KeyEdge {
                    keycode: 126,
                    down: true
                },
            ]
        );
        let second = RawPad {
            elements: element::SOUTH | element::WEST,
            ..RawPad::default()
        };
        assert_eq!(
            key_edges(Some(&first), &second),
            vec![
                KeyEdge {
                    keycode: 49,
                    down: true
                },
                KeyEdge {
                    keycode: 126,
                    down: false
                },
            ]
        );
        assert!(key_edges(Some(&second), &second).is_empty());
    }

    #[test]
    fn shared_state_queues_and_drains_key_edges() {
        let shared = SharedState::new();
        assert_eq!(shared.pad_count(), 0);
        shared.store_pads(vec![RawPad::default(), RawPad::default()]);
        assert_eq!(shared.pad_count(), 2);
        shared.push_key_edges([KeyEdge {
            keycode: 36,
            down: true,
        }]);
        assert_eq!(
            shared.take_key_edges(),
            vec![KeyEdge {
                keycode: 36,
                down: true
            }]
        );
        assert!(shared.take_key_edges().is_empty());
    }

    #[test]
    fn pressed_keys_map_common_keys_to_guest_xinput() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;

        // Menu advancement: Enter (and Space) press A, Esc presses
        // Start, and Tab presses Back (the `xenora-input` defaults).
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::RETURN]).buttons,
            buttons::A
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::SPACE]).buttons,
            buttons::A
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::ESCAPE]).buttons,
            buttons::START
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::TAB]).buttons,
            buttons::LEFT_SHOULDER
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::ANSI_M]).buttons,
            buttons::BACK
        );

        // Arrow keys press the D-pad bits.
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::UP_ARROW, keycode::LEFT_ARROW]).buttons,
            buttons::DPAD_UP | buttons::DPAD_LEFT
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::DOWN_ARROW, keycode::RIGHT_ARROW]).buttons,
            buttons::DPAD_DOWN | buttons::DPAD_RIGHT
        );

        // WASD drives the left stick at full deflection; a diagonal is
        // normalized to unit length and opposites cancel.
        let up = pressed_keys_to_xinput(&[keycode::ANSI_W]);
        assert_eq!((up.left_x, up.left_y), (0, 32767));
        let left = pressed_keys_to_xinput(&[keycode::ANSI_A]);
        assert_eq!((left.left_x, left.left_y), (-32768, 0));
        let diagonal = pressed_keys_to_xinput(&[keycode::ANSI_W, keycode::ANSI_D]);
        assert_eq!((diagonal.left_x, diagonal.left_y), (23170, 23170));
        let cancelled = pressed_keys_to_xinput(&[keycode::ANSI_W, keycode::ANSI_S]);
        assert_eq!((cancelled.left_x, cancelled.left_y), (0, 0));

        // The PC profile's button table: B is jump (X), F and E enter a
        // vehicle (Y), Tab is the weapon wheel (LB), Q is cover (RB), M
        // is the view (Back), X and Caps Lock press both sticks (focus),
        // the Shift keys crouch (L3), N looks behind (R3), Z aims (LT),
        // Y is d-pad right, H is headlights (X) and V pushes the sticks
        // towards each other (spin). C is unbound in this profile.
        let rest = pressed_keys_to_xinput(&[
            keycode::ESCAPE,
            keycode::DELETE,
            keycode::ANSI_X,
            keycode::ANSI_Y,
            keycode::ANSI_Q,
            keycode::ANSI_E,
            keycode::ANSI_V,
            keycode::SHIFT,
            keycode::RIGHT_SHIFT,
            keycode::ANSI_F,
            keycode::ANSI_H,
            keycode::ANSI_Z,
            keycode::ANSI_C,
            keycode::TAB,
            keycode::ANSI_M,
        ]);
        assert_eq!(
            rest.buttons,
            buttons::START
                | buttons::B
                | buttons::Y
                | buttons::RIGHT_SHOULDER
                | buttons::LEFT_THUMB
                | buttons::RIGHT_THUMB
                | buttons::DPAD_RIGHT
                | buttons::X
                | buttons::LEFT_SHOULDER
                | buttons::BACK
        );
        assert_eq!((rest.left_trigger, rest.right_trigger), (255, 0));
        // V is the only stick key held here: left fully right, right
        // fully left. Guide is never bound.
        assert_eq!((rest.left_x, rest.right_x), (32767, -32768));
        assert_eq!(rest.buttons & buttons::GUIDE, 0);

        // IJKL drives the right stick.
        let right_up = pressed_keys_to_xinput(&[keycode::ANSI_I]);
        assert_eq!((right_up.right_x, right_up.right_y), (0, 32767));

        // Unbound keys (keycode 0x2A is backslash) and repeats change
        // nothing.
        assert_eq!(
            pressed_keys_to_xinput(&[0x2A, 0x2A]),
            pressed_keys_to_xinput(&[])
        );
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::RETURN, keycode::RETURN]),
            pressed_keys_to_xinput(&[keycode::RETURN])
        );
    }

    #[test]
    fn shared_state_records_physical_keys_for_the_guest_pad() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;

        let shared = SharedState::new();
        assert_eq!(shared.pressed_keys(), Vec::<u16>::new());
        assert_eq!(shared.keyboard_xinput_state(), pressed_keys_to_xinput(&[]));

        shared.record_key(keycode::RETURN, true);
        shared.record_key(keycode::SPACE, true);
        // A repeat key-down is a no-op, and key-up releases only its
        // key. The extra held key is 0x2A (backslash), which is
        // unbound, so the guest snapshot stays A-only while it is held.
        shared.record_key(keycode::RETURN, true);
        shared.record_key(0x2A, true);
        assert_eq!(
            shared.pressed_keys(),
            vec![keycode::RETURN, 0x2A, keycode::SPACE]
        );
        assert_eq!(shared.keyboard_xinput_state().buttons, buttons::A);

        shared.record_key(keycode::RETURN, false);
        shared.record_key(keycode::SPACE, false);
        assert_eq!(shared.pressed_keys(), vec![0x2A]);
        assert_eq!(shared.keyboard_xinput_state().buttons, 0);
    }

    #[test]
    fn latched_keys_publish_a_tap_released_before_any_poll_once() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;

        let shared = SharedState::new();
        // Down+up entirely between polls: the held snapshot sees
        // nothing, but the latched snapshot publishes A exactly once.
        shared.record_key(keycode::RETURN, true);
        shared.record_key(keycode::RETURN, false);
        assert_eq!(shared.pressed_keys(), Vec::<u16>::new());
        assert_eq!(shared.keyboard_xinput_state_latched().buttons, buttons::A);
        assert_eq!(shared.keyboard_xinput_state_latched().buttons, 0);

        // Latched keys union with still-held keys, sorted, and the
        // latch clears after consumption (the held key persists).
        shared.record_key(keycode::SPACE, true);
        shared.record_key(keycode::RETURN, true);
        shared.record_key(keycode::RETURN, false);
        assert_eq!(
            shared.pressed_keys_latched(),
            vec![keycode::RETURN, keycode::SPACE]
        );
        assert_eq!(shared.pressed_keys_latched(), vec![keycode::SPACE]);
    }

    #[test]
    fn auto_without_pad_forwards_the_full_latched_keyboard_snapshot() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;

        // Pad-less `auto`: an Enter tap entirely between polls reaches
        // slot 0 as A exactly once (the scheduled-key parity path).
        // The fallback now forwards the full latched snapshot, not
        // just the A/Y bits (R4).
        let shared = SharedState::new();
        shared.record_key(keycode::RETURN, true);
        shared.record_key(keycode::RETURN, false);
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0.buttons,
            buttons::A
        );
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );

        // A held Enter keeps publishing through the held set, and the
        // held W reaches slot 0 as left-stick deflection (full state),
        // not as an A press of its own.
        shared.record_key(keycode::KP_ENTER, true);
        shared.record_key(keycode::ANSI_W, true);
        let held = auto_fallback_keyboard_state(&shared, false).0;
        assert_eq!(held.buttons, buttons::A);
        assert_eq!((held.left_x, held.left_y), (0, 32767));
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0.buttons,
            buttons::A
        );
        shared.record_key(keycode::KP_ENTER, false);
        shared.record_key(keycode::ANSI_W, false);
        // Latch already consumed above and nothing held: no stale A.
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );

        // Pad present: the latch is drained and discarded (neutral
        // snapshot), so the tap cannot fire later when the pad unplugs.
        shared.record_key(keycode::SPACE, true);
        shared.record_key(keycode::SPACE, false);
        assert_eq!(
            auto_fallback_keyboard_state(&shared, true).0,
            XInputControllerState::default()
        );
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );

        // Pad-less `auto`: the physical F key (enter vehicle in the PC
        // profile) reaches slot 0 as Y, tap once and held every tick.
        shared.record_key(keycode::ANSI_F, true);
        shared.record_key(keycode::ANSI_F, false);
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0.buttons,
            buttons::Y
        );
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );
        shared.record_key(keycode::ANSI_F, true);
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0.buttons,
            buttons::Y
        );
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0.buttons,
            buttons::Y
        );
        shared.record_key(keycode::ANSI_F, false);
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );

        // The rest of the mapped buttons also reach a pad-less guest:
        // arrows = D-pad, Esc = Start, Tab = weapon wheel (LB),
        // Delete = B, X and Caps Lock = focus (both sticks), Q = cover
        // (RB), Z = full left trigger.
        for key in [
            keycode::UP_ARROW,
            keycode::ESCAPE,
            keycode::TAB,
            keycode::DELETE,
            keycode::ANSI_X,
            keycode::ANSI_Q,
            keycode::ANSI_Z,
        ] {
            shared.record_key(key, true);
        }
        let rest = auto_fallback_keyboard_state(&shared, false).0;
        assert_eq!(
            rest.buttons,
            buttons::DPAD_UP
                | buttons::START
                | buttons::LEFT_SHOULDER
                | buttons::B
                | buttons::LEFT_THUMB
                | buttons::RIGHT_THUMB
                | buttons::RIGHT_SHOULDER
        );
        assert_eq!(rest.left_trigger, 255);
        for key in [
            keycode::UP_ARROW,
            keycode::ESCAPE,
            keycode::TAB,
            keycode::DELETE,
            keycode::ANSI_X,
            keycode::ANSI_Q,
            keycode::ANSI_Z,
        ] {
            shared.record_key(key, false);
        }
        assert_eq!(
            auto_fallback_keyboard_state(&shared, false).0,
            XInputControllerState::default()
        );
    }

    #[test]
    fn keypad_enter_presses_a_in_the_guest_snapshot() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;
        assert_eq!(
            pressed_keys_to_xinput(&[keycode::KP_ENTER]).buttons,
            buttons::A
        );
    }

    #[test]
    fn tap_retention_keeps_a_short_tap_published_down_for_the_hold_window() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        assert_eq!(retention.apply(buttons::A, 0), buttons::A);
        assert_eq!(retention.apply(buttons::A, 8), buttons::A);
        // Released after 100 ms of observed down time: a tap, so the
        // guest-facing button stays down until 3 s after the last
        // physical down sample (at 8 ms), not the release sample.
        assert_eq!(retention.apply(0, 100), buttons::A);
        assert_eq!(retention.apply(0, 500), buttons::A);
        assert_eq!(retention.apply(0, 3_007), buttons::A);
        assert_eq!(retention.apply(0, 3_008), 0);
        assert_eq!(retention.apply(0, 4_000), 0);
    }

    #[test]
    fn tap_retention_does_not_hold_a_long_press_or_the_boundary_duration() {
        use xenora_input::buttons;
        let mut long = TapRetention::default();
        assert_eq!(long.apply(buttons::A, 0), buttons::A);
        assert_eq!(long.apply(buttons::A, 144), buttons::A);
        assert_eq!(long.apply(0, 152), 0);
        assert_eq!(long.apply(0, 200), 0);

        // Exactly 150 ms of observed down time is not under the tap bound.
        let mut boundary = TapRetention::default();
        assert_eq!(boundary.apply(buttons::A, 0), buttons::A);
        assert_eq!(boundary.apply(0, 150), 0);

        // 149 ms is still a tap.
        let mut just_tap = TapRetention::default();
        assert_eq!(just_tap.apply(buttons::A, 0), buttons::A);
        assert_eq!(just_tap.apply(0, 149), buttons::A);
    }

    #[test]
    fn tap_retention_lifts_before_a_repress_inside_the_hold_window() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        assert_eq!(retention.apply(buttons::A, 0), buttons::A);
        // Tap release: guest-facing A stays down.
        assert_eq!(retention.apply(0, 100), buttons::A);
        // Re-press inside the window: one 200 ms lift (up) first.
        assert_eq!(retention.apply(buttons::A, 200), 0);
        assert_eq!(retention.apply(buttons::A, 208), 0);
        assert_eq!(retention.apply(buttons::A, 240), 0);
        assert_eq!(retention.apply(buttons::A, 399), 0);
        assert_eq!(retention.apply(buttons::A, 400), buttons::A);
        assert_eq!(retention.apply(buttons::A, 408), buttons::A);
        // The re-press itself lasted 408 ms observed, so its release
        // is not held.
        assert_eq!(retention.apply(0, 608), 0);
    }

    #[test]
    fn tap_retention_release_during_lift_stays_up_until_lift_completes() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        // First tap, retained after release.
        assert_eq!(retention.apply(buttons::A, 0), buttons::A);
        assert_eq!(retention.apply(0, 100), buttons::A);
        // Re-press inside the hold window starts the 200 ms lift.
        assert_eq!(retention.apply(buttons::A, 200), 0);
        // Released again during the lift: stays published up (the old
        // behaviour republished the retained down immediately here).
        assert_eq!(retention.apply(0, 208), 0);
        assert_eq!(retention.apply(0, 240), 0);
        assert_eq!(retention.apply(0, 399), 0);
        // At lift completion the pending tap retention publishes down:
        // the guest sampled up for >= 200 ms, then this down edge.
        assert_eq!(retention.apply(0, 400), buttons::A);
        // Retained until 3 s after the last physical down sample (200 ms).
        assert_eq!(retention.apply(0, 3_199), buttons::A);
        assert_eq!(retention.apply(0, 3_200), 0);
        // A fresh press after expiry publishes down with no new lift.
        assert_eq!(retention.apply(buttons::A, 3_300), buttons::A);
    }

    #[test]
    fn scheduled_input_orred_before_retention_also_stays_up_during_lift() {
        use xenora_input::buttons;
        // The poll loop ORs scheduled/synthetic buttons into the
        // physical snapshot before `retained_snapshot` (auto pad branch
        // and keyboard mode), so a scheduled-only A during a lift is
        // just a physical down sample to the retention state machine.
        let mut retention = TapRetention::default();
        assert_eq!(retention.apply(buttons::A, 0), buttons::A);
        assert_eq!(retention.apply(0, 100), buttons::A);
        assert_eq!(retention.apply(buttons::A, 200), 0, "re-press lifts");
        // Physical word 0, scheduled A OR-ed in before retention:
        let scheduled_only = 0u16 | buttons::A;
        assert_eq!(retention.apply(scheduled_only, 208), 0);
        assert_eq!(retention.apply(scheduled_only, 240), 0);
        assert_eq!(retention.apply(scheduled_only, 399), 0);
        assert_eq!(retention.apply(scheduled_only, 400), buttons::A);
    }

    #[test]
    fn tap_retention_is_independent_per_button() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        assert_eq!(
            retention.apply(buttons::A | buttons::B, 0),
            buttons::A | buttons::B
        );
        assert_eq!(retention.apply(buttons::B, 100), buttons::A | buttons::B);
        // B's full press reached 200 ms, so B lifts; A (a 100 ms tap)
        // is still inside its hold window.
        assert_eq!(retention.apply(0, 200), buttons::A);
    }

    #[test]
    fn auto_slot_zero_falls_back_to_neutral_but_other_slots_disconnect() {
        let pad = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert_eq!(
            auto_slot_snapshot(0, None),
            Some(XInputControllerState::default())
        );
        assert_eq!(auto_slot_snapshot(0, Some(pad)), Some(pad));
        // With a pad present, other slots publish their real snapshot
        // too — never a synthetic neutral stand-in beside real pads.
        assert_eq!(auto_slot_snapshot(1, Some(pad)), Some(pad));
        assert_eq!(auto_slot_snapshot(1, None), None);
        assert_eq!(auto_slot_snapshot(3, None), None);
    }

    #[test]
    fn auto_slot0_publication_never_gaps_across_standin_pad_transitions() {
        // Adoption-order contract for the merged slot-0 device: every
        // tick publishes `Some` for slot 0, so stand-in -> pad ->
        // stand-in -> pad is a continuous connected publication. The
        // loader keys the guest device by slot, so the source swap is
        // invisible as a disconnect; a single `None` here would make
        // the guest's latched slot-0 device report disconnected.
        let pad = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        let neutral = XInputControllerState::default();
        let ticks = [
            auto_slot_snapshot(0, None),      // stand-in first
            auto_slot_snapshot(0, Some(pad)), // pad merges in
            auto_slot_snapshot(0, None),      // pad leaves: stand-in again
            auto_slot_snapshot(0, Some(pad)), // pad reconnects
        ];
        assert_eq!(
            ticks,
            [Some(neutral), Some(pad), Some(neutral), Some(pad)],
            "slot 0 stays continuously published across every source swap"
        );
    }

    #[test]
    fn synth_pulses_alternate_a_only_and_menu_only_never_a_chord() {
        use xenora_input::buttons;
        assert_eq!(synth_pulse_buttons(0), buttons::A);
        assert_eq!(synth_pulse_buttons(23), buttons::A);
        assert_eq!(synth_pulse_buttons(24), 0);
        assert_eq!(synth_pulse_buttons(300), buttons::START);
        assert_eq!(synth_pulse_buttons(323), buttons::START);
        assert_eq!(synth_pulse_buttons(324), 0);
        assert_eq!(synth_pulse_buttons(600), buttons::A);
        assert_eq!(synth_pulse_buttons(623), buttons::A);
        assert_eq!(synth_pulse_buttons(624), 0);
        assert_eq!(synth_pulse_buttons(1_200), buttons::A);
        for tick in 0..1_200u64 {
            assert_ne!(synth_pulse_buttons(tick), buttons::A | buttons::START);
        }
        assert_eq!(synth_pulse_started(0), Some("A"));
        assert_eq!(synth_pulse_started(300), Some("Start"));
        assert_eq!(synth_pulse_started(600), Some("A"));
        assert_eq!(synth_pulse_started(1), None);
    }

    #[test]
    fn key_schedule_parses_tolerantly_and_defaults_the_hold() {
        use xenora_input::buttons;
        // Bad entries (no colon, unknown key, bad/negative times) skip
        // only themselves; separators may be commas, semicolons or
        // newlines; a missing hold defaults to 120 ms (R3: under the
        // 150 ms tap bound, so tap retention extends the press).
        let entries = parse_key_schedule(
            "2:Enter, 5:Space:0.5; bogus, 3:UpArrow\n4:Nope, x:Enter, -1:Enter, \
             6:Escape:1, 7:Tab, 8:Backspace, 9:A, 10:Left, 11:Down:0",
        );
        assert_eq!(
            entries,
            vec![
                KeyScheduleEntry {
                    at_ms: 2_000,
                    hold_ms: 120,
                    buttons: buttons::A
                },
                KeyScheduleEntry {
                    at_ms: 5_000,
                    hold_ms: 500,
                    buttons: buttons::A
                },
                KeyScheduleEntry {
                    at_ms: 3_000,
                    hold_ms: 120,
                    buttons: buttons::DPAD_UP
                },
                KeyScheduleEntry {
                    at_ms: 6_000,
                    hold_ms: 1_000,
                    buttons: buttons::START
                },
                KeyScheduleEntry {
                    at_ms: 7_000,
                    hold_ms: 120,
                    buttons: buttons::BACK
                },
                KeyScheduleEntry {
                    at_ms: 8_000,
                    hold_ms: 120,
                    buttons: buttons::B
                },
                KeyScheduleEntry {
                    at_ms: 9_000,
                    hold_ms: 120,
                    buttons: buttons::A
                },
                KeyScheduleEntry {
                    at_ms: 10_000,
                    hold_ms: 120,
                    buttons: buttons::DPAD_LEFT
                },
                // A zero hold parses literally (an empty window).
                KeyScheduleEntry {
                    at_ms: 11_000,
                    hold_ms: 0,
                    buttons: buttons::DPAD_DOWN
                },
            ]
        );
        // Fractional seconds and ms/s suffixes.
        assert_eq!(
            parse_key_schedule("0.5:enter:250ms, 2s:Right"),
            vec![
                KeyScheduleEntry {
                    at_ms: 500,
                    hold_ms: 250,
                    buttons: buttons::A
                },
                KeyScheduleEntry {
                    at_ms: 2_000,
                    hold_ms: 120,
                    buttons: buttons::DPAD_RIGHT
                },
            ]
        );
        assert!(parse_key_schedule("").is_empty());
        assert!(parse_key_schedule(",,,\n").is_empty());
    }

    #[test]
    fn key_schedule_repeat_ranges_expand() {
        use xenora_input::buttons;
        // The reference port's boot schedule, in one entry: Enter every
        // two seconds from 4 s to 80 s, both ends inclusive.
        let entries = parse_key_schedule("4-80/2:Enter");
        assert_eq!(entries.len(), 39);
        assert_eq!(entries.first().map(|e| e.at_ms), Some(4_000));
        assert_eq!(entries.last().map(|e| e.at_ms), Some(80_000));
        assert!(
            entries
                .iter()
                .all(|e| e.hold_ms == 120 && e.buttons == buttons::A)
        );
        // A range without a step repeats every second, carries the
        // entry's hold, and accepts the s/ms suffixes.
        assert_eq!(
            parse_key_schedule("0-2:Up:0.5"),
            vec![
                KeyScheduleEntry {
                    at_ms: 0,
                    hold_ms: 500,
                    buttons: buttons::DPAD_UP
                },
                KeyScheduleEntry {
                    at_ms: 1_000,
                    hold_ms: 500,
                    buttons: buttons::DPAD_UP
                },
                KeyScheduleEntry {
                    at_ms: 2_000,
                    hold_ms: 500,
                    buttons: buttons::DPAD_UP
                },
            ]
        );
        assert_eq!(parse_key_schedule("0.5s-1.5s/500ms:Enter").len(), 3);
        // A field that parses as one time stays one press (`1e-3` is
        // 1 ms, not a range from 1 to 3).
        assert_eq!(parse_key_schedule("1e-3:Enter").len(), 1);
        // Malformed ranges skip only themselves: reversed, zero step,
        // bad end, and one that would expand past the bound.
        assert!(parse_key_schedule("8-4/2:Enter").is_empty());
        assert!(parse_key_schedule("4-8/0:Enter").is_empty());
        assert!(parse_key_schedule("4-x/2:Enter").is_empty());
        assert!(parse_key_schedule("0-1000000/0.001:Enter").is_empty());
    }

    #[test]
    fn scheduled_keys_publish_only_inside_their_hold_window() {
        use xenora_input::buttons;
        // Anchored at 1_000 ms (a simulated controller start/reload).
        let keys = ScheduledKeys::new(Some("1:Enter:0.5, 2:Up"), None, 1_000);
        assert!(keys.is_configured());
        assert_eq!(keys.press_count(), 2);
        assert_eq!(keys.buttons_at(1_999), 0);
        assert_eq!(keys.buttons_at(2_000), buttons::A);
        assert_eq!(keys.buttons_at(2_499), buttons::A);
        // `[start, end)`: the release tick is already up.
        assert_eq!(keys.buttons_at(2_500), 0);
        assert_eq!(keys.buttons_at(3_000), buttons::DPAD_UP);
        assert_eq!(keys.buttons_at(3_119), buttons::DPAD_UP);
        assert_eq!(keys.buttons_at(3_120), 0);

        // Overlapping windows OR together.
        let keys = ScheduledKeys::new(Some("0:Enter:1, 0:UpArrow:1"), None, 0);
        assert_eq!(keys.buttons_at(0), buttons::A | buttons::DPAD_UP);
        assert_eq!(keys.buttons_at(999), buttons::A | buttons::DPAD_UP);
        assert_eq!(keys.buttons_at(1_000), 0);

        // Default OFF: no env, no file — never configured, never held.
        let keys = ScheduledKeys::new(None, None, 0);
        assert!(!keys.is_configured());
        assert_eq!(keys.buttons_at(0), 0);
    }

    #[test]
    fn scheduled_keys_file_reload_restarts_the_timeline_after_the_stat_interval() {
        use xenora_input::buttons;
        let path = std::env::temp_dir().join(format!(
            "xenora-keys-schedule-test-{}-{}.txt",
            std::process::id(),
            "reload"
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "0:Enter:10\n").unwrap();
        let mut keys = ScheduledKeys::new(None, Some(path.clone()), 0);
        assert!(keys.is_configured());
        assert_eq!(keys.buttons_at(0), buttons::A);

        // Atomic-style publish: new contents (different length, so the
        // stamp differs even within one mtime tick). A refresh inside
        // the 100 ms stat interval must not pick it up yet.
        std::fs::write(&path, "0:UpArrow:10\n# v2\n").unwrap();
        assert!(!keys.refresh(50));
        assert_eq!(keys.buttons_at(50), buttons::A);

        // The first stat at/after 100 ms reloads it and restarts the
        // file timeline from the reload instant (100 ms).
        assert!(keys.refresh(100));
        assert_eq!(keys.buttons_at(100), buttons::DPAD_UP);
        assert_eq!(keys.buttons_at(200), buttons::DPAD_UP);
        // No further change: later stats keep the same schedule.
        assert!(!keys.refresh(500));
        assert_eq!(keys.buttons_at(500), buttons::DPAD_UP);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn key_schedule_y_names_map_to_the_y_button_bit_with_a_retention_eligible_default_hold() {
        use xenora_input::buttons;
        // The public XInput Y bit, pinned literally so a renumbering
        // of `buttons` cannot silently turn `Y` into another button.
        assert_eq!(buttons::Y, 0x8000);
        // Schedule names `Y`, `North` and `ButtonY` (any case) all name
        // the pad Y button directly -- not the A bit Enter produces.
        let entries = parse_key_schedule("10:Y, 20:y, 30:North, 40:ButtonY, 50:Y:0.2, 60:Y:200ms");
        assert_eq!(entries.len(), 6);
        for entry in &entries {
            assert_eq!(entry.buttons, buttons::Y);
        }
        // A missing hold defaults to 120 ms (R3): under the 150 ms
        // tap bound, so tap retention in the poll loop keeps the
        // press published for TAP_HOLD_MS after its last down sample
        // rather than only for the schedule window itself.
        assert_eq!(entries[0].hold_ms, 120);
        assert!(entries[0].hold_ms < 150);
        // Explicit 200 ms holds parse in both seconds and ms forms.
        assert_eq!(entries[4].hold_ms, 200);
        assert_eq!(entries[5].hold_ms, 200);
        // The physical-pad path agrees: the north face element alone
        // publishes exactly the Y bit and nothing else.
        let raw = RawPad {
            elements: element::NORTH,
            ..RawPad::default()
        };
        assert_eq!(raw_to_xinput(&raw).buttons, buttons::Y);
    }

    #[test]
    fn scheduled_y_press_publishes_only_the_y_bit_inside_its_hold_window() {
        use xenora_input::buttons;
        // Default hold (now 120 ms, R3): the schedule layer alone
        // publishes Y from the start tick through the last
        // millisecond before the 120 ms release tick; the poll
        // loop's tap retention (covered by the retention tests)
        // extends the guest-visible press beyond this window.
        let keys = ScheduledKeys::new(Some("1:Y"), None, 0);
        assert_eq!(keys.buttons_at(999), 0);
        assert_eq!(keys.buttons_at(1_000), buttons::Y);
        assert_eq!(keys.buttons_at(1_119), buttons::Y);
        assert_eq!(keys.buttons_at(1_120), 0);

        // Explicit 200 ms hold: still Y at start+199 ms, up at +200 ms.
        let keys = ScheduledKeys::new(Some("2:Y:0.2"), None, 0);
        assert_eq!(keys.buttons_at(1_999), 0);
        assert_eq!(keys.buttons_at(2_000), buttons::Y);
        assert_eq!(keys.buttons_at(2_199), buttons::Y);
        assert_eq!(keys.buttons_at(2_200), 0);

        // The account-picker shape that needs Y, not Enter-only: Y held
        // continuously from 10 s to 240 s (a 230 s hold), then Enter
        // (the A bit) in short pulses every 30 s. This locks the exact
        // prefix of the recommended `XENORA_KEYS` string.
        let keys = ScheduledKeys::new(Some("10:Y:230,250:Enter:0.25,280:Enter:0.25"), None, 0);
        assert_eq!(keys.buttons_at(9_999), 0);
        assert_eq!(keys.buttons_at(10_000), buttons::Y);
        assert_eq!(keys.buttons_at(239_999), buttons::Y);
        assert_eq!(keys.buttons_at(240_000), 0);
        assert_eq!(keys.buttons_at(250_000), buttons::A);
        assert_eq!(keys.buttons_at(250_249), buttons::A);
        assert_eq!(keys.buttons_at(250_250), 0);
        assert_eq!(keys.buttons_at(279_999), 0);
        assert_eq!(keys.buttons_at(280_000), buttons::A);
    }

    #[test]
    fn scheduled_default_hold_is_a_retention_eligible_tap() {
        use xenora_input::buttons;
        // R3: the default hold is a tap (< 150 ms), so through tap
        // retention a default scheduled press stays published down
        // for TAP_HOLD_MS (3 s) after its last down sample (112 ms
        // on the 8 ms grid), not merely for its 120 ms window.
        let entries = parse_key_schedule("0:Enter");
        assert_eq!(entries[0].hold_ms, 120);
        let mut retention = TapRetention::default();
        for tick in (0..120).step_by(8) {
            assert_eq!(retention.apply(buttons::A, tick), buttons::A);
        }
        assert_eq!(retention.apply(0, 120), buttons::A);
        assert_eq!(retention.apply(0, 3_111), buttons::A);
        assert_eq!(retention.apply(0, 3_112), 0);
    }

    #[test]
    fn key_schedule_names_shoulders_guide_and_thumb_clicks_but_skips_unrepresentable_names() {
        use xenora_input::buttons;
        // R5, representable part: shoulders, Guide and thumb-stick
        // clicks are button bits, named as in `xenora-input` profile
        // text (`left-shoulder`, `right-thumb`, `guide`) or by their
        // common abbreviations.
        let entries = parse_key_schedule(
            "1:LB,2:RightShoulder,3:Guide,4:Home,5:LeftThumb,6:R3,7:L3,\
             8:RightThumbStickClick,9:LT,10:LSDown,11:LeftStickUp,12:RightTrigger,13:LSD",
        );
        let buttons: Vec<u16> = entries.iter().map(|entry| entry.buttons).collect();
        assert_eq!(
            buttons,
            vec![
                buttons::LEFT_SHOULDER,
                buttons::RIGHT_SHOULDER,
                buttons::GUIDE,
                buttons::GUIDE,
                buttons::LEFT_THUMB,
                buttons::RIGHT_THUMB,
                buttons::LEFT_THUMB,
                buttons::RIGHT_THUMB,
            ]
        );
        // Entries 9-13 (triggers, stick directions) produced nothing:
        // they have no representation in the schedule's button word
        // and are skipped by the tolerant parser (documented on
        // `key_name_to_buttons`).
        assert_eq!(entries.len(), 8);
    }

    #[test]
    fn scripted_synth_pulse_stays_down_until_guest_read_acks_it() {
        use xenora_input::buttons;
        // A 192 ms synth pulse (24 ticks of 8 ms) is over the 150 ms
        // manual-tap bound, so manual retention alone would drop it
        // at release — exactly how it used to fall between
        // once-per-frame title reads. With scripted origin it stays
        // published down, past even the 3 s manual window, until
        // the read ack reaches the carrying publication (ordinal 1).
        let mut retention = TapRetention::default();
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 0, 0, 0),
            buttons::A
        );
        for tick in (8..192).step_by(8) {
            assert_eq!(
                retention.apply_with_latched(buttons::A, buttons::A, tick, 1, 0),
                buttons::A,
                "tick={tick}"
            );
        }
        // Nominal release at 192 ms, still unacked: latched down.
        assert_eq!(retention.apply_with_latched(0, 0, 192, 1, 0), buttons::A);
        assert_eq!(
            retention.apply_with_latched(0, 0, 4_000, 1, 0),
            buttons::A,
            "past the manual TAP_HOLD window, still waiting for the ack"
        );
        // The guest reads the carrying publication: next tick is up.
        assert_eq!(retention.apply_with_latched(0, 0, 4_008, 1, 1), 0);
        assert_eq!(retention.apply_with_latched(0, 0, 5_000, 2, 1), 0);
    }

    #[test]
    fn scripted_press_releases_at_release_when_already_read_acked() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 0, 0, 0),
            buttons::A
        );
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 8, 1, 0),
            buttons::A
        );
        // Guest reads the down publication during the nominal
        // window; the press still publishes down while nominally
        // down, but its release is an immediate up — no latch, and
        // (for a longer pulse) no blind tap window either.
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 184, 1, 1),
            buttons::A
        );
        assert_eq!(retention.apply_with_latched(0, 0, 192, 1, 1), 0);
        assert_eq!(retention.apply_with_latched(0, 0, 200, 2, 1), 0);
    }

    #[test]
    fn scripted_press_times_out_when_the_guest_never_reads() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 0, 0, 0),
            buttons::A
        );
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 8, 1, 0),
            buttons::A
        );
        assert_eq!(retention.apply_with_latched(0, 0, 16, 1, 0), buttons::A);
        // Last scripted-down sample was 8 ms; the latch deadline is
        // LATCHED_HOLD_MS (10 s) after it, never-read included.
        assert_eq!(retention.apply_with_latched(0, 0, 10_007, 1, 0), buttons::A);
        assert_eq!(retention.apply_with_latched(0, 0, 10_008, 1, 0), 0);
    }

    #[test]
    fn long_explicit_scheduled_hold_latches_until_acked_too() {
        use xenora_input::buttons;
        // An explicit 500 ms scheduled hold is scripted-origin at
        // any duration: after its window it stays down until the
        // ack, and the ack releases it promptly instead of leaving
        // the blind manual tap window to run out.
        let mut retention = TapRetention::default();
        for tick in (0..500).step_by(8) {
            let current = if tick == 0 { 0 } else { 1 };
            assert_eq!(
                retention.apply_with_latched(buttons::A, buttons::A, tick, current, 0),
                buttons::A,
                "tick={tick}"
            );
        }
        assert_eq!(retention.apply_with_latched(0, 0, 504, 1, 0), buttons::A);
        assert_eq!(retention.apply_with_latched(0, 0, 1_000, 1, 0), buttons::A);
        assert_eq!(retention.apply_with_latched(0, 0, 1_008, 1, 1), 0);
    }

    #[test]
    fn manual_long_press_with_no_scripted_origin_gains_no_latch() {
        use xenora_input::buttons;
        // The scripted API with an empty scripted word is the old
        // manual behaviour: a 192 ms press releases immediately
        // even while unacked.
        let mut retention = TapRetention::default();
        assert_eq!(
            retention.apply_with_latched(buttons::A, 0, 0, 0, 0),
            buttons::A
        );
        assert_eq!(
            retention.apply_with_latched(buttons::A, 0, 8, 1, 0),
            buttons::A
        );
        assert_eq!(retention.apply_with_latched(0, 0, 192, 1, 0), 0);
    }

    #[test]
    fn scripted_release_during_lift_retains_after_lift_until_acked() {
        use xenora_input::buttons;
        let mut retention = TapRetention::default();
        // Manual tap retained down (ordinal 1 carries it).
        assert_eq!(retention.apply(buttons::A, 0), buttons::A);
        assert_eq!(retention.apply(0, 100), buttons::A);
        // Scripted re-press inside the hold starts the 200 ms lift
        // (up publication ordinal 2) and lasts 192 ms, released
        // during the lift: scripted origin makes it
        // pending-retained even though it is over the tap bound.
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 200, 1, 0),
            0,
            "re-press lifts first"
        );
        assert_eq!(
            retention.apply_with_latched(buttons::A, buttons::A, 384, 2, 0),
            0
        );
        assert_eq!(retention.apply_with_latched(0, 0, 392, 2, 0), 0);
        assert_eq!(retention.apply_with_latched(0, 0, 399, 2, 0), 0);
        // Lift completes: the pending scripted press publishes down
        // (ordinal 3) and then latches until its ack.
        assert_eq!(retention.apply_with_latched(0, 0, 400, 2, 0), buttons::A);
        assert_eq!(
            retention.apply_with_latched(0, 0, 408, 3, 0),
            buttons::A,
            "captured ordinal 3, unacked"
        );
        assert_eq!(retention.apply_with_latched(0, 0, 1_000, 3, 0), buttons::A);
        assert_eq!(retention.apply_with_latched(0, 0, 1_008, 3, 3), 0);
    }

    #[test]
    fn synth_pulses_merge_unless_a_pad_button_is_active() {
        use xenora_input::buttons;
        // Idle pad (or no pad): pulses merge into slot 0.
        assert_eq!(synth_buttons_for_tick(true, 0, 0), buttons::A);
        assert_eq!(synth_buttons_for_tick(true, 0, 300), buttons::START);
        assert_eq!(synth_buttons_for_tick(true, 0, 24), 0);
        // Any active pad button suppresses the merge for that tick
        // only — presence alone no longer does.
        assert_eq!(synth_buttons_for_tick(true, buttons::A, 0), 0);
        assert_eq!(synth_buttons_for_tick(true, buttons::DPAD_UP, 300), 0);
        assert_eq!(synth_buttons_for_tick(true, buttons::START, 0), 0);
        // Disabled supercycle never merges.
        assert_eq!(synth_buttons_for_tick(false, 0, 0), 0);
        // Merged onto an idle pad snapshot, sticks/triggers are the
        // pad's and only the button word gains the pulse.
        let mut pad = XInputControllerState {
            left_x: 1234,
            left_trigger: 7,
            ..XInputControllerState::default()
        };
        pad.buttons |= synth_buttons_for_tick(true, pad.buttons, 0);
        assert_eq!(pad.buttons, buttons::A);
        assert_eq!((pad.left_x, pad.left_trigger), (1234, 7));
    }

    #[test]
    fn menu_gate_presses_only_after_30_consecutive_menu_frames() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        // No presented frame ever observed: timed fallback stays on.
        assert!(!gate.saw_presented_frame);
        assert_eq!(gate.update(None, 0, false), (0, MenuGateEvent::None));
        assert!(!gate.saw_presented_frame);
        // The never-presented default sample (index 0) is ignored.
        assert_eq!(
            gate.update(Some((0, 10)), 8, false),
            (0, MenuGateEvent::None)
        );
        assert!(!gate.saw_presented_frame);
        // 29 menu-shaped frames: still no press. Repeated polls of
        // the same frame_index must not double-count.
        for index in 1..30u64 {
            assert_eq!(
                gate.update(Some((index, 6)), index * 33, false),
                (0, MenuGateEvent::None),
                "frame {index}"
            );
            assert_eq!(
                gate.update(Some((index, 6)), index * 33 + 8, false),
                (0, MenuGateEvent::None),
                "same frame {index} polled again"
            );
        }
        assert!(gate.saw_presented_frame);
        // 30th consecutive frame at >=6 draws detects and presses now.
        let detected_at = 30 * 33;
        assert_eq!(
            gate.update(Some((30, 6)), detected_at, false),
            (buttons::A, MenuGateEvent::Detected)
        );
        // Held 200 ms, then up until the next 3 s grid point.
        assert_eq!(
            gate.update(None, detected_at + 199, false),
            (buttons::A, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 200, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 2_999, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 3_000, false),
            (buttons::A, MenuGateEvent::PressStarted)
        );
        assert_eq!(
            gate.update(None, detected_at + 3_199, false),
            (buttons::A, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 3_200, false),
            (0, MenuGateEvent::None)
        );
    }

    #[test]
    fn menu_gate_engagement_detects_once_without_presented_frames() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        // Engagement alone detects: no presented frame is needed, and the
        // press starts on the same tick as draw-count detection would.
        assert_eq!(
            gate.update(None, 500, true),
            (buttons::A, MenuGateEvent::Detected)
        );
        assert!(gate.detected);
        assert!(!gate.saw_presented_frame);
        assert_eq!((gate.screen_since_ms, gate.next_press_ms), (500, 500));
        // Once: a later engaged tick is an ordinary press-window tick.
        assert_eq!(
            gate.update(None, 600, true),
            (buttons::A, MenuGateEvent::None)
        );
    }

    #[test]
    fn menu_gate_draw_count_still_detects_without_engagement() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        for index in 1..30u64 {
            assert_eq!(
                gate.update(Some((index, 10)), index * 33, false),
                (0, MenuGateEvent::None)
            );
        }
        assert_eq!(
            gate.update(Some((30, 10)), 30 * 33, false),
            (buttons::A, MenuGateEvent::Detected)
        );
    }

    #[test]
    fn menu_gate_no_detection_without_engagement_or_draws() {
        let mut gate = MenuGate::default();
        // Thin presented frames never reach the draw threshold...
        for index in 1..=29u64 {
            assert_eq!(
                gate.update(Some((index, 5)), index * 33, false),
                (0, MenuGateEvent::None)
            );
        }
        // ...and neither engagement nor the streak is present at the end.
        assert!(!gate.detected);
        assert_eq!(gate.update(None, 2_000, false), (0, MenuGateEvent::None));
        assert!(!gate.detected);
    }

    #[test]
    fn menu_gate_streak_resets_on_thin_and_heavy_frames_before_detection() {
        let mut gate = MenuGate::default();
        let mut now = 0u64;
        let mut index = 0u64;
        let mut feed = |gate: &mut MenuGate, draws: u64| {
            index += 1;
            now += 33;
            gate.update(Some((index, draws)), now, false)
        };
        for _ in 0..29 {
            assert_eq!(feed(&mut gate, 10), (0, MenuGateEvent::None));
        }
        // A thin frame breaks the streak; a heavy frame before
        // detection also only breaks it (no permanent stop yet).
        assert_eq!(feed(&mut gate, 5), (0, MenuGateEvent::None));
        for _ in 0..29 {
            assert_eq!(feed(&mut gate, 10), (0, MenuGateEvent::None));
        }
        assert_eq!(feed(&mut gate, 51), (0, MenuGateEvent::None));
        assert!(!gate.stopped);
        for _ in 0..29 {
            assert_eq!(feed(&mut gate, 10), (0, MenuGateEvent::None));
        }
        let (buttons, event) = feed(&mut gate, 10);
        assert_eq!(event, MenuGateEvent::Detected);
        assert_ne!(buttons, 0);
    }

    #[test]
    fn menu_gate_stops_permanently_on_heavy_frame_after_detection() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        for index in 1..=30u64 {
            gate.update(Some((index, 10)), index * 33, false);
        }
        assert!(gate.detected);
        let detected_at = 30 * 33;
        // In-window press, then a >50-draw frame stops everything.
        assert_eq!(
            gate.update(None, detected_at + 100, false),
            (buttons::A, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(Some((31, 51)), detected_at + 1_000, false),
            (0, MenuGateEvent::StoppedHeavy)
        );
        // Permanent: later menu-shaped frames and press times do
        // nothing, and no second stop event fires.
        assert_eq!(
            gate.update(Some((32, 10)), detected_at + 3_000, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 6_000, false),
            (0, MenuGateEvent::None)
        );
        assert!(gate.stopped);
    }

    #[test]
    fn menu_gate_stops_permanently_180s_after_detection() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        let detected_at = 990u64;
        for index in 1..=30u64 {
            gate.update(Some((index, 10)), index * 33, false);
        }
        assert_eq!(gate.screen_since_ms, detected_at);
        // Still pressing just before the deadline (177 s is a grid
        // point: 990 + 59*3000 = 177_990, held for 200 ms).
        assert_eq!(
            gate.update(None, detected_at + 177_000, false),
            (buttons::A, MenuGateEvent::PressStarted)
        );
        assert_eq!(
            gate.update(None, detected_at + 179_999, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 180_000, false),
            (0, MenuGateEvent::StoppedTimeout)
        );
        assert_eq!(
            gate.update(None, detected_at + 183_000, false),
            (0, MenuGateEvent::None),
            "stopped is permanent"
        );
    }

    #[test]
    fn menu_gate_sparse_ticks_skip_missed_presses_on_the_grid() {
        use xenora_input::buttons;
        let mut gate = MenuGate::default();
        for index in 1..=30u64 {
            gate.update(Some((index, 10)), index * 33, false);
        }
        // Poll stalls from detection+200ms to detection+10s: the
        // missed windows are skipped arithmetically, next press is
        // the first grid point after now (detection + 12 s).
        assert_eq!(
            gate.update(None, 990 + 10_000, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(gate.next_press_ms, 990 + 12_000);
        assert_eq!(
            gate.update(None, 990 + 12_000, false),
            (buttons::A, MenuGateEvent::PressStarted)
        );
    }

    #[test]
    fn menu_gate_buttons_parse_defaults_to_a_and_skips_garbage() {
        use xenora_input::buttons;
        assert_eq!(parse_menu_gate_buttons(None), [buttons::A]);
        assert_eq!(parse_menu_gate_buttons(Some("")), [buttons::A]);
        assert_eq!(parse_menu_gate_buttons(Some("  ")), [buttons::A]);
        assert_eq!(parse_menu_gate_buttons(Some("bogus")), [buttons::A]);
        assert_eq!(
            parse_menu_gate_buttons(Some("Down,A")),
            [buttons::DPAD_DOWN, buttons::A]
        );
        assert_eq!(
            parse_menu_gate_buttons(Some(" down ; bogus , a ")),
            [buttons::DPAD_DOWN, buttons::A]
        );
        // At most MAX_MENU_GATE_BUTTONS buttons are kept.
        assert_eq!(
            parse_menu_gate_buttons(Some("Down,Up,Left,Right,A")),
            [
                buttons::DPAD_DOWN,
                buttons::DPAD_UP,
                buttons::DPAD_LEFT,
                buttons::DPAD_RIGHT
            ]
        );
    }

    #[test]
    fn menu_gate_sequence_splits_down_then_a_inside_each_press_window() {
        use xenora_input::buttons;
        let mut gate = MenuGate::with_buttons(&[buttons::DPAD_DOWN, buttons::A]);
        for index in 1..=29u64 {
            assert_eq!(
                gate.update(Some((index, 10)), index * 33, false),
                (0, MenuGateEvent::None),
                "frame {index}"
            );
        }
        // Detection press: first half of the 200 ms window is Down,
        // second half is A — never a Down|A chord.
        let detected_at = 990u64;
        assert_eq!(
            gate.update(Some((30, 10)), detected_at, false),
            (buttons::DPAD_DOWN, MenuGateEvent::Detected)
        );
        assert_eq!(
            gate.update(None, detected_at + 99, false),
            (buttons::DPAD_DOWN, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 100, false),
            (buttons::A, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 199, false),
            (buttons::A, MenuGateEvent::None)
        );
        // Window ends at 200 ms; cadence is unchanged (next press
        // starts the sequence again 3 s after detection).
        assert_eq!(
            gate.update(None, detected_at + 200, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 2_999, false),
            (0, MenuGateEvent::None)
        );
        assert_eq!(
            gate.update(None, detected_at + 3_000, false),
            (buttons::DPAD_DOWN, MenuGateEvent::PressStarted)
        );
        assert_eq!(
            gate.update(None, detected_at + 3_100, false),
            (buttons::A, MenuGateEvent::None)
        );
    }

    #[test]
    fn menu_log_messages_name_the_effective_thresholds() {
        // The gate detects with `menu_min_draws()` and stops with
        // `menu_active_window_ms()`, both overridable; the log lines
        // must report those values, not the compiled defaults.
        let detected = super::menu_detected_message("Down,A", 3);
        assert!(detected.contains(">= 3 draws"), "{detected}");
        assert!(
            !detected.contains(&format!(">= {} draws", super::MENU_MIN_DRAWS)),
            "a 3-draw override must not be logged as the default: {detected}"
        );
        assert!(detected.contains("pressing Down,A every 3 s"), "{detected}");

        let timeout = super::menu_timeout_message(90_000);
        assert!(timeout.contains("(90 s after"), "{timeout}");
        assert!(
            !timeout.contains(&format!(
                "({} s after",
                super::MENU_ACTIVE_WINDOW_MS / 1_000
            )),
            "a 90 s override must not be logged as the default: {timeout}"
        );
    }

    #[test]
    fn key_edges_into_matches_key_edges_without_allocating_a_set() {
        let first = RawPad {
            elements: element::SOUTH | element::DPAD_UP | element::WEST,
            ..RawPad::default()
        };
        let second = RawPad {
            elements: element::SOUTH | element::EAST,
            ..RawPad::default()
        };
        let mut reused = vec![
            KeyEdge {
                keycode: 999,
                down: true,
            };
            1
        ];
        reused.clear();
        key_edges_into(&mut reused, Some(&first), &second);
        assert_eq!(reused, key_edges(Some(&first), &second));
        // Duplicate table entries (Delete keycode 51 is both EAST
        // and VIEW) still produce one edge each way.
        let both = RawPad {
            elements: element::EAST | element::VIEW,
            ..RawPad::default()
        };
        let mut reused = Vec::new();
        key_edges_into(&mut reused, None, &both);
        assert_eq!(
            reused,
            vec![KeyEdge {
                keycode: 51,
                down: true
            }]
        );
    }

    #[test]
    fn latched_keyboard_direct_matches_the_vec_path_and_slice_store_reuses() {
        use xenora_input::buttons;
        use xenora_input::keyboard::keycode;
        let shared = SharedState::new();
        shared.record_key(keycode::RETURN, true);
        shared.record_key(keycode::RETURN, false);
        shared.record_key(keycode::UP_ARROW, true);
        // Direct (poll-loop) path: same snapshot as the Vec path
        // would produce for held+latched, in one call.
        let direct = shared.keyboard_xinput_state_latched_direct();
        assert_eq!(direct.buttons, buttons::A | buttons::DPAD_UP);
        assert_eq!(
            shared.keyboard_xinput_state_latched_direct().buttons,
            buttons::DPAD_UP,
            "latch consumed, held key persists"
        );
        // Slice store replaces contents in the reused buffer.
        shared.store_pads_slice(&[RawPad::default()]);
        assert_eq!(shared.pad_count(), 1);
        shared.store_pads_slice(&[]);
        assert_eq!(shared.pad_count(), 0);
    }

    #[test]
    fn poll_deadline_advances_on_the_grid_without_drift() {
        use std::time::Duration;
        let period = Duration::from_millis(8);
        // Fast work (1 ms per tick): every deadline is exactly k * period
        // for 1000 ticks, so work time never accumulates into drift.
        let mut next = Duration::ZERO;
        let mut now = Duration::ZERO;
        for tick in 1..=1_000u32 {
            now += Duration::from_millis(1);
            let (new_next, sleep) = advance_poll_deadline(next, now, period);
            assert_eq!(new_next, period * tick, "tick {tick}");
            assert_eq!(now + sleep, new_next);
            next = new_next;
            now += sleep;
        }
        assert_eq!(next, period * 1_000);
        // Slow work (20 ms per tick, over two periods): deadlines stay on
        // the same grid, missed ones are skipped and no debt builds up.
        let mut next = Duration::ZERO;
        let mut now = Duration::ZERO;
        for _ in 0..100 {
            now += Duration::from_millis(20);
            let (new_next, sleep) = advance_poll_deadline(next, now, period);
            assert_eq!(new_next.as_nanos() % period.as_nanos(), 0);
            assert!(new_next >= now);
            assert_eq!(now + sleep, new_next);
            next = new_next;
            now += sleep;
        }
        assert_eq!(next, Duration::from_millis(2_400));
        // One long stall: the deadline is the first grid point after now,
        // not a backlog of every missed period.
        let (after_stall, sleep) =
            advance_poll_deadline(Duration::ZERO, Duration::from_millis(1_000), period);
        assert_eq!(after_stall, Duration::from_millis(1_008));
        assert_eq!(sleep, Duration::from_millis(8));
    }

    #[test]
    fn unchanged_slot_publication_skips_the_setter_and_keeps_the_ordinal() {
        use std::sync::Arc;
        use xenora_loader::ServicesState;
        use xenora_loader::services::MockClock;

        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut published = PublishedSlots::default();
        let pad = XInputControllerState {
            buttons: 0x1000,
            ..XInputControllerState::default()
        };
        assert!(published.publish(&state, 0, Some(pad)));
        let (ordinal, read) = state.xinput_ordinals(0);
        assert_eq!(read, 0);
        assert_eq!(ordinal, 1);
        // The same snapshot again: the setter is skipped, so the ordinal
        // stays where it was.
        assert!(!published.publish(&state, 0, Some(pad)));
        assert_eq!(state.xinput_ordinals(0), (ordinal, 0));
        // A changed snapshot publishes and advances the ordinal.
        let other = XInputControllerState {
            buttons: 0x2000,
            ..pad
        };
        assert!(published.publish(&state, 0, Some(other)));
        assert_eq!(state.xinput_ordinals(0), (ordinal + 1, 0));
        // Disconnect once, then skip the repeated disconnect. A disconnected
        // slot reports current ordinal 0 by contract (`ordinals` masks the
        // stored publication ordinal), so the skip is proven by the `false`
        // return above: the setter never ran a second time.
        assert!(published.publish(&state, 0, None));
        assert!(!published.publish(&state, 0, None));
        assert_eq!(state.xinput_ordinals(0), (0, 0));
    }

    #[test]
    fn family_cache_recognizes_each_identity_once() {
        use std::cell::Cell;
        use xenora_input::controller::{Family, HostDescription, recognize};

        let calls = Cell::new(0u32);
        let count = |product_category: &str, extended: bool, paddles: bool, share: bool| {
            calls.set(calls.get() + 1);
            recognize(&HostDescription {
                product_category,
                extended,
                has_paddles: paddles,
                has_share: share,
            })
        };
        let mut slot: Option<(ControllerIdentity, Family)> = None;
        assert_eq!(
            cached_family(&mut slot, "Xbox One", true, false, false, count),
            Family::XboxOne
        );
        assert_eq!(calls.get(), 1);
        // Repeated ticks of the same identity reuse the memoized family.
        for _ in 0..100 {
            assert_eq!(
                cached_family(&mut slot, "Xbox One", true, false, false, count),
                Family::XboxOne
            );
        }
        assert_eq!(calls.get(), 1, "unchanged identity must not re-recognize");
        // A capability change is a new identity (Elite reports paddles).
        assert_eq!(
            cached_family(&mut slot, "Xbox One", true, true, false, count),
            Family::XboxElite
        );
        assert_eq!(calls.get(), 2);
        // A different product category is a new identity too.
        assert_eq!(
            cached_family(&mut slot, "DualSense", true, false, false, count),
            Family::DualSense
        );
        assert_eq!(calls.get(), 3);
    }
}
