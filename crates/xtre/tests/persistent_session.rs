// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent-session acceptance over the original authored PE package.
//!
//! The guest is the existing `fixtures/pe/authored-session` program. It drives
//! the same `XenoraSessionNextInput`, `XenoraSessionPresent` and
//! `XenoraSessionFinish` ABI that the CLI uses, but XTRE supplies inputs from
//! memory instead of a supervisor pipe.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use xenora::persistent_session::MAX_FRAMES;
use xenora_loader::graphics::GraphicsBackendId;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, GraphicsBackend, PersistentFrame, PersistentInputs,
    PersistentReport, PersistentSession, SessionRequest,
};

const JOURNAL: &str = r"C:\authored-session.bin";
const REPLAY_FILETIME: u64 = 116_444_736_000_000_000;
const REPLAY_INPUTS: [u32; 3] = [10, 21, 10];

fn fixture_directory() -> &'static Path {
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("xtre-authored-session-{}", std::process::id()));
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pe/authored-session/build-authored-session.sh");
        let build = Command::new("sh")
            .arg(script)
            .arg(&directory)
            .output()
            .expect("build the authored PE session fixtures");
        assert!(build.status.success(), "{build:?}");
        directory
    })
}

fn executable(name: &str) -> PathBuf {
    fixture_directory().join(format!("{name}.exe"))
}

fn companion(variant: &str) -> Vec<u8> {
    fs::read(
        fixture_directory()
            .join(variant)
            .join("xenora-authored-companion.dll"),
    )
    .expect("read the authored companion DLL")
}

fn config(root: &str, backend: GraphicsBackend) -> ApplicationConfig {
    let bytes = fs::read(executable(root)).expect("read the authored session executable");
    ApplicationConfig::single(format!("{root}.exe"), bytes, 0)
        .with_module("xenora-authored-companion.dll", companion("."))
        .with_graphics_backend(backend)
}

fn expected_rgba(sequence: u8, input: u32, blue: u8) -> Vec<u8> {
    let red_column = if input.is_multiple_of(2) { 0 } else { 3 };
    let mut rgba = Vec::with_capacity(4 * 3 * 4);
    for _ in 0..3 {
        for column in 0..4 {
            let pixel = if column == red_column {
                [255, 0, 0, 255]
            } else {
                [input as u8, sequence, blue, 0xff]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    rgba
}

fn assert_journal(state: &xenora_loader::ServicesState, inputs: &[u32]) {
    let journal = state
        .file_contents(JOURNAL)
        .expect("the guest wrote its persistent journal");
    let (chunks, remainder) = journal.as_chunks::<8>();
    assert!(remainder.is_empty(), "the journal has a partial record");
    let records: Vec<(u32, u32)> = chunks
        .iter()
        .map(|record| {
            (
                u32::from_le_bytes(record[0..4].try_into().unwrap()),
                u32::from_le_bytes(record[4..8].try_into().unwrap()),
            )
        })
        .collect();
    let expected: Vec<(u32, u32)> = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| (index as u32 + 1, *input))
        .collect();
    assert_eq!(records, expected);
}

fn run_reference(
    root: &str,
    inputs: &[u32],
) -> (PersistentReport, Arc<xenora_loader::ServicesState>) {
    let queue = PersistentInputs::new()
        .inputs(inputs.iter().copied())
        .stop();
    let session = PersistentSession::new(config(root, GraphicsBackend::Reference), queue)
        .expect("create the persistent session");
    let state = session.state();
    let report = session.launch().expect("run the persistent session");
    (report, state)
}

fn check_clock_replay(backend: GraphicsBackend, inputs: &[u32]) -> PersistentReport {
    let root = "authored-session-deterministic-clock";
    let bytes = fs::read(executable(root)).expect("read the deterministic-clock guest");
    let config =
        ApplicationConfig::single(format!("{root}.exe"), bytes, 0).with_graphics_backend(backend);
    let plan = PersistentInputs::new()
        .inputs(inputs.iter().copied())
        .stop();
    let session =
        PersistentSession::new_with_replay_clock(config, plan).expect("create the replay session");
    check_clock_session(session, backend, inputs)
}

fn check_clock_session(
    session: PersistentSession,
    backend: GraphicsBackend,
    inputs: &[u32],
) -> PersistentReport {
    let state = session.state();
    assert_eq!(state.clock.now_filetime(), REPLAY_FILETIME);
    let report = session.launch().expect("run the deterministic-clock guest");

    assert_eq!(
        report.startup.exit_reason,
        xenora_loader::ExitReason::ProcessExit(0)
    );
    assert_eq!(report.startup.exit_status, Some(0));
    assert_eq!(report.startup.open_handles, 0);
    assert_eq!(report.startup.graphics_backend, backend);
    assert_eq!(report.frames.len(), inputs.len());
    let expected_backend = match backend {
        GraphicsBackend::Reference => GraphicsBackendId::SoftwareReference,
        GraphicsBackend::Metal => GraphicsBackendId::MetalNative,
        GraphicsBackend::None => unreachable!("the clock replay needs a graphics backend"),
    };
    // The guest samples the clock after each 16 ms input advance, then
    // sleeps 5 ms after presenting. The Stop request adds no time.
    for (index, (frame, input)) in report.frames.iter().zip(inputs).enumerate() {
        let sequence = index as u8 + 1;
        let milliseconds = [16, 37, 58][index];
        assert_eq!(frame.sequence, u64::from(sequence));
        assert_eq!((frame.width, frame.height, frame.draw_count), (4, 3, 1));
        assert_eq!(frame.backend, Some(expected_backend));
        assert_eq!(frame.rgba, expected_rgba(sequence, *input, milliseconds));
    }
    assert_journal(&state, inputs);
    assert_eq!(
        state.clock.now_filetime(),
        REPLAY_FILETIME + inputs.len() as u64 * 210_000
    );
    report
}

#[test]
fn saved_replay_plan_drives_the_original_package_and_stops_at_eof() {
    const PLAN: &[u8] = b"10\r\n21\n10\r\n";
    for (plan, inputs) in [(PLAN, REPLAY_INPUTS.as_slice()), (&[][..], &[][..])] {
        let session = PersistentSession::new_with_replay_plan(
            config("authored-session-package", GraphicsBackend::Reference),
            plan,
        )
        .expect("construct a session from the saved plan");
        let state = session.state();
        let report = session.launch().expect("stop and finish at plan EOF");
        assert_eq!(
            report.startup.exit_reason,
            xenora_loader::ExitReason::ProcessExit(0)
        );
        assert_eq!(report.startup.exit_status, Some(0));
        assert_eq!(report.startup.open_handles, 0);
        assert!(report.startup.milestones.iter().any(|milestone| {
            matches!(milestone, xenora_xtre::Milestone::PackageShutdown { .. })
        }));
        assert_eq!(report.frames.len(), inputs.len());
        for (index, (frame, input)) in report.frames.iter().zip(inputs).enumerate() {
            let sequence = index as u8 + 1;
            assert_eq!(frame.sequence, u64::from(sequence));
            assert_eq!((frame.width, frame.height, frame.draw_count), (4, 3, 1));
            assert_eq!(frame.backend, Some(GraphicsBackendId::SoftwareReference));
            assert_eq!(
                frame.rgba,
                expected_rgba(sequence, *input, [0x4a, 0x5f, 0x69][index])
            );
        }
        assert_journal(&state, inputs);
    }
}

fn check_saved_replay_clock(backend: GraphicsBackend) -> PersistentReport {
    let root = "authored-session-deterministic-clock";
    let bytes = fs::read(executable(root)).expect("read the deterministic-clock guest");
    let config =
        ApplicationConfig::single(format!("{root}.exe"), bytes, 0).with_graphics_backend(backend);
    let session = PersistentSession::new_with_replay_plan(config, b"0000000010\n21\r\n10\n")
        .expect("construct a clock session from the saved plan");
    check_clock_session(session, backend, &REPLAY_INPUTS)
}

#[test]
fn saved_replay_plan_uses_the_deterministic_guest_clock() {
    check_saved_replay_clock(GraphicsBackend::Reference);
}

#[test]
#[ignore = "requires a native Metal device"]
fn saved_replay_plan_uses_the_deterministic_guest_clock_on_native_metal() {
    check_saved_replay_clock(GraphicsBackend::Metal);
}

#[test]
fn saved_replay_plan_enforces_the_byte_and_record_limits() {
    let config = config("authored-session-package", GraphicsBackend::Reference);
    let maximum = b"4294967295\r\n".repeat(64);
    let session = PersistentSession::new_with_replay_plan(config.clone(), &maximum)
        .expect("accept exactly 64 maximum-width records");
    let state = session.state();
    let report = session.launch().expect("finish the full replay");
    assert_eq!(report.startup.exit_status, Some(0));
    assert_eq!(report.startup.open_handles, 0);
    assert_eq!(report.frame_count(), 64);
    assert_journal(&state, &[u32::MAX; 64]);

    const INVALID: &str = "expected one unsigned 32-bit decimal value followed by a newline";
    let mut invalid_last = b"1\n".repeat(64);
    invalid_last.extend_from_slice(b"-1\n");
    for (plan, diagnostic) in [
        (
            b"10\n21\n4294967296\n".to_vec(),
            format!("line 3: {INVALID}"),
        ),
        (b"10\n21".to_vec(), format!("line 2: {INVALID}")),
        (invalid_last, format!("line 65: {INVALID}")),
        (b"1\n".repeat(65), "line 65: at most 64 inputs".to_owned()),
        (vec![b'1'; 769], "exceeds 768 bytes".to_owned()),
    ] {
        let failure = PersistentSession::new_with_replay_plan(config.clone(), &plan)
            .err()
            .expect("reject the entire malformed plan before launch");
        assert_eq!(failure.phase, FailurePhase::Config);
        assert_eq!(failure.code, "persistent-replay-plan");
        assert_eq!(failure.message, diagnostic);
    }
}

#[test]
fn replay_clock_advances_for_each_input_and_is_independent_across_sessions() {
    let first = check_clock_replay(GraphicsBackend::Reference, &REPLAY_INPUTS);
    let second = check_clock_replay(GraphicsBackend::Reference, &REPLAY_INPUTS);
    assert_eq!(first.frames, second.frames);
    check_clock_replay(GraphicsBackend::Reference, &[]);
}

#[test]
#[ignore = "requires a native Metal device"]
fn replay_clock_matches_reference_on_native_metal() {
    let reference = check_clock_replay(GraphicsBackend::Reference, &REPLAY_INPUTS);
    let metal = check_clock_replay(GraphicsBackend::Metal, &REPLAY_INPUTS);
    for (reference, actual) in reference.frames.iter().zip(&metal.frames) {
        assert_eq!(reference.rgba, actual.rgba);
    }
}

fn feedback_session(backend: GraphicsBackend, replay: bool) -> PersistentReport {
    let config = config("authored-session-package", backend);
    let expected_backend = match backend {
        GraphicsBackend::Reference => GraphicsBackendId::SoftwareReference,
        GraphicsBackend::Metal => GraphicsBackendId::MetalNative,
        GraphicsBackend::None => unreachable!("feedback requires a graphics backend"),
    };
    let mut requests = 0;
    let callback = move |last: Option<&PersistentFrame>| {
        requests += 1;
        match (requests, last) {
            (1, None) => Ok(SessionRequest::Input(10)),
            (2, Some(frame)) => {
                assert_eq!(frame.sequence, 1);
                assert_eq!((frame.width, frame.height, frame.draw_count), (4, 3, 1));
                assert_eq!(frame.backend, Some(expected_backend));
                assert_eq!(frame.rgba, expected_rgba(1, 10, 74));
                // Reuse the value encoded by the guest's background pixel.
                Ok(SessionRequest::Input(u32::from(frame.rgba[4]) + 11))
            }
            (3, Some(frame)) => {
                assert_eq!(frame.sequence, 2);
                assert_eq!((frame.width, frame.height, frame.draw_count), (4, 3, 1));
                assert_eq!(frame.backend, Some(expected_backend));
                assert_eq!(frame.rgba, expected_rgba(2, 21, 95));
                assert_eq!(&frame.rgba[12..16], &[255, 0, 0, 255]);
                Ok(SessionRequest::Stop)
            }
            _ => Err("unexpected frame offered to the host callback".to_owned()),
        }
    };
    let session = if replay {
        PersistentSession::new_with_replay_input_callback(config, callback)
    } else {
        PersistentSession::new_with_input_callback(config, callback)
    }
    .expect("prepare the callback session");
    let state = session.state();
    let report = session
        .launch()
        .expect("run the original package with frame feedback");
    assert_eq!(report.startup.exit_status, Some(0));
    assert_eq!(report.startup.modules, 1);
    assert_eq!(report.startup.open_handles, 0);
    assert_eq!(report.frames.len(), 2);
    assert_eq!(report.frames[0].rgba, expected_rgba(1, 10, 74));
    assert_eq!(report.frames[1].rgba, expected_rgba(2, 21, 95));
    assert_journal(&state, &[10, 21]);
    if replay {
        assert_eq!(state.clock.now_filetime(), REPLAY_FILETIME + 320_000);
    }
    report
}

#[test]
fn callbacks_drive_the_original_package_from_validated_frames_and_replay() {
    let live = feedback_session(GraphicsBackend::Reference, false);
    let replay = feedback_session(GraphicsBackend::Reference, true);
    assert_eq!(live.frames, replay.frames);
    assert_eq!(
        replay.frames,
        feedback_session(GraphicsBackend::Reference, true).frames
    );
}

#[test]
#[ignore = "requires a native Metal device"]
fn frame_feedback_matches_reference_on_native_metal() {
    let reference = feedback_session(GraphicsBackend::Reference, true);
    let metal = feedback_session(GraphicsBackend::Metal, true);
    for (reference, actual) in reference.frames.iter().zip(&metal.frames) {
        assert_eq!(reference.rgba, actual.rgba);
    }
}

#[test]
fn a_callback_can_stop_before_the_first_frame() {
    let session = PersistentSession::new_with_replay_input_callback(
        config("authored-session-package", GraphicsBackend::Reference),
        |last: Option<&PersistentFrame>| {
            assert!(last.is_none());
            Ok(SessionRequest::Stop)
        },
    )
    .expect("prepare a Stop-only callback session");
    let state = session.state();
    let report = session.launch().expect("finish without a frame");
    assert!(report.frames.is_empty());
    assert_eq!(report.startup.exit_status, Some(0));
    assert_eq!(report.startup.open_handles, 0);
    assert_journal(&state, &[]);
    assert_eq!(state.clock.now_filetime(), REPLAY_FILETIME);
}

#[test]
fn a_callback_error_after_a_frame_stops_before_another_input() {
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::clone(&calls);
    let session = PersistentSession::new_with_replay_input_callback(
        config("authored-session-package", GraphicsBackend::Reference),
        move |last: Option<&PersistentFrame>| match (
            callback_calls.fetch_add(1, Ordering::Relaxed),
            last,
        ) {
            (0, None) => Ok(SessionRequest::Input(10)),
            (1, Some(frame)) if frame.sequence == 1 => Err("feedback rejected frame 1".to_owned()),
            _ => panic!("the callback was invoked at an unexpected boundary"),
        },
    )
    .expect("prepare a failing callback session");
    let state = session.state();
    let failure = session
        .launch()
        .expect_err("the callback rejects the first frame");
    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "persistent-session-abi");
    assert!(
        failure.message.contains("feedback rejected frame 1"),
        "{failure}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_journal(&state, &[10]);
    assert_eq!(state.clock.now_filetime(), REPLAY_FILETIME + 160_000);
}

#[test]
fn the_callback_can_stop_after_64_frames_but_cannot_pass_a_65th_input() {
    for stop in [true, false] {
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = Arc::clone(&calls);
        let session = PersistentSession::new_with_replay_input_callback(
            config("authored-session-package", GraphicsBackend::Reference),
            move |last: Option<&PersistentFrame>| {
                let calls = callback_calls.fetch_add(1, Ordering::Relaxed) as u64;
                assert_eq!(
                    last.map(|frame| frame.sequence),
                    (calls != 0).then_some(calls)
                );
                if stop && calls == MAX_FRAMES {
                    Ok(SessionRequest::Stop)
                } else {
                    Ok(SessionRequest::Input(10))
                }
            },
        )
        .expect("prepare a frame-limit callback session");
        let state = session.state();
        let outcome = session.launch();
        if stop {
            let report = outcome.expect("Stop is still accepted at the frame limit");
            assert_eq!(report.frame_count(), MAX_FRAMES);
            assert_eq!(report.startup.open_handles, 0);
        } else {
            let failure = outcome.expect_err("an extra Input is rejected at the limit");
            assert_eq!(failure.phase, FailurePhase::Execution);
            assert_eq!(failure.code, "persistent-session-abi");
            assert!(failure.message.contains("64 inputs"), "{failure}");
        }
        assert_eq!(calls.load(Ordering::Relaxed), MAX_FRAMES as usize + 1);
        assert_journal(&state, &[10; MAX_FRAMES as usize]);
        assert_eq!(
            state.clock.now_filetime(),
            REPLAY_FILETIME + MAX_FRAMES * 160_000
        );
    }
}

#[test]
fn the_original_package_keeps_companion_state_across_persistent_frames() {
    let inputs = [10, 21, 10];
    let (report, state) = run_reference("authored-session-package", &inputs);

    assert_eq!(report.frame_count(), 3);
    assert_eq!(
        report.startup.exit_reason,
        xenora_loader::ExitReason::ProcessExit(0)
    );
    assert_eq!(report.startup.exit_status, Some(0));
    assert_eq!(report.startup.open_handles, 0);
    assert_eq!(report.startup.graphics_backend, GraphicsBackend::Reference);
    assert!(
        report
            .startup
            .milestones
            .iter()
            .any(|milestone| matches!(milestone, xenora_xtre::Milestone::PackageShutdown { .. }))
    );

    for (index, (input, blue)) in [(10, 0x4a), (21, 0x5f), (10, 0x69)].iter().enumerate() {
        let frame = &report.frames[index];
        assert_eq!(frame.sequence, index as u64 + 1);
        assert_eq!(frame.width, 4);
        assert_eq!(frame.height, 3);
        assert_eq!(frame.draw_count, 1);
        assert_eq!(frame.backend, Some(GraphicsBackendId::SoftwareReference));
        assert_eq!(frame.rgba, expected_rgba(index as u8 + 1, *input, *blue));
    }

    assert_journal(&state, &inputs);
    let graphics = state.graphics.lock().expect("graphics context");
    let presentation = graphics
        .last_presentation
        .lock()
        .expect("last presentation");
    assert_eq!(presentation.frame_index, 3);
    assert_eq!(presentation.pixels, expected_rgba(3, 10, 0x69));
}

#[test]
fn persistent_launch_diagnostics_keep_frames_and_report_existing_counters() {
    let inputs = [10, 21];
    let (legacy, _) = run_reference("authored-session-package", &inputs);
    let inputs = PersistentInputs::new().inputs(inputs).stop();
    let session = PersistentSession::new(
        config("authored-session-package", GraphicsBackend::Reference),
        inputs,
    )
    .expect("prepare the persistent diagnostic launch");
    let (report, diagnostics) = session
        .launch_with_diagnostics()
        .expect("launch with diagnostics");

    assert_eq!(report.frames, legacy.frames);
    assert_eq!(report.startup.summary_json(), legacy.startup.summary_json());
    assert_eq!(
        diagnostics.entry_guest_steps,
        report.startup.instructions_executed
    );
    assert!(diagnostics.entry_guest_steps > 0);
    assert!(diagnostics.dbt.instructions_executed > 0);
    assert!(diagnostics.dbt.service_calls > 0);
    assert!(diagnostics.dbt.dbt_dispatches > 0);
}

#[test]
fn protocol_and_cleanup_violations_stop_before_a_successful_report() {
    for (root, expected) in [
        (
            "authored-session-missing-present",
            "XenoraSessionNextInput called out of sequence",
        ),
        (
            "authored-session-extra-present",
            "XenoraSessionPresent called without a pending input",
        ),
        (
            "authored-session-leak",
            "guest retained 1 open runtime handles",
        ),
    ] {
        let queue = PersistentInputs::new().input(10).stop();
        let failure = PersistentSession::new(config(root, GraphicsBackend::Reference), queue)
            .expect("create the persistent session")
            .launch()
            .expect_err("the guest violated the session contract");
        assert_eq!(failure.phase, FailurePhase::Execution);
        assert_eq!(failure.code, "persistent-session-abi");
        assert!(
            failure.message.contains(expected),
            "{root}: {}",
            failure.message
        );
    }
}

#[test]
fn a_retained_graphics_device_refuses_finish_after_a_valid_frame() {
    let root = "authored-session-retained-device";
    let bytes = fs::read(executable(root)).expect("read the retained-device guest");
    let config = ApplicationConfig::single(format!("{root}.exe"), bytes, 0)
        .with_graphics_backend(GraphicsBackend::Reference);
    let queue = PersistentInputs::new().input(10).stop();
    let session = PersistentSession::new(config, queue).expect("create the persistent session");
    let state = session.state();

    let failure = session
        .launch()
        .expect_err("a live device prevents a successful session report");
    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "persistent-session-abi");
    assert_eq!(failure.message, "guest retained 1 live graphics device(s)");
    assert_eq!(state.open_handle_count(), 0);
    assert_journal(&state, &[10]);

    let graphics = state.graphics.lock().expect("graphics context");
    let presentation = graphics
        .last_presentation
        .lock()
        .expect("last presentation");
    assert_eq!(presentation.frame_index, 1);
    assert_eq!(presentation.pixels, expected_rgba(1, 10, 0x3c));
}

#[test]
fn a_missing_stop_request_is_reported_instead_of_hanging() {
    let queue = PersistentInputs::new().input(10);
    let failure = PersistentSession::new(
        config("authored-session-package", GraphicsBackend::Reference),
        queue,
    )
    .expect("create the persistent session")
    .launch()
    .expect_err("the guest needs a stop request");
    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "persistent-session-abi");
    assert!(
        failure
            .message
            .contains("the guest requested another input after the stop request"),
        "{}",
        failure.message
    );
}

#[test]
fn input_plans_reject_requests_after_stop_before_launch() {
    let consumed = Cell::new(0);
    let values = [20, 21]
        .into_iter()
        .inspect(|_| consumed.set(consumed.get() + 1));
    let trailing = PersistentInputs::new().input(10).stop().inputs(values);
    assert_eq!(consumed.get(), 1);
    for queue in [
        PersistentInputs::new().input(10).stop().input(20),
        PersistentInputs::new().stop().stop(),
        trailing,
    ] {
        let failure = PersistentSession::new(
            config("authored-session-package", GraphicsBackend::Reference),
            queue,
        )
        .err()
        .expect("a request after Stop must fail during session construction");
        assert_eq!(failure.phase, FailurePhase::Config);
        assert_eq!(failure.code, "persistent-inputs");
        assert!(failure.message.contains("after Stop"));
    }
}

#[test]
fn cloning_an_input_plan_replays_frames_and_journal_independently() {
    let prefix = PersistentInputs::new().input(10);
    let replay = prefix.clone().inputs([21, 10]).stop();
    let alternate = prefix.input(10).stop().inputs([]);
    let run = |inputs| {
        let session = PersistentSession::new(
            config("authored-session-package", GraphicsBackend::Reference),
            inputs,
        )
        .expect("construct an independent session");
        let state = session.state();
        (session.launch().expect("finish the input replay"), state)
    };

    let (first, first_state) = run(replay.clone());
    let (second, second_state) = run(replay);
    let (third, third_state) = run(alternate);
    assert_eq!(first.frame_count(), 3);
    assert_eq!(first.frames, second.frames);
    assert_eq!(third.frame_count(), 2);
    assert_journal(&first_state, &[10, 21, 10]);
    assert_journal(&second_state, &[10, 21, 10]);
    assert_journal(&third_state, &[10, 10]);
}

#[test]
fn input_iterators_stop_at_the_first_request_over_the_limit() {
    let consumed = Cell::new(0);
    let values = (0..MAX_FRAMES + 4).map(|value| {
        consumed.set(consumed.get() + 1);
        value as u32
    });
    let excessive = PersistentInputs::new().inputs(values).stop();
    assert_eq!(consumed.get(), MAX_FRAMES + 1);
    let additional = [10]
        .into_iter()
        .inspect(|_| consumed.set(consumed.get() + 1));
    let excessive = excessive.inputs(additional);
    assert_eq!(consumed.get(), MAX_FRAMES + 1);
    let failure = PersistentSession::new(
        config("authored-session-package", GraphicsBackend::Reference),
        excessive,
    )
    .err()
    .expect("an oversized input plan must fail during session construction");
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "persistent-inputs");
    assert!(failure.message.contains(&MAX_FRAMES.to_string()));

    let limit = [10; MAX_FRAMES as usize];
    let (accepted, state) = run_reference("authored-session-package", &limit);
    assert_eq!(accepted.frame_count(), MAX_FRAMES);
    assert_journal(&state, &limit);
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_original_package_matches_reference_on_native_metal() {
    let inputs = [10, 21, 10];
    let queue = |values: &[u32]| {
        values
            .iter()
            .copied()
            .fold(PersistentInputs::new(), PersistentInputs::input)
            .stop()
    };

    let metal = PersistentSession::new(
        config("authored-session-package", GraphicsBackend::Metal),
        queue(&inputs),
    )
    .expect("native Metal persistent session")
    .launch()
    .expect("native Metal persistent run");
    let reference = run_reference("authored-session-package", &inputs).0;

    let visible = |frames: &[xenora_xtre::PersistentFrame]| {
        frames
            .iter()
            .map(|frame| {
                (
                    frame.sequence,
                    frame.width,
                    frame.height,
                    frame.draw_count,
                    frame.rgba.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(visible(&metal.frames), visible(&reference.frames));
    assert_eq!(metal.startup.exit_reason, reference.startup.exit_reason);
    assert_eq!(metal.startup.open_handles, 0);
    assert!(metal.frames.iter().all(|frame| {
        frame.backend == Some(GraphicsBackendId::MetalNative)
            && frame.width == 4
            && frame.height == 3
    }));
}
