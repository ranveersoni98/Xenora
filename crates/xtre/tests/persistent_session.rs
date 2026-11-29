// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent-session acceptance over the original authored PE package.
//!
//! The guest is the existing `fixtures/pe/authored-session` program. It drives
//! the same `XenoraSessionNextInput`, `XenoraSessionPresent` and
//! `XenoraSessionFinish` ABI that the CLI uses, but XTRE supplies inputs from
//! memory instead of a supervisor pipe.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use xenora_loader::graphics::GraphicsBackendId;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, GraphicsBackend, PersistentInputs, PersistentReport,
    PersistentSession,
};

const JOURNAL: &str = r"C:\authored-session.bin";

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
    let queue = inputs
        .iter()
        .copied()
        .fold(PersistentInputs::new(), PersistentInputs::input)
        .stop();
    let session = PersistentSession::new(config(root, GraphicsBackend::Reference), queue)
        .expect("create the persistent session");
    let state = session.state();
    let report = session.launch().expect("run the persistent session");
    (report, state)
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
