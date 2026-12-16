// SPDX-License-Identifier: GPL-3.0-or-later

//! Scheduled Enter presses must reach guest XInput slot 0 as A edges.
//!
//! This is the CLI-level regression net for "press Enter myself"
//! automation against a picker/title screen that waits for a button
//! press: an `XENORA_KEYS`-style schedule is parsed by
//! `controller_input`, fed through the real `poll_loop` publication
//! into guest slot 0, and read back through the guest-facing
//! `XInputGetState` service, so the assertions observe what a guest
//! polling XInput would observe.
//!
//! Version tested against: HEAD `6e3cc4891` plus the dirty working
//! copy re-read at the end of this task. The working copy landed
//! the scheduled-press retention fix while this test was written:
//! scheduled/synthetic buttons are now OR-ed into the physical
//! snapshot *before* tap retention in both `auto` and `keyboard`
//! modes, and `LIFT_BEFORE_PRESS_MS` is 48 (was 16 at HEAD).
//! Constants in the current working copy: 8 ms polls,
//! `TAP_MAX_DOWN_MS = 150`, `TAP_HOLD_MS = 1_000`,
//! `LIFT_BEFORE_PRESS_MS = 48`.
//!
//! What the current code guarantees, and therefore what is asserted:
//!
//! * The schedule layer publishes Enter as A on exactly its
//!   `[start, end)` windows (first test, tick-exact).
//! * In the poll loop a scheduled press is physical-level input to
//!   tap retention, in `off` scripted-only mode as well as in
//!   `auto`/`keyboard`. The sampler below read-acks each press
//!   promptly, so per the acked-release rule (see the
//!   `controller_input` unit tests) each 120 ms press publishes up
//!   at its window end: the guest sees down, up (the gap between
//!   the two scheduled windows, asserted as >= 8 up samples
//!   spanning >= 32 ms), then down again. A press the guest never
//!   reads still latches down (unit-tested in
//!   `controller_input::tests`).
//! * A physical Enter re-press inside retention gets the same
//!   48 ms lift; the physical phase asserts the same bounds.
//!
//! `controller_input` is a `pub(crate)` module inside the `xenora`
//! binary, so this integration test includes the file by path — the
//! same `#[path]` inclusion `runner.rs` uses — rather than editing
//! it. That inclusion also compiles its unit tests into this
//! binary; two of them (`pressed_keys_map_common_keys_to_guest_xinput`,
//! `shared_state_records_physical_keys_for_the_guest_pad`) were
//! already failing at HEAD in the `--bin xenora` harness (Tab is
//! bound to Back by `xenora-input` while the test expects Start),
//! so a red summary for this binary must be read against those
//! pre-existing failures, not the tests defined here. The scheduled
//! phases drive the real poll thread through the `XENORA_KEYS`
//! environment variable it already reads. One test owns all
//! environment mutation in this binary and restores it; the
//! included unit tests construct schedules explicitly and never
//! read `XENORA_KEYS`.

#[path = "../src/controller_input.rs"]
mod controller_input;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use xenora_input::buttons;
use xenora_input::keyboard::keycode;
use xenora_loader::cpu::{CpuState, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

use controller_input::{
    ControllerMode, KeyScheduleEntry, ScheduledKeys, SharedState, parse_key_schedule,
};

/// Two Enter presses: press 1 at 80 ms held 120 ms, press 2 at
/// 328 ms held 120 ms. Both holds are under the 150 ms tap bound,
/// so as physical-level input both are retention-eligible for
/// 1 s — the second press lands well inside the first press's
/// retention window.
const SCHEDULE: &str = "80ms:Enter:120ms,328ms:Enter:120ms";
const FIRST_START_MS: u64 = 80;
const HOLD_MS: u64 = 120;
const SECOND_START_MS: u64 = 328;

const GUEST_OUT: u64 = 0x1200;
const ERROR_DEVICE_NOT_CONNECTED: u64 = 1167;

/// Reads guest slot-0 buttons back through the registered
/// `XInputGetState` service — the same dispatch a guest calls — so
/// assertions observe the published XInput state, not the setter.
struct GuestPadReader {
    registry: ImportRegistry,
    memory: GuestMemory,
}

impl GuestPadReader {
    fn new(state: &Arc<ServicesState>) -> Self {
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .expect("map guest output page");
        Self { registry, memory }
    }

    /// Slot-0 button word, or `None` while the guest service
    /// reports the slot disconnected.
    fn buttons(&mut self) -> Option<u16> {
        let mut cpu = CpuState::default();
        cpu.set(Register::Rcx, 0);
        cpu.set(Register::Rdx, GUEST_OUT);
        let descriptor = self
            .registry
            .resolve(
                "xinput1_4.dll",
                &ImportName::Name("XInputGetState".to_owned()),
            )
            .expect("XInputGetState is registered");
        let result = (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, &mut self.memory)
            .expect("XInputGetState dispatch");
        match result {
            0 => Some(
                self.memory
                    .read_u16(GUEST_OUT + 4)
                    .expect("guest state output is readable"),
            ),
            ERROR_DEVICE_NOT_CONNECTED => None,
            other => panic!("XInputGetState returned unexpected code {other}"),
        }
    }
}

/// One sampler observation: milliseconds since the phase `Instant`
/// plus the slot-0 button word (`None` = guest-disconnected).
type Sample = (u64, Option<u16>);

fn spawn_sampler(
    state: Arc<ServicesState>,
    t0: Instant,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<Vec<Sample>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut reader = GuestPadReader::new(&state);
        let mut samples = Vec::new();
        while !thread_stop.load(Ordering::Relaxed) {
            let elapsed = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
            samples.push((elapsed, reader.buttons()));
            std::thread::sleep(Duration::from_millis(2));
        }
        samples
    });
    (stop, handle)
}

fn stop_sampler(stop: &AtomicBool, handle: std::thread::JoinHandle<Vec<Sample>>) -> Vec<Sample> {
    stop.store(true, Ordering::Relaxed);
    handle.join().expect("sampler thread")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DownRun {
    first_ms: u64,
    last_ms: u64,
    samples: usize,
}

/// Collapses samples into runs of A-down, splitting only on an
/// observed up sample (never on sampler timing). Also asserts the
/// slot-0 continuity contract while the poll thread is alive: once
/// the guest first sees slot 0 connected, it must never report it
/// disconnected again during the phase.
fn down_runs(samples: &[Sample], label: &str) -> Vec<DownRun> {
    let mut runs: Vec<DownRun> = Vec::new();
    let mut seen_connected = false;
    let mut prev_down = false;
    for &(ms, buttons) in samples {
        match buttons {
            None => {
                assert!(
                    !seen_connected,
                    "{label}: slot 0 disconnected after first publication at {ms} ms; samples={samples:?}"
                );
                prev_down = false;
            }
            Some(word) => {
                seen_connected = true;
                let down = word & buttons::A != 0;
                if down {
                    match runs.last_mut() {
                        Some(run) if prev_down => {
                            run.last_ms = ms;
                            run.samples += 1;
                        }
                        _ => runs.push(DownRun {
                            first_ms: ms,
                            last_ms: ms,
                            samples: 1,
                        }),
                    }
                }
                prev_down = down;
            }
        }
    }
    runs
}

/// Samples showing A up strictly between two down runs.
fn up_samples_between<'a>(
    samples: &'a [Sample],
    first: &DownRun,
    second: &DownRun,
) -> Vec<&'a Sample> {
    samples
        .iter()
        .filter(|&&(ms, word)| {
            ms > first.last_ms && ms < second.first_ms && word.is_some_and(|w| w & buttons::A == 0)
        })
        .collect()
}

/// Asserts the visible up-gap between two down runs is the current
/// 200 ms lift (`LIFT_BEFORE_PRESS_MS`), with sampler/poll quantization
/// allowance: observed down-to-down is >= 160 ms and the observed up
/// span (first to last up sample) is >= 32 ms,
/// across at least 8 up samples. A 16 ms lift (the pre-fix value)
/// would show an up span of roughly 8 ms and fail the span bound.
fn assert_visible_lift(samples: &[Sample], runs: &[DownRun], label: &str) {
    let gap = runs[1].first_ms - runs[0].last_ms;
    assert!(
        (160..=320).contains(&gap),
        "{label}: up-gap between down runs is {gap} ms, runs={runs:?}"
    );
    let ups = up_samples_between(samples, &runs[0], &runs[1]);
    assert!(
        ups.len() >= 8,
        "{label}: up-gap under-sampled ({} up samples), runs={runs:?}",
        ups.len()
    );
    let span = ups.last().unwrap().0 - ups.first().unwrap().0;
    assert!(
        span >= 32,
        "{label}: observed up span is {span} ms, expected the 200 ms lift; runs={runs:?}"
    );
}

fn elapsed_ms(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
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
    // mutation and restores it via EnvGuard; no other test here
    // reads the variables it mutates (XENORA_KEYS, XENORA_KEYS_FILE,
    // XENORA_SYNTH_START_PRESS).
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

#[test]
fn scheduled_enter_windows_on_the_8ms_tick_grid() {
    // The already-parsed API: Enter maps to A, ms suffixes parse to
    // exact millisecond offsets.
    assert_eq!(
        parse_key_schedule(SCHEDULE),
        vec![
            KeyScheduleEntry {
                at_ms: FIRST_START_MS,
                hold_ms: HOLD_MS,
                buttons: buttons::A,
            },
            KeyScheduleEntry {
                at_ms: SECOND_START_MS,
                hold_ms: HOLD_MS,
                buttons: buttons::A,
            },
        ]
    );

    // Schedule layer only, tick-exact on the 8 ms poll grid: each
    // press is A on precisely its `[start, end)` ticks and nothing
    // else is ever published. Tap retention and the lift the poll
    // loop applies on top of this are covered by the poll-loop
    // test below, which is where they are observable end to end.
    let keys = ScheduledKeys::new(Some(SCHEDULE), None, 0);
    let mut down_ticks = Vec::new();
    let mut tick = 0;
    while tick <= 512 {
        let scheduled = keys.buttons_at(tick);
        assert_eq!(
            scheduled & !buttons::A,
            0,
            "only A may be scheduled, tick {tick} ms: {scheduled:#06x}"
        );
        if scheduled & buttons::A != 0 {
            down_ticks.push(tick);
        }
        tick += 8;
    }
    let expected: Vec<u64> = (FIRST_START_MS..FIRST_START_MS + HOLD_MS)
        .chain(SECOND_START_MS..SECOND_START_MS + HOLD_MS)
        .step_by(8)
        .collect();
    assert_eq!(down_ticks, expected, "scheduled A ticks on the 8 ms grid");
}

/// Drives one real `poll_loop` phase with `SCHEDULE` in
/// `XENORA_KEYS` already set in the environment.
fn scheduled_phase(mode: ControllerMode) {
    let label = match mode {
        ControllerMode::Auto => "auto",
        ControllerMode::Keyboard => "keyboard",
        // Off scripted-only mode: the schedule is the only input,
        // published headless exactly like the fallback slot 0.
        ControllerMode::Off => "off",
    };
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let shared = Arc::new(SharedState::new());
    let t0 = Instant::now();
    let poll = controller_input::start(Arc::downgrade(&state), shared, mode);
    let (stop, sampler) = spawn_sampler(Arc::clone(&state), t0);
    std::thread::sleep(Duration::from_millis(650));
    let samples = stop_sampler(&stop, sampler);
    drop(poll);

    let runs = down_runs(&samples, label);
    assert_eq!(
        runs.len(),
        2,
        "{label}: expected two down runs from the schedule; runs={runs:?}"
    );
    for run in &runs {
        assert!(
            run.last_ms - run.first_ms >= 64,
            "{label}: A-down run too short: {run:?}"
        );
        assert!(
            run.samples >= 10,
            "{label}: A-down run under-sampled: {run:?}"
        );
    }
    // First press cannot precede its 80 ms schedule offset
    // (anchor lag only pushes it later).
    assert!(
        runs[0].first_ms >= 40,
        "{label}: A down before the scheduled window: {runs:?}"
    );
    // Acked release: the sampler reads (and therefore read-acks)
    // each publication promptly, so per the unit-tested
    // acked-release rule each scheduled press publishes up at its
    // window end instead of being retained into a lift before the
    // next press. (An earlier revision of this phase asserted that
    // retention tail + lift; that expectation predates the
    // acked-release rule and failed at HEAD~1 in the auto phase.)
    // Assert the guest-observable shape that remains: each press
    // releases before the next window and the up-gap between the
    // windows is sampled.
    assert!(
        runs[0].last_ms < SECOND_START_MS,
        "{label}: first A-down run stuck down into the second window; runs={runs:?}"
    );
    assert!(
        runs[1].first_ms + 40 >= SECOND_START_MS,
        "{label}: second A-down run started before its scheduled window; runs={runs:?}"
    );
    let ups = up_samples_between(&samples, &runs[0], &runs[1]);
    assert!(
        ups.len() >= 8,
        "{label}: up-gap between down runs under-sampled ({} up samples); runs={runs:?}",
        ups.len()
    );
    let span = ups.last().unwrap().0 - ups.first().unwrap().0;
    assert!(
        span >= 32,
        "{label}: observed up span is {span} ms between scheduled windows; runs={runs:?}"
    );
}

fn physical_retention_phase() {
    let label = "keyboard/physical";
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let shared = Arc::new(SharedState::new());
    let t0 = Instant::now();
    let poll = controller_input::start(
        Arc::downgrade(&state),
        shared.clone(),
        ControllerMode::Keyboard,
    );
    let (stop, sampler) = spawn_sampler(Arc::clone(&state), t0);

    // First Enter tap: down long enough for several poll samples,
    // released after ~48 ms (< 150 ms), so tap retention keeps A
    // published down after the physical release.
    std::thread::sleep(Duration::from_millis(40));
    shared.record_key(keycode::RETURN, true);
    std::thread::sleep(Duration::from_millis(48));
    shared.record_key(keycode::RETURN, false);

    // Re-press while the first tap is still retained (well inside
    // the 1 s hold), and hold long enough (>= 150 ms observed)
    // that its own release is not retained.
    std::thread::sleep(Duration::from_millis(200));
    let repress_ms = elapsed_ms(t0);
    shared.record_key(keycode::RETURN, true);
    std::thread::sleep(Duration::from_millis(400));
    shared.record_key(keycode::RETURN, false);
    std::thread::sleep(Duration::from_millis(240));

    let samples = stop_sampler(&stop, sampler);
    drop(poll);

    let runs = down_runs(&samples, label);
    assert_eq!(
        runs.len(),
        2,
        "{label}: retained tap + lifted re-press must be two A-down runs; runs={runs:?}"
    );

    // Retention really held A down up to the re-press.
    assert!(
        samples.iter().any(|&(ms, word)| {
            ms + 32 >= repress_ms && ms <= repress_ms && word.is_some_and(|w| w & buttons::A != 0)
        }),
        "{label}: A was not retained down before the re-press at {repress_ms} ms; runs={runs:?}"
    );

    // The re-press inside retention lifts for 48 ms before the new
    // down edge; without the lift the two runs would merge into one.
    assert_visible_lift(&samples, &runs, label);
    let ups = up_samples_between(&samples, &runs[0], &runs[1]);
    let lift_start = ups[0].0;
    assert!(
        lift_start + 32 >= repress_ms && lift_start <= repress_ms + 48,
        "{label}: lift at {lift_start} ms, re-press recorded at {repress_ms} ms"
    );

    // The re-press itself was a long press: down well past the
    // lift, then up, with up samples after its release.
    assert!(
        runs[1].last_ms - runs[1].first_ms >= 120,
        "{label}: re-press run too short: {runs:?}"
    );
    let ups_after = samples
        .iter()
        .filter(|&&(ms, word)| ms > runs[1].last_ms && word.is_some_and(|w| w & buttons::A == 0))
        .count();
    assert!(
        ups_after >= 3,
        "{label}: A stayed down after the long re-press release; runs={runs:?}"
    );
}

#[test]
fn poll_loop_publishes_scheduled_and_physical_enter_edges() {
    let _env = EnvGuard::capture(&[
        controller_input::KEYS_ENV_VAR,
        controller_input::KEYS_FILE_ENV_VAR,
        "XENORA_SYNTH_START_PRESS",
    ]);
    env_set(controller_input::KEYS_FILE_ENV_VAR, None);
    env_set("XENORA_SYNTH_START_PRESS", None);

    env_set(
        controller_input::KEYS_ENV_VAR,
        Some(std::ffi::OsStr::new(SCHEDULE)),
    );
    // Off first: scripted-only publication with no physical mode
    // requested is the headless/unattended path this regression net
    // exists for; run it before the windowed modes.
    scheduled_phase(ControllerMode::Off);
    scheduled_phase(ControllerMode::Auto);
    scheduled_phase(ControllerMode::Keyboard);

    // The physical phase must start with no schedule at all; the
    // poll thread reads the environment once at startup. Any
    // leaked scheduled press would show up as extra A-down runs.
    env_set(controller_input::KEYS_ENV_VAR, None);
    physical_retention_phase();
}
