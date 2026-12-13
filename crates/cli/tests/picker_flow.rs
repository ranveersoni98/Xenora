// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end picker synthetic: scheduled Enter reaches the guest as
//! an A edge, then device-to-user pairing and the Game-UI player
//! picker answer with that same user — all in-process, through the
//! registered loader services.
//!
//! The flow driven here, in guest-visible order:
//!
//! 1. Slot 0 connected: the real `controller_input` poll thread
//!    (`poll_loop`, included by `#[path]` exactly as
//!    `scripted_keys_picker.rs` does — `controller_input` is a
//!    `pub(crate)` module of the `xenora` binary) runs in `auto`
//!    mode against a real `ServicesState`, and the test reads slot 0
//!    back through the registered `XInputGetState` handler, the
//!    same dispatch a guest calls. It must first observe a
//!    connected, neutral slot 0.
//! 2. A edge with a fresh sequence: an `XENORA_KEYS`-style schedule
//!    (`120ms:Enter:200ms`, a 200 ms hold — past the 150 ms tap
//!    bound, so no tap retention stretches it) makes the poll loop
//!    publish A on slot 0. The first A-down sample must carry a
//!    strictly greater XInput packet number than the last neutral
//!    sample: the packet counter only advances on a changed
//!    publication, so a fresh packet on the down edge is the
//!    guest-visible "new press" signal a picker polls for.
//! 3. GameInput agrees: while A is down, the guest GameInput v0
//!    surface (factory from `GameInputCreate`, slots dispatched
//!    through their vtables) returns a current gamepad reading
//!    whose sequence number is fresher than the neutral reading
//!    captured before the press and whose v0 button word carries
//!    exactly the A bit (`0x0004` in the v0 enum
//!    `gameinput_v0.rs` maps XInput `0x1000` to).
//! 4. Picker slots: `XUserFindUserForDevice` (the export this tree
//!    actually registers under `xgameruntime.dll`; the prose name
//!    "XUserFindForDevice" appears only in changelog text) returns
//!    the signed-in offline user for an arbitrary device value,
//!    and the private Game-UI player picker — slot 11 completes
//!    the async begin, slot 12 reports one picked player, slot 13
//!    writes that same user handle — hands out the identical
//!    handle. The GameUi surface is reached through the public
//!    `register_private_runtime_exports` + `bind_interface_slots`
//!    registration path, with the class/interface GUID bytes copied
//!    from `private_api.rs` (they are private constants there).
//!
//! The included `controller_input` unit tests are compiled into
//! this binary by the `#[path]` inclusion; two of them
//! (`pressed_keys_map_common_keys_to_guest_xinput`,
//! `shared_state_records_physical_keys_for_the_guest_pad`) were
//! already failing before this test was written, so a red summary
//! for the whole binary must be read against those, not against
//! the tests defined here. One test in this file owns all
//! environment mutation (`XENORA_KEYS`, `XENORA_KEYS_FILE`,
//! `XENORA_SYNTH_START_PRESS`, and the profile-selection variables
//! `XENORA_LOCAL_PROFILE` / `XENORA_PROFILE_ROOT`, cleared so the
//! `ServicesState` under test resolves the default offline fixture
//! user deterministically) and restores it on drop.
//!
//! Synthetic in-process evidence only: no guest binary runs and no
//! Xbox-hardware claim is made. The `MockClock` is frozen at 0, so
//! GameInput reading timestamps are all zero here; the sequence
//! numbers (publication ordinals) are the freshness signal.

#[path = "../src/controller_input.rs"]
mod controller_input;

use std::sync::Arc;
use std::time::{Duration, Instant};

use xenora_input::buttons;
use xenora_loader::ProvisionedModuleStore;
use xenora_loader::cpu::{CpuState, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::gaming_runtime::private_api::register_private_runtime_exports;
use xenora_loader::services::gaming_runtime::{RuntimeBackend, select_runtime_backend};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

use controller_input::{ControllerMode, KeyScheduleEntry, SharedState, parse_key_schedule};

/// One scheduled Enter press: down at 120 ms (poll-loop anchored),
/// held 200 ms. The hold exceeds the 150 ms tap bound, so the press
/// publishes down on its window and up at its end — a clean edge
/// pair with no retention tail to reason about.
const SCHEDULE: &str = "120ms:Enter:200ms";
const SCHEDULE_START_MS: u64 = 120;
const SCHEDULE_HOLD_MS: u64 = 200;
const ERROR_DEVICE_NOT_CONNECTED: u64 = 1167;
const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;

/// Guest addresses in the first mapped page.
const XINPUT_OUT: u64 = 0x1200;
const GI_FACTORY_OUT: u64 = 0x1280;
const GI_READING_OUT: u64 = 0x1290;
const GI_STATE_OUT: u64 = 0x12a0;
const FIND_USER_OUT: u64 = 0x12c0;
/// Guest addresses in the second mapped region (the private-API
/// scratch layout mirrors `private_api.rs`'s own tests).
const SCRATCH: u64 = 0x10000;
const RETURN_SENTINEL: u64 = 0x1234;
const FRAME_RSP: u64 = SCRATCH + 0x100;
const ASYNC_BLOCK: u64 = SCRATCH + 0x180;
const PICKER_COUNT_OUT: u64 = SCRATCH + 0x190;
const PICKER_BUFFER: u64 = SCRATCH + 0x198;
const PICKER_USED_OUT: u64 = SCRATCH + 0x1a0;

/// Game-UI provider class and interface GUIDs, copied from the
/// private constants in `private_api.rs` (not exported).
const GAMEUI_CLASS: [u8; 16] = [
    0x49, 0x46, 0xcd, 0xdf, 0xf8, 0x4f, 0x43, 0x40, 0xba, 0x07, 0x35, 0xd6, 0x07, 0xdf, 0x98, 0xb0,
];
const GAMEUI_IID: [u8; 16] = [
    0xdf, 0x69, 0xf6, 0xea, 0x42, 0x55, 0x90, 0x45, 0x99, 0xa3, 0x8d, 0xc0, 0x61, 0xf8, 0x37, 0xcc,
];

/// GameInput v0 kind bit for gamepads, and the v0 button bit the
/// loader maps XInput A (`0x1000`) to (see `gamepad_bytes`).
const GAMEINPUT_KIND_GAMEPAD: u64 = 0x0004_0000;
const GAMEINPUT_BUTTON_A: u32 = 0x0004;

/// One dispatched service call by registered name, with the four
/// Win64 register arguments. Returns rax-as-u64 (the HRESULT or
/// value the handler returns).
fn call_named(
    registry: &ImportRegistry,
    memory: &mut GuestMemory,
    module: &str,
    name: &str,
    args: [u64; 4],
) -> u64 {
    let descriptor = registry
        .resolve(module, &ImportName::Name(name.to_owned()))
        .unwrap_or_else(|| panic!("{module}!{name} is registered"));
    let mut cpu = CpuState::new(0x1000, FRAME_RSP);
    cpu.set(Register::Rcx, args[0]);
    cpu.set(Register::Rdx, args[1]);
    cpu.set(Register::R8, args[2]);
    cpu.set(Register::R9, args[3]);
    (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
        .unwrap_or_else(|error| panic!("{module}!{name} dispatch: {error:?}"))
}

/// Dispatches one vtable slot of a guest object through the
/// registry trampolines, mirroring `private_api.rs`'s test helper:
/// `this` in rcx, the given rdx/r8/r9 plus first stack argument,
/// returning rax.
fn dispatch_slot(
    registry: &ImportRegistry,
    memory: &mut GuestMemory,
    object: u64,
    slot: usize,
    rdx: u64,
    r8: u64,
    r9: u64,
    stack0: u64,
) -> u64 {
    let vtable = memory.read_u64(object).expect("object vtable pointer");
    let method = memory
        .read_u64(vtable + slot as u64 * 8)
        .unwrap_or_else(|error| panic!("vtable slot {slot}: {error:?}"));
    let mut cpu = CpuState::new(0x1000, 0x8000);
    cpu.set(Register::Rsp, FRAME_RSP);
    memory.write_u64(FRAME_RSP, RETURN_SENTINEL).expect("frame");
    memory
        .write_u64(FRAME_RSP + 40, stack0)
        .expect("first stack argument");
    cpu.set(Register::Rcx, object);
    cpu.set(Register::Rdx, rdx);
    cpu.set(Register::R8, r8);
    cpu.set(Register::R9, r9);
    registry
        .dispatch(method, &mut cpu, memory)
        .unwrap_or_else(|error| panic!("dispatch slot {slot}: {error:?}"));
    assert_eq!(cpu.rip, RETURN_SENTINEL, "slot {slot} returned to caller");
    cpu.get(Register::Rax)
}

/// Slot-0 XInput state through the registered `XInputGetState`
/// dispatch: `(packet_number, buttons)`, or `None` while the guest
/// service reports the slot disconnected.
fn xinput_slot0(registry: &ImportRegistry, memory: &mut GuestMemory) -> Option<(u32, u16)> {
    let result = call_named(
        registry,
        memory,
        "xinput1_4.dll",
        "XInputGetState",
        [0, XINPUT_OUT, 0, 0],
    );
    match result {
        0 => Some((
            memory.read_u32(XINPUT_OUT).expect("packet number readable"),
            memory.read_u16(XINPUT_OUT + 4).expect("buttons readable"),
        )),
        ERROR_DEVICE_NOT_CONNECTED => None,
        other => panic!("XInputGetState returned unexpected code {other}"),
    }
}

/// One captured GameInput v0 gamepad reading.
#[derive(Clone, Copy, Debug)]
struct GiReading {
    kind: u64,
    seq: u64,
    buttons: u32,
}

/// Acquires the GameInput factory object (`GameInputCreate` writes
/// it to `GI_FACTORY_OUT`) and returns its address.
fn gameinput_factory(registry: &ImportRegistry, memory: &mut GuestMemory) -> u64 {
    let result = call_named(
        registry,
        memory,
        "gameinput.dll",
        "GameInputCreate",
        [GI_FACTORY_OUT, 0, 0, 0],
    );
    assert_eq!(result, S_OK, "GameInputCreate");
    let factory = memory.read_u64(GI_FACTORY_OUT).expect("factory readable");
    assert_ne!(factory, 0, "GameInputCreate handed out a factory");
    factory
}

/// Polls the current gamepad reading through the factory's
/// `InputGetCurrentReading` vtable slot (slot 4: this, kind mask in
/// rdx, device in r8 = none, out in r9), then reads kind (slot 3),
/// sequence number (slot 4) and gamepad state (slot 22, first u32
/// is the v0 button word) from the reading object, and releases it.
fn gameinput_current_reading(
    registry: &ImportRegistry,
    memory: &mut GuestMemory,
    factory: u64,
) -> GiReading {
    let result = dispatch_slot(
        registry,
        memory,
        factory,
        4,
        GAMEINPUT_KIND_GAMEPAD,
        0,
        GI_READING_OUT,
        0,
    );
    assert_eq!(result, S_OK, "InputGetCurrentReading");
    let reading = memory.read_u64(GI_READING_OUT).expect("reading readable");
    assert_ne!(reading, 0, "a current reading exists");
    let kind = dispatch_slot(registry, memory, reading, 3, 0, 0, 0, 0);
    let seq = dispatch_slot(registry, memory, reading, 4, 0, 0, 0, 0);
    let state_result = dispatch_slot(registry, memory, reading, 22, GI_STATE_OUT, 0, 0, 0);
    assert_eq!(state_result, 1, "ReadingGetGamepadState copies a state");
    let buttons = memory
        .read_u32(GI_STATE_OUT)
        .expect("gamepad state readable");
    // Release drops this reading's reference; remaining count is
    // not asserted because the device reference it also drops is
    // loader-internal bookkeeping.
    dispatch_slot(registry, memory, reading, 2, 0, 0, 0, 0);
    GiReading { kind, seq, buttons }
}

/// Finds the offline user for an arbitrary device value, then runs
/// the Game-UI player picker (slots 11/12/13) and asserts the
/// picked user is the identical handle. Returns that handle.
fn find_user_and_run_picker(registry: &ImportRegistry, memory: &mut GuestMemory) -> u64 {
    // A null out-pointer is refused before any pairing happens.
    let refused = call_named(
        registry,
        memory,
        "xgameruntime.dll",
        "XUserFindUserForDevice",
        [0, 0, 0, 0],
    );
    assert_eq!(refused, E_INVALIDARG, "null out-pointer refused");

    // Any device value pairs with the offline user; the value is
    // never dereferenced, so an unmapped sentinel is safe here.
    memory.write_u64(FIND_USER_OUT, 0xfeed).expect("out slot");
    let found = call_named(
        registry,
        memory,
        "xgameruntime.dll",
        "XUserFindUserForDevice",
        [0xdead_0000, FIND_USER_OUT, 0, 0],
    );
    assert_eq!(found, S_OK, "find-for-device succeeds");
    let user = memory.read_u64(FIND_USER_OUT).expect("user readable");
    assert_ne!(user, 0, "find-for-device returns a user handle");

    // Acquire the GameUi object through the private runtime:
    // initialize, then QueryApiImpl for the class/IID pair.
    let initialized = call_named(
        registry,
        memory,
        "xgameruntime.dll",
        "InitializeApiImplEx2",
        [10002, 7901, 2, 0],
    );
    assert_eq!(initialized, S_OK, "InitializeApiImplEx2");
    memory
        .write_bytes(SCRATCH, &GAMEUI_CLASS)
        .expect("class guid");
    memory
        .write_bytes(SCRATCH + 0x10, &GAMEUI_IID)
        .expect("iid guid");
    memory
        .write_u64(SCRATCH + 0x20, u64::MAX)
        .expect("out slot");
    let queried = call_named(
        registry,
        memory,
        "xgameruntime.dll",
        "QueryApiImpl",
        [SCRATCH, SCRATCH + 0x10, SCRATCH + 0x20, 0],
    );
    assert_eq!(queried, S_OK, "QueryApiImpl(GameUi)");
    let object = memory.read_u64(SCRATCH + 0x20).expect("object readable");
    assert_ne!(object, 0, "GameUi object acquired");

    // Slot 11 (0x58): picker async completes at once.
    assert_eq!(
        dispatch_slot(registry, memory, object, 11, ASYNC_BLOCK, 0, 0, 0),
        S_OK,
        "GameUi slot 11 picker begin"
    );
    // Slot 12 (0x60): result count is the one picked player.
    assert_eq!(
        dispatch_slot(
            registry,
            memory,
            object,
            12,
            ASYNC_BLOCK,
            PICKER_COUNT_OUT,
            0,
            0
        ),
        S_OK,
        "GameUi slot 12 picker count"
    );
    assert_eq!(
        memory.read_u32(PICKER_COUNT_OUT).expect("count readable"),
        1,
        "picker reports exactly one picked player"
    );
    // Slot 13 (0x68): result buffer holds the find-for-device user.
    assert_eq!(
        dispatch_slot(
            registry,
            memory,
            object,
            13,
            ASYNC_BLOCK,
            1,
            PICKER_BUFFER,
            PICKER_USED_OUT
        ),
        S_OK,
        "GameUi slot 13 picker result"
    );
    assert_eq!(
        memory.read_u64(PICKER_BUFFER).expect("buffer readable"),
        user,
        "picker result is the find-for-device user"
    );
    assert_eq!(
        memory.read_u32(PICKER_USED_OUT).expect("used readable"),
        1,
        "picker wrote one entry"
    );
    user
}

/// Restores mutated environment variables on drop.
struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn capture(names: &'static [&'static str]) -> Self {
        Self(
            names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect(),
        )
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, old) in &self.0 {
            env_set(name, old.as_deref());
        }
    }
}

fn env_set(name: &str, value: Option<&std::ffi::OsStr>) {
    // SAFETY: the single poll-loop test in this binary owns env
    // mutation and restores it via EnvGuard; the other tests here
    // (the schedule-parse test and the included controller_input
    // unit tests, which construct schedules explicitly) never read
    // the variables it mutates.
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

#[test]
fn schedule_parses_the_picker_enter_press() {
    assert_eq!(
        parse_key_schedule(SCHEDULE),
        vec![KeyScheduleEntry {
            at_ms: SCHEDULE_START_MS,
            hold_ms: SCHEDULE_HOLD_MS,
            buttons: buttons::A,
        }]
    );
}

/// One sampler observation: milliseconds since the phase start plus
/// slot 0 as `(packet, buttons)` (`None` = guest-disconnected).
type Sample = (u64, Option<(u32, u16)>);

#[test]
fn picker_flow_connected_a_edge_fresh_sequence_then_picker_slots() {
    let _env = EnvGuard::capture(&[
        controller_input::KEYS_ENV_VAR,
        controller_input::KEYS_FILE_ENV_VAR,
        "XENORA_SYNTH_START_PRESS",
        "XENORA_LOCAL_PROFILE",
        "XENORA_PROFILE_ROOT",
    ]);
    env_set(controller_input::KEYS_FILE_ENV_VAR, None);
    env_set("XENORA_SYNTH_START_PRESS", None);
    env_set("XENORA_LOCAL_PROFILE", None);
    env_set("XENORA_PROFILE_ROOT", None);
    env_set(
        controller_input::KEYS_ENV_VAR,
        Some(std::ffi::OsStr::new(SCHEDULE)),
    );

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    let private = register_private_runtime_exports(&mut registry, &state).expect("private exports");
    select_runtime_backend(
        &mut registry,
        Arc::clone(&state),
        &ProvisionedModuleStore::new(),
        RuntimeBackend::Synthetic,
    )
    .expect("synthetic runtime backend");
    register_standard_services(&mut registry, Arc::clone(&state));
    private
        .bind_interface_slots(&mut registry)
        .expect("interface slots bind");

    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
        .expect("map guest page");
    memory
        .map_region(SCRATCH, 0x4000, MemoryPermissions::READ_WRITE)
        .expect("map scratch region");

    let factory = gameinput_factory(&registry, &mut memory);

    let shared = Arc::new(SharedState::new());
    let t0 = Instant::now();
    let poll = controller_input::start(Arc::downgrade(&state), shared, ControllerMode::Auto);

    let mut samples: Vec<Sample> = Vec::new();
    let mut neutral_gi: Option<GiReading> = None;
    let mut down_gi: Option<GiReading> = None;
    let mut picker_user: Option<u64> = None;
    let mut ups_after_down: usize = 0;
    let deadline = Duration::from_secs(3);

    while t0.elapsed() < deadline {
        let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let observed = xinput_slot0(&registry, &mut memory);
        samples.push((ms, observed));
        if let Some((_, word)) = observed {
            let a_down = word & buttons::A != 0;
            if !a_down && neutral_gi.is_none() && down_gi.is_none() {
                neutral_gi = Some(gameinput_current_reading(&registry, &mut memory, factory));
            }
            if a_down && down_gi.is_none() {
                down_gi = Some(gameinput_current_reading(&registry, &mut memory, factory));
                // The picker chain runs while the press is still
                // published — the title-screen shape this models.
                picker_user = Some(find_user_and_run_picker(&registry, &mut memory));
            }
            if down_gi.is_some() && !a_down {
                ups_after_down += 1;
                if ups_after_down >= 3 && picker_user.is_some() {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(poll);

    // --- Slot 0 connected first, and never dropped mid-phase. ---
    let first_connected = samples
        .iter()
        .position(|&(_, observed)| observed.is_some())
        .unwrap_or_else(|| panic!("slot 0 never connected; samples={samples:?}"));
    for &(ms, observed) in &samples[first_connected..] {
        assert!(
            observed.is_some(),
            "slot 0 disconnected after first publication at {ms} ms; samples={samples:?}"
        );
    }

    // --- A edge with a fresh packet sequence. ---
    let first_down = samples
        .iter()
        .position(|&(_, observed)| observed.is_some_and(|(_, w)| w & buttons::A != 0))
        .unwrap_or_else(|| panic!("A never went down; samples={samples:?}"));
    let neutral_before: Vec<&Sample> = samples[..first_down]
        .iter()
        .filter(|&&(_, observed)| observed.is_some())
        .collect();
    assert!(
        neutral_before.len() >= 3,
        "expected several connected neutral samples before the press, got {}; samples={samples:?}",
        neutral_before.len()
    );
    for &(_, observed) in &neutral_before {
        let (_, word) = observed.expect("connected");
        assert_eq!(word & buttons::A, 0, "A down before its schedule window");
    }
    let last_neutral_packet = neutral_before
        .last()
        .expect("neutral sample")
        .1
        .expect("connected")
        .0;
    let (first_down_packet, first_down_word) =
        samples[first_down].1.expect("down sample is connected");
    assert_eq!(
        first_down_word,
        buttons::A,
        "scheduled Enter publishes exactly A (no physical pad in this environment)"
    );
    assert!(
        first_down_packet > last_neutral_packet,
        "A edge carried no fresh packet sequence: first-down packet {first_down_packet} <= \
         last neutral packet {last_neutral_packet}; samples={samples:?}"
    );

    let down_samples: Vec<&Sample> = samples
        .iter()
        .filter(|&&(_, observed)| observed.is_some_and(|(_, w)| w & buttons::A != 0))
        .collect();
    assert!(
        down_samples.len() >= 10,
        "A-down run under-sampled ({} samples); samples={samples:?}",
        down_samples.len()
    );
    let down_span =
        down_samples.last().expect("down sample").0 - down_samples.first().expect("down sample").0;
    assert!(
        down_span >= 100,
        "A-down run too short ({down_span} ms for a {SCHEDULE_HOLD_MS} ms hold); samples={samples:?}"
    );
    assert!(
        ups_after_down >= 3,
        "A never released within the phase deadline; samples={samples:?}"
    );

    // --- GameInput sees the same edge with a fresher sequence. ---
    let neutral_gi = neutral_gi.expect("neutral GameInput reading captured before the press");
    let down_gi = down_gi.expect("GameInput reading captured while A was down");
    assert_eq!(
        neutral_gi.kind, GAMEINPUT_KIND_GAMEPAD,
        "neutral reading kind"
    );
    assert_eq!(down_gi.kind, GAMEINPUT_KIND_GAMEPAD, "down reading kind");
    assert_eq!(neutral_gi.buttons, 0, "neutral GameInput buttons");
    assert_eq!(
        down_gi.buttons, GAMEINPUT_BUTTON_A,
        "GameInput gamepad state carries exactly the v0 A bit while A is down"
    );
    assert!(
        down_gi.seq > neutral_gi.seq,
        "GameInput reading sequence did not advance on the A edge: neutral seq {} -> down seq {}",
        neutral_gi.seq,
        down_gi.seq
    );

    // --- Picker slots answered with the paired user. ---
    let picker_user = picker_user.expect("picker chain ran during the A window");
    assert_ne!(picker_user, 0, "picker user handle is nonzero");
}
