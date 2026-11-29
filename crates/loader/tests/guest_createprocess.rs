// SPDX-License-Identifier: GPL-3.0-or-later

//! Issue #1426: a hosted C program starts its child through `CreateProcessA`
//! in the compressor shape of busybox-w32's popen machinery. The parent
//! wires the child's standard input to the kernel handle of a file it
//! inspected and seeked back over, and the child's standard output to a
//! pipe it drains before it waits - so the deferred child must run as the
//! first pipe read arrives, its input must start where the seek left the
//! file object, and the status must reach the OpenProcess alias the wait
//! collects through. The second mode closes the original handle, reopens
//! the still-pending PID and waits before reading the pipe. Its exited PID
//! remains queryable through reopened and duplicated handles until the last
//! handle closes. Both modes require EOF after exit status 42. The wait-first
//! child also writes through stderr after closing stdout on their shared pipe.
//!
//! `tests/compat_fixtures/build-guest-createprocess.sh` builds
//! `tests/compat_fixtures/guest_createprocess.c` with the mingw-w64 C
//! runtime.
//!
//! The expected output is a literal written from the program's source: each
//! line is stated in the fixture next to the printf that produces it.
//! Nothing here is taken from a run. The test fails, and does not skip,
//! when the toolchain is missing.

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, StartupResult, run_synthetic_startup};

const BUDGET: usize = 20_000_000;

const EXPECTED_OUTPUT: &str = "guest cp: payload intact, status 42\r\n";

fn built() -> &'static PathBuf {
    static OUT: OnceLock<PathBuf> = OnceLock::new();
    OUT.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let build = Command::new("sh")
            .arg(root.join("tests/compat_fixtures/build-guest-createprocess.sh"))
            .current_dir(&root)
            .output()
            .expect("run tests/compat_fixtures/build-guest-createprocess.sh");
        assert!(
            build.status.success(),
            "the guest createprocess program did not build:\n{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        root.join("artifacts/guest-createprocess")
    })
}

fn run(mode: Option<&str>) -> (StartupResult, Arc<ServicesState>) {
    let bytes =
        std::fs::read(built().join("guest-createprocess.exe")).expect("read the guest program");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut arguments = vec!["guest-createprocess.exe"];
    if let Some(mode) = mode {
        arguments.push(mode);
    }
    state.set_program_arguments(&arguments).unwrap();
    state.set_spawn_image("guest-createprocess.exe", &bytes);
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let layout = StartupLayout {
        image_base: 0x2_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup(&bytes, layout, registry, BUDGET)
        .unwrap_or_else(|error| panic!("guest-createprocess: {error}"));
    (result, state)
}

fn output(state: &ServicesState) -> String {
    String::from_utf8(state.standard_output()).expect("ASCII output")
}

#[test]
fn a_createprocess_child_feeds_the_pipe_before_the_wait() {
    let (result, state) = run(None);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(output(&state), EXPECTED_OUTPUT);
}

#[test]
fn a_createprocess_alias_wait_starts_the_child_after_the_original_closes() {
    let (result, state) = run(Some("wait-first"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: alias waited first, payload intact, status 42\r\n"
    );
}

#[test]
fn a_rejected_createprocess_preserves_its_output_and_handle_capacity() {
    let (result, state) = run(Some("capacity"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: capacity recovered, payload intact, status 42\r\n"
    );
}

#[test]
fn invalid_createprocess_arguments_leave_enough_handles_for_a_valid_retry() {
    let (result, state) = run(Some("bad-arguments"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: invalid arguments rejected, payload intact, status 42\r\n"
    );
}

#[test]
fn an_explicit_environment_block_reaches_the_createprocess_child() {
    let (result, state) = run(Some("env"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: environment block intact, payload intact, status 42\r\n"
    );
}

#[test]
fn a_popen_shaped_fread_capture_runs_the_deferred_child() {
    let (result, state) = run(Some("popen"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: popen capture intact, status 42\r\n"
    );
}

#[test]
fn createprocess_environment_encoding_follows_the_creation_flag() {
    for (mode, status) in [
        ("env-matrix-aa", 42),
        ("env-matrix-au", 42),
        ("env-matrix-wa", 42),
        ("env-matrix-wu", 42),
        ("env-matrix-aun", 41),
        ("env-matrix-wan", 41),
    ] {
        let (result, state) = run(Some(mode));
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "{mode}"
        );
        assert_eq!(
            output(&state),
            format!("guest cp: environment status {status}\r\n"),
            "{mode}"
        );
        assert_eq!(state.open_handle_count(), 0, "{mode}");
    }
}

#[test]
fn createprocess_wide_preserves_a_quoted_unicode_argument() {
    let (result, state) = run(Some("wide"));
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "output so far:\n{}",
        output(&state)
    );
    assert_eq!(
        output(&state),
        "guest cp: UTF-16 argument intact, payload intact, status 42\r\n"
    );
}
