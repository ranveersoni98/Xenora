// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE guests verify the environment of an ordinary, packaged, or
//! persistent XTRE launch.

use xenora_loader::ExitReason;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, GraphicsBackend, PersistentInputs, PersistentSession,
    RuntimeSession, STORAGE_SCOPE_ENV, StartupReport,
};

const ORDINARY: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-environment/xtre-startup-environment.exe");
const PERSISTENT: &[u8] = include_bytes!(
    "../../../fixtures/pe/xtre-startup-environment/xtre-startup-environment-persistent.exe"
);
const COMPANION: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");
const TAG: &str = "XtRe_UnIcOdE";
const SCOPE: &str = "env-scope";
const VARIABLES: &[(&str, &str)] = &[(TAG, "Δ🚀"), ("XTRE_EMPTY", "")];

fn config() -> ApplicationConfig {
    ApplicationConfig::single("xtre-startup-environment.exe", ORDINARY, 0).with_storage_scope(SCOPE)
}

fn assert_clean_exit(report: &StartupReport) {
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(report.exit_status, Some(0));
    assert_eq!(report.open_handles, 0);
    assert!(report.standard_output.is_empty());
    assert!(report.standard_error.is_empty());
}

#[test]
fn ordinary_and_packaged_guests_receive_only_their_startup_environment() {
    let ordinary = RuntimeSession::new(config())
        .expect("prepare the ordinary session")
        .with_startup_environment(VARIABLES)
        .expect("admit the ordinary startup environment");
    let ordinary_state = ordinary.state();
    let package = RuntimeSession::new(config().with_module("xenora_math.dll", COMPANION))
        .expect("prepare the package session")
        .with_startup_environment(VARIABLES)
        .expect("admit the package startup environment");
    let package_state = package.state();

    let report = ordinary.launch().expect("launch the original PE");
    assert_clean_exit(&report);
    assert_eq!(report.modules, 0);
    assert_eq!(
        ordinary_state.environment_variable_value(TAG).as_deref(),
        Some("changed")
    );
    assert_eq!(
        package_state.environment_variable_value(TAG).as_deref(),
        Some("Δ🚀")
    );

    let report = package.launch().expect("launch the original package");
    assert_clean_exit(&report);
    assert_eq!(report.modules, 1);
    assert_eq!(
        package_state.environment_variable_value(TAG).as_deref(),
        Some("changed")
    );

    let fresh = RuntimeSession::new(config()).expect("prepare a fresh session");
    let fresh_state = fresh.state();
    assert_eq!(fresh_state.environment_variable_value(TAG), None);
    assert_eq!(fresh_state.environment_variable_value("XTRE_EMPTY"), None);
    assert_eq!(fresh_state.environment_variable_value("PATH"), None);
    assert_eq!(
        fresh_state
            .environment_variable_value(STORAGE_SCOPE_ENV)
            .as_deref(),
        Some(SCOPE)
    );
}

#[test]
fn persistent_replay_receives_a_fresh_startup_environment() {
    let config =
        ApplicationConfig::single("xtre-startup-environment-persistent.exe", PERSISTENT, 0)
            .with_storage_scope(SCOPE)
            .with_graphics_backend(GraphicsBackend::Reference);
    let plan = PersistentInputs::new().stop();
    for _ in 0..2 {
        let session = PersistentSession::new_with_replay_clock(config.clone(), plan.clone())
            .expect("prepare the persistent replay")
            .with_startup_environment(VARIABLES)
            .expect("admit the replay startup environment");
        let report = session.launch().expect("launch the original persistent PE");
        assert_clean_exit(&report.startup);
        assert!(report.frames.is_empty());
    }
}

#[test]
fn invalid_late_entries_do_not_apply_any_of_the_batch() {
    let oversized_value = "🚀".repeat(16_384);
    for invalid in [
        ("", "value"),
        ("a=b", "value"),
        ("a\0b", "value"),
        ("name", "a\0b"),
        ("xenora_storage_scope", "override"),
        ("large", oversized_value.as_str()),
        (oversized_value.as_str(), "value"),
    ] {
        let session = RuntimeSession::new(config()).expect("prepare the session");
        let state = session.state();
        let failure = session
            .with_startup_environment(&[("EARLIER", "must not appear"), invalid])
            .err()
            .expect("refuse the invalid batch");
        assert_eq!(failure.phase, FailurePhase::Config);
        assert_eq!(failure.code, "startup-environment");
        assert_eq!(state.environment_variable_value("EARLIER"), None);
        assert_eq!(state.environment_variable_value("name"), None);
        assert_eq!(
            state
                .environment_variable_value(STORAGE_SCOPE_ENV)
                .as_deref(),
            Some(SCOPE)
        );
    }
}

#[test]
fn environment_values_use_utf16_units_and_the_last_value_wins() {
    let max_value = "🚀".repeat(16_383) + "x";
    let session = RuntimeSession::new(config())
        .expect("prepare the session")
        .with_startup_environment(&[
            ("Δ_Name", "first"),
            ("Δ_nAME", "last"),
            ("δ_name", "distinct"),
            ("MAX", max_value.as_str()),
            ("EMPTY", ""),
        ])
        .expect("accept mixed case, Unicode, empty and exact-limit values");
    let state = session.state();
    assert_eq!(
        state.environment_variable_value("Δ_NAME").as_deref(),
        Some("last")
    );
    assert_eq!(
        state.environment_variable_value("δ_NAME").as_deref(),
        Some("distinct")
    );
    assert_eq!(
        state.environment_variable_value("MAX").as_deref(),
        Some(max_value.as_str())
    );
    assert_eq!(
        state.environment_variable_value("EMPTY").as_deref(),
        Some("")
    );
    assert!(
        state
            .environment_block_entries()
            .iter()
            .any(|(name, value)| { name == "Δ_Name" && value == "last" })
    );
}

#[test]
fn entry_limits_cover_submitted_and_already_configured_variables() {
    let session = RuntimeSession::new(config()).expect("prepare the session");
    let state = session.state();
    let oversized_batch = vec![("REPEATED", "value"); 257];
    let failure = session
        .with_startup_environment(&oversized_batch)
        .err()
        .expect("refuse more than 256 input pairs even when keys repeat");
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "startup-environment");
    assert_eq!(state.environment_variable_value("REPEATED"), None);

    let names: Vec<_> = (0..255).map(|index| format!("GUEST_VAR_{index}")).collect();
    let batch: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), "initial"))
        .collect();
    let session = RuntimeSession::new(config())
        .expect("prepare the session")
        .with_startup_environment(&batch)
        .expect("admit 255 variables alongside the reserved storage scope");
    let state = session.state();
    let failure = session
        .with_startup_environment(&[("guest_var_0", "changed"), ("OVERFLOW", "value")])
        .err()
        .expect("refuse a batch that would exceed the final entry limit");
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "startup-environment");
    assert_eq!(state.environment_block_entries().len(), 256);
    assert_eq!(
        state.environment_variable_value("guest_var_0").as_deref(),
        Some("initial")
    );
    assert_eq!(state.environment_variable_value("OVERFLOW"), None);
}

#[test]
fn environment_block_limit_includes_separators_and_terminators() {
    let large = "x".repeat(32_764);
    // Sixteen entries contribute 32,767 units apiece including their names,
    // separators, and terminators. A final 15-unit entry and the block NUL
    // bring the block to exactly 512 Ki UTF-16 units.
    let names = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
    ];
    let mut batch: Vec<_> = names
        .into_iter()
        .map(|name| (name, large.as_str()))
        .collect();
    batch.push(("q", "123456789012"));

    let config = ApplicationConfig::single("xtre-startup-environment.exe", ORDINARY, 0);
    let session = RuntimeSession::new(config)
        .expect("prepare a session without a storage scope")
        .with_startup_environment(&batch)
        .expect("admit the exact block size limit");
    let state = session.state();
    let failure = session
        .with_startup_environment(&[("Q", "1234567890123")])
        .err()
        .expect("refuse a block larger than 1 MiB by one UTF-16 unit");
    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "startup-environment");
    assert_eq!(
        state.environment_variable_value("q").as_deref(),
        Some("123456789012")
    );
}
