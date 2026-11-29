// SPDX-License-Identifier: GPL-3.0-or-later

//! Original Win64 guests verify host-supplied command lines and guest stdin
//! after ordinary, packaged, and persistent XTRE startup.

use xenora_loader::ExitReason;
use xenora_loader::services::MAX_PROGRAM_ARGUMENT_BYTES;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, FirstFailure, GraphicsBackend, MAX_STANDARD_INPUT_BYTES,
    Milestone, PersistentInputs, PersistentSession, RuntimeSession, StartupInputs, StartupReport,
};

const ROOT: &str = "Boot guest.exe";
const DEFAULT_INPUTS: u32 = 80;
const EMPTY_STDIN: u32 = 81;
const ORDINARY: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-inputs/xtre-startup-inputs.exe");
const PERSISTENT: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-inputs/xtre-startup-inputs-persistent.exe");
const COMPANION: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");

fn startup_inputs() -> StartupInputs {
    StartupInputs {
        arguments: ["two words", "", "say\"hello", "Δ🚀"]
            .map(str::to_owned)
            .into(),
        standard_input: vec![0x41, 0, 0x0d, 0x0a, 0xff, 0x0d, 0x42, 0x0a],
    }
}

fn config() -> ApplicationConfig {
    ApplicationConfig::single(ROOT, ORDINARY, 0)
}

fn assert_clean_exit(report: &StartupReport) {
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(report.exit_status, Some(0));
    assert_eq!(report.open_handles, 0);
    assert_eq!(report.standard_output, b"");
    assert_eq!(report.standard_error, b"");
}

#[test]
fn ordinary_and_packaged_launches_receive_host_startup_inputs() {
    let mut inputs = startup_inputs();
    let ordinary = RuntimeSession::new(config())
        .expect("prepare an ordinary session")
        .with_startup_inputs(&inputs)
        .expect("admit ordinary startup inputs");
    let package = RuntimeSession::new(config().with_module("xenora_math.dll", COMPANION))
        .expect("prepare an explicit package")
        .with_startup_inputs(&inputs)
        .expect("admit package startup inputs");
    inputs.arguments.clear();
    inputs.standard_input.clear();

    let ordinary = ordinary.launch().expect("run the original startup guest");
    assert_clean_exit(&ordinary);
    assert_eq!(ordinary.modules, 0);

    let package = package
        .launch()
        .expect("run the original guest in a package");
    assert_clean_exit(&package);
    assert_eq!(package.modules, 1);
    assert!(package.milestones.iter().any(
        |milestone| matches!(milestone, Milestone::PackageInitialized { records } if *records > 0)
    ));
    assert!(package.milestones.iter().any(
        |milestone| matches!(milestone, Milestone::PackageShutdown { records } if *records > 0)
    ));
}

#[test]
fn persistent_replay_launches_receive_fresh_startup_inputs() {
    let config = ApplicationConfig::single(ROOT, PERSISTENT, 0)
        .with_graphics_backend(GraphicsBackend::Reference);
    let plan = PersistentInputs::new().stop();
    let inputs = startup_inputs();
    let first_replay = PersistentSession::new_with_replay_clock(config.clone(), plan.clone())
        .expect("prepare a replay session");
    let second_replay = PersistentSession::new_with_replay_clock(config, plan)
        .expect("prepare an independent replay session");

    for session in [first_replay, second_replay] {
        let report = session
            .with_startup_inputs(&inputs)
            .expect("admit persistent startup inputs")
            .launch()
            .expect("run the original persistent startup guest");
        assert!(
            report.frames.is_empty(),
            "the plan sends Stop before any input"
        );
        assert_clean_exit(&report.startup);
    }
}

#[test]
fn omitting_startup_inputs_keeps_the_default_command_line_and_eof() {
    // The original guest assigns stable exits to these two input profiles.
    let default = RuntimeSession::new(ApplicationConfig::single(ROOT, ORDINARY, DEFAULT_INPUTS))
        .expect("prepare a session without supplied startup inputs")
        .launch()
        .expect("the original guest verifies the default command line and EOF");
    assert_eq!(default.exit_reason, ExitReason::ProcessExit(DEFAULT_INPUTS));

    let empty_stdin = StartupInputs {
        standard_input: Vec::new(),
        ..startup_inputs()
    };
    let report = RuntimeSession::new(ApplicationConfig::single(ROOT, ORDINARY, EMPTY_STDIN))
        .expect("prepare a session")
        .with_startup_inputs(&empty_stdin)
        .expect("admit empty stdin")
        .launch()
        .expect("the original guest detects immediate EOF");
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(EMPTY_STDIN));
}

fn rejected_input(inputs: &StartupInputs) -> FirstFailure {
    RuntimeSession::new(config())
        .expect("prepare a valid session")
        .with_startup_inputs(inputs)
        .err()
        .expect("invalid startup inputs must fail before guest launch")
}

#[test]
fn startup_input_limits_include_raw_and_quoted_arguments_and_raw_stdin() {
    let mut inputs = StartupInputs {
        arguments: vec!["embedded\0nul".to_owned()],
        ..StartupInputs::default()
    };
    let failure = rejected_input(&inputs);
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "program-arguments");

    // The multibyte argument reaches the raw budget but leaves quoted UTF-16
    // room. Count both the implicit argv[0] and the argument's terminator.
    let available = MAX_PROGRAM_ARGUMENT_BYTES - ROOT.len() - 2;
    let edge = "é".repeat(available / 2) + &"a".repeat(available % 2);
    inputs.arguments = vec![edge];
    RuntimeSession::new(config())
        .expect("prepare a valid session")
        .with_startup_inputs(&inputs)
        .expect("accept the exact raw argument budget");
    inputs.arguments[0].push('a');
    let failure = rejected_input(&inputs);
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "program-arguments");

    // ASCII quote escapes alone cross the separate UTF-16 budget.
    inputs.arguments = vec!["\"".repeat(MAX_PROGRAM_ARGUMENT_BYTES / 2)];
    assert!(ROOT.len() + inputs.arguments[0].len() + 2 < MAX_PROGRAM_ARGUMENT_BYTES);
    let failure = rejected_input(&inputs);
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "program-arguments");

    inputs.arguments.clear();
    // A pair collapses to LF, so checking the processed bytes would admit
    // the oversized input after one more byte.
    inputs.standard_input = b"\r\n".repeat(MAX_STANDARD_INPUT_BYTES / 2);
    RuntimeSession::new(config())
        .expect("prepare a valid session")
        .with_startup_inputs(&inputs)
        .expect("accept the exact raw stdin budget");
    inputs.standard_input.push(b'\r');
    let failure = rejected_input(&inputs);
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "standard-input");
}
