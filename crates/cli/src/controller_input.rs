// SPDX-License-Identifier: GPL-3.0-or-later

//! Physical Mac game controller input for `xenora run --present-window`.
//!
//! A dedicated polling thread reads connected `GCController` gamepads at
//! about 60 Hz without blocking the guest or window threads. In `auto`
//! mode (the bare `--controller` flag, also spelled `gamepad`) each pad is
//! pushed into the guest's XInput slots through the loader's public
//! `ServicesState::set_xinput_controller`, which is the same state the
//! guest-facing `XInputGetState` and GameInput v0 services serialize. In
//! `keyboard` mode pad buttons instead become synthetic Mac key events
//! posted to this process's window by the present-window loop; no guest
//! keyboard service exists today, so that mode cannot reach a game that
//! polls XInput/GameInput. `off` (the default) starts no thread.
//!
//! macOS access follows the `doctor_devices` idiom: `AnyClass::get` plus
//! `msg_send`, guarded by `respondsToSelector`, so no
//! `objc2-game-controller` crate is needed (none is vendored). Mapping
//! from raw host readings to XInput units is a pure function over the
//! positional element bits of `xenora-input`, mirroring the Swift app's
//! `ControllerInput.swift` extended-gamepad mapping.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use xenora_input::controller::element;
use xenora_loader::services::XInputControllerState;
use xenora_loader::ServicesState;

/// Environment variable consulted when `--controller` is absent.
pub const CONTROLLER_ENV_VAR: &str = "XENORA_CONTROLLER";

/// How a physical Mac game controller reaches the run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControllerMode {
    /// No polling thread; the default when neither flag nor env is set.
    #[default]
    Off,
    /// Poll `GCController` pads into guest XInput/GameInput slots 0..3.
    Auto,
    /// Poll pads into synthetic Mac key events for this process's window.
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
    pub left_stick: [f64; 2],
    pub right_stick: [f64; 2],
    pub left_trigger: f64,
    pub right_trigger: f64,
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
    use std::collections::BTreeSet;
    let before: BTreeSet<u16> = prev.map_or_else(BTreeSet::new, |pad| pressed_keycodes(pad));
    let now: BTreeSet<u16> = pressed_keycodes(cur);
    let mut edges = Vec::new();
    for keycode in now.difference(&before) {
        edges.push(KeyEdge {
            keycode: *keycode,
            down: true,
        });
    }
    for keycode in before.difference(&now) {
        edges.push(KeyEdge {
            keycode: *keycode,
            down: false,
        });
    }
    edges
}

fn pressed_keycodes(raw: &RawPad) -> std::collections::BTreeSet<u16> {
    KEY_FOR_ELEMENT
        .iter()
        .filter(|(bit, _)| raw.elements & bit != 0)
        .map(|(_, keycode)| *keycode)
        .collect()
}

/// Poll cadence: about 60 Hz.
const POLL_PERIOD: Duration = Duration::from_millis(16);
/// Guest XInput slots this process fills.
const MAX_PADS: usize = 4;

/// State shared between the poll thread and the present-window loop.
pub struct SharedState {
    inner: Mutex<SharedInner>,
}

struct SharedInner {
    pads: Vec<RawPad>,
    key_edges: VecDeque<KeyEdge>,
}

impl SharedState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SharedInner {
                pads: Vec::new(),
                key_edges: VecDeque::new(),
            }),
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

    /// Appends key transitions drained by the window loop (poll thread).
    pub fn push_key_edges(&self, edges: impl IntoIterator<Item = KeyEdge>) {
        self.lock().key_edges.extend(edges);
    }

    /// Removes and returns every queued key transition (window loop only).
    pub fn take_key_edges(&self) -> Vec<KeyEdge> {
        self.lock().key_edges.drain(..).collect()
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
/// publish snapshots and exits when the state is gone. In `keyboard` mode
/// the guest state is never touched.
pub fn start(
    guest: Weak<ServicesState>,
    shared: Arc<SharedState>,
    mode: ControllerMode,
) -> ControllerPoll {
    let stop = Arc::new(AtomicBool::new(false));
    if mode == ControllerMode::Keyboard {
        eprintln!(
            "[controller] keyboard mode: synthetic Mac key events will be posted to this window; \
             no guest keyboard service exists, so games polling XInput/GameInput will not see them \
             (use --controller auto for guest controllers)"
        );
    } else if mode.requested() {
        eprintln!(
            "[controller] polling physical game controllers for guest XInput slots 0-3 at ~60 Hz"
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
    let mut previous: Vec<RawPad> = Vec::new();
    let mut logged_empty = false;
    let mut logged_count: Option<usize> = None;
    while !stop.load(Ordering::Acquire) {
        let pads = poll_native();
        if pads.is_empty() && !logged_empty {
            logged_empty = true;
            eprintln!("[controller] no controller found (polling continues for hotplug)");
        }
        if logged_count != Some(pads.len()) {
            logged_count = Some(pads.len());
            if !pads.is_empty() {
                eprintln!("[controller] connected_pads={}", pads.len());
            }
        }
        match mode {
            ControllerMode::Auto => {
                let Some(state) = guest.upgrade() else {
                    break;
                };
                for slot in 0..MAX_PADS {
                    let snapshot = pads.get(slot).map(raw_to_xinput);
                    state.set_xinput_controller(slot as u32, snapshot);
                }
            }
            ControllerMode::Keyboard => {
                let mut edges = Vec::new();
                let mut before = previous.iter();
                for pad in &pads {
                    edges.extend(key_edges(before.next(), pad));
                }
                for pad in before {
                    edges.extend(key_edges(Some(pad), &RawPad::default()));
                }
                shared.push_key_edges(edges);
            }
            ControllerMode::Off => {}
        }
        shared.store_pads(pads.clone());
        previous = pads;
        std::thread::sleep(POLL_PERIOD);
    }
    // Disconnect every slot this thread filled so a later run phase never
    // observes a stale pad through a still-live service state.
    if mode == ControllerMode::Auto
        && let Some(state) = guest.upgrade()
    {
        for slot in 0..MAX_PADS {
            state.set_xinput_controller(slot as u32, None);
        }
    }
}

/// Reads every connected extended or micro gamepad. On non-macOS builds
/// (and when the GameController class is unavailable) this is an empty
/// stub: the flag then degrades to the same silent no-controller no-op.
#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn poll_native() -> Vec<RawPad> {
    Vec::new()
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn poll_native() -> Vec<RawPad> {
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
    // `btn!` reads an element's isPressed, `val!` reads an element's or
    // axis's float value, and `stick!` chains stick -> axis -> value.
    macro_rules! sub {
        ($owner:expr, $sel:ident) => {{
            if !unsafe { msg_send![$owner, respondsToSelector: objc2::sel!($sel)] } {
                None
            } else {
                unsafe { msg_send![$owner, $sel] }
            }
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
            return Vec::new();
        };
        if !unsafe { msg_send![class, respondsToSelector: objc2::sel!(controllers)] } {
            return Vec::new();
        }
        // SAFETY: +[GCController controllers] returns NSArray<GCController*>.
        let controllers: Option<Retained<AnyObject>> = unsafe { msg_send![class, controllers] };
        let Some(controllers) = controllers else {
            return Vec::new();
        };
        let count: usize = unsafe { msg_send![&*controllers, count] };
        let mut pads = Vec::new();
        for index in 0..count.min(MAX_PADS) {
            // SAFETY: objectAtIndex: with index < count cannot raise.
            let controller: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*controllers, objectAtIndex: index] };
            let Some(controller) = controller else {
                continue;
            };
            // Prefer the framework's snapshot copy when offered, so element
            // reads below see one consistent moment.
            let captured: Option<Retained<AnyObject>> = sub!(&*controller, capture);
            let snapshot = captured.unwrap_or(controller);
            let owner: &AnyObject = &snapshot;
            let extended: Option<Retained<AnyObject>> = sub!(owner, extendedGamepad);
            if let Some(pad) = extended {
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
        pads
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ControllerMode, KeyEdge, RawPad, SharedState, key_edges, mode_from_env_value,
        raw_to_xinput,
    };
    use xenora_input::controller::element;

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
}
