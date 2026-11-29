// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance coverage for XTRE's scoped synthetic storage.
//!
//! The original fixture is built by `fixtures/pe/build-xtre-storage.sh`. It
//! reads the host-supplied scope from the guest environment, creates one
//! directory on the session's synthetic `C:` drive, and writes and rereads a
//! journal through the existing UCRT file services. The host checks the
//! resulting file through `ServicesState`; no host path is ever exposed.

use xenora_loader::ExitReason;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, MAX_STORAGE_SCOPE, Milestone, RuntimeSession,
    STORAGE_SCOPE_ENV, run,
};

const STORAGE: &[u8] = include_bytes!("../../../fixtures/pe/xtre-storage.exe");
const JOURNAL: &[u8] = b"xtre-storage-ok!";

fn storage_config(scope: Option<&str>) -> ApplicationConfig {
    let config = ApplicationConfig::single("xtre-storage.exe", STORAGE.to_vec(), 0);
    match scope {
        Some(scope) => config.with_storage_scope(scope),
        None => config,
    }
}

fn journal_path(scope: &str) -> String {
    format!("C:\\xtre-storage-{scope}\\journal")
}

#[test]
fn scoped_storage_is_written_read_back_and_isolated_between_sessions() {
    let alpha = RuntimeSession::new(storage_config(Some("alpha"))).expect("alpha session");
    let alpha_state = alpha.state();
    let alpha_report = alpha.launch().expect("alpha launch");

    assert_eq!(alpha_report.storage_scope.as_deref(), Some("alpha"));
    assert_eq!(alpha_report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(alpha_report.exit_status, Some(0));
    assert_eq!(alpha_report.open_handles, 0);
    // GetEnvironmentVariableA and ExitProcess from kernel32, plus _mkdir,
    // _open, _write, _read and _close from ucrtbase.
    assert_eq!(alpha_report.bound_imports, 7);
    assert_eq!(
        alpha_state
            .environment_variable_value(STORAGE_SCOPE_ENV)
            .as_deref(),
        Some("alpha")
    );
    assert_eq!(
        alpha_state.file_contents(&journal_path("alpha")).as_deref(),
        Some(JOURNAL)
    );
    assert_eq!(alpha_state.file_contents(&journal_path("beta")), None);
    assert!(alpha_report.milestones.iter().any(|milestone| {
        matches!(
            milestone,
            Milestone::StorageScopePrepared { scope } if scope == "alpha"
        )
    }));
    assert!(
        alpha_report
            .summary_json()
            .contains("\"storage_scope\":\"alpha\"")
    );

    let beta = RuntimeSession::new(storage_config(Some("beta"))).expect("beta session");
    let beta_state = beta.state();
    let beta_report = beta.launch().expect("beta launch");

    assert_eq!(beta_report.storage_scope.as_deref(), Some("beta"));
    assert_eq!(beta_report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(
        beta_state.file_contents(&journal_path("beta")).as_deref(),
        Some(JOURNAL)
    );
    assert_eq!(beta_state.file_contents(&journal_path("alpha")), None);
    assert_eq!(
        alpha_state
            .environment_variable_value(STORAGE_SCOPE_ENV)
            .as_deref(),
        Some("alpha"),
        "the first session's environment must not change"
    );
    assert_eq!(
        alpha_state.file_contents(&journal_path("alpha")).as_deref(),
        Some(JOURNAL),
        "the first session's drive must not change"
    );
}

#[test]
fn the_maximum_length_scope_is_accepted_and_used() {
    let scope = "a".repeat(MAX_STORAGE_SCOPE);
    let session = RuntimeSession::new(storage_config(Some(&scope))).expect("maximum-length scope");
    let state = session.state();
    let report = session.launch().expect("maximum-length scope launch");

    assert_eq!(report.storage_scope.as_deref(), Some(scope.as_str()));
    assert_eq!(
        state.file_contents(&journal_path(&scope)).as_deref(),
        Some(JOURNAL)
    );
}

#[test]
fn a_missing_scope_stops_the_fixture_before_it_creates_storage() {
    let failure = run(storage_config(None)).expect_err("the fixture requires a scope");

    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "unexpected-exit");
    assert!(failure.message.contains("status 40"));
}

#[test]
fn invalid_scopes_are_refused_before_a_session_is_created() {
    for scope in ["", "bad/scope", "bad scope", "dot.name", &"a".repeat(65)] {
        let failure = match RuntimeSession::new(storage_config(Some(scope))) {
            Ok(_) => panic!("scope {scope:?} must be refused"),
            Err(failure) => failure,
        };
        assert_eq!(failure.phase, FailurePhase::Config, "scope {scope:?}");
        assert_eq!(failure.code, "invalid-field", "scope {scope:?}");
        assert!(
            failure.message.contains("storage_scope"),
            "scope {scope:?}: {}",
            failure.message
        );
    }
}
