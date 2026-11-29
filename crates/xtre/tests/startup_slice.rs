// SPDX-License-Identifier: GPL-3.0-or-later

//! Executable acceptance fixture for the first unified XTRE startup slice.
//!
//! The single-image fixture is original C++ built by
//! `fixtures/pe/build-xtre-startup.sh`. It binds the opt-in synthetic Gaming
//! Runtime lifecycle and the public XAsync provider protocol, then exits with
//! the first failed check. The package case reuses the existing original
//! multi-DLL fixture so module lifecycle work is exercised through the
//! existing loader rather than reimplemented here.

use xenora_loader::ExitReason;
use xenora_xtre::{ApplicationConfig, FailurePhase, Milestone, ModuleImage, RuntimeSession, run};

const STARTUP: &[u8] = include_bytes!("../../../fixtures/pe/xtre-startup.exe");
const CONSUMER: &[u8] = include_bytes!("../../../fixtures/pe/multidll/multidll-consumer.exe");
const CHAIN: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll");
const CHAIN_NO_QUAD: &[u8] =
    include_bytes!("../../../fixtures/pe/multidll/xenora_chain_no_quad.dll");
const MATH: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");

fn startup_config(expected_exit: u32) -> ApplicationConfig {
    let mut config = ApplicationConfig::single("xtre-startup.exe", STARTUP.to_vec(), expected_exit);
    config.gaming_runtime = true;
    config
}

fn package_config(chain: &'static [u8]) -> ApplicationConfig {
    let mut config = ApplicationConfig::single("multidll-consumer.exe", CONSUMER.to_vec(), 70);
    config.layout.image_base = 0x1_0000_0000;
    config.modules = vec![
        ModuleImage {
            file_name: "xenora_chain.dll".into(),
            bytes: chain.to_vec(),
        },
        ModuleImage {
            file_name: "xenora_math.dll".into(),
            bytes: MATH.to_vec(),
        },
    ];
    config
}

fn kinds(report: &xenora_xtre::StartupReport) -> Vec<&'static str> {
    report.milestones.iter().map(Milestone::kind).collect()
}

#[test]
fn unified_startup_reports_ordered_milestones_and_repeats_in_isolation() {
    for attempt in 0..2 {
        let report =
            run(startup_config(0)).unwrap_or_else(|failure| panic!("attempt {attempt}: {failure}"));

        assert_eq!(report.application, "xtre-startup.exe");
        assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(report.exit_status, Some(0));
        assert_eq!(report.open_handles, 0);
        // The fixture's PE import table declares ten xgameruntime.dll entries
        // and kernel32!ExitProcess; all eleven must bind before entry.
        assert_eq!(report.bound_imports, 11);
        assert_eq!(report.standard_output, b"");
        assert_eq!(report.standard_error, b"");
        assert!(report.gaming_runtime);

        let observed = kinds(&report);
        assert_eq!(observed[0], "config-validated");
        assert_eq!(observed[1], "services-prepared");
        for expected in [
            "parsed",
            "mapped",
            "relocated",
            "imports-bound",
            "tls-completed",
            "entering",
            "exited",
        ] {
            assert!(
                observed.contains(&expected),
                "missing {expected} in {observed:?}"
            );
        }
        let entered = observed
            .iter()
            .position(|kind| *kind == "entering")
            .expect("entry milestone");
        let exited = observed
            .iter()
            .position(|kind| *kind == "exited")
            .expect("exit milestone");
        assert!(entered < exited);

        let json = report.summary_json();
        assert!(json.contains("\"application\":\"xtre-startup.exe\""));
        assert!(json.contains("\"gaming_runtime\":true"));
        assert!(json.contains("\"exit_reason\":\"process-exit\""));
        assert!(json.contains("\"exit_status\":0"));
        assert!(json.contains("\"open_handles\":0"));

        // A fresh session must not inherit the earlier session's queue handle
        // or Gaming Runtime state. The fixture's close and reinitialize checks
        // would fail if either were shared.
        let state = RuntimeSession::new(startup_config(0))
            .expect("isolated session")
            .state();
        assert_eq!(state.open_handle_count(), 0);
    }
}

#[test]
fn multi_module_startup_uses_the_existing_package_lifecycle() {
    let report = run(package_config(CHAIN)).expect("original multi-DLL package starts");

    assert_eq!(report.exit_reason, ExitReason::ProcessExit(70));
    assert_eq!(report.exit_status, Some(70));
    assert_eq!(report.open_handles, 0);
    assert_eq!(report.modules, 2);
    assert_eq!(report.tls_callbacks, 1);
    // The original PE import tables declare nine entries: seven in the
    // consumer, two in the chain. Eight resolve to package exports and
    // kernel32!ExitProcess resolves to the standard host service.
    assert_eq!(report.bound_imports, 9);

    let observed = kinds(&report);
    assert!(observed.contains(&"package-initialized"));
    assert!(observed.contains(&"package-shutdown"));
    let initialized = observed
        .iter()
        .position(|kind| *kind == "package-initialized")
        .expect("package initialization milestone");
    let shutdown = observed
        .iter()
        .position(|kind| *kind == "package-shutdown")
        .expect("package shutdown milestone");
    assert!(initialized < shutdown);
}

#[test]
fn invalid_configuration_stops_before_a_session_is_created() {
    let failure = match RuntimeSession::new(ApplicationConfig::single("", Vec::new(), 0)) {
        Ok(_) => panic!("an empty image must be refused"),
        Err(failure) => failure,
    };

    assert_eq!(failure.phase, FailurePhase::Config);
    assert_eq!(failure.code, "invalid-field");
    assert!(failure.to_json().contains("\"phase\":\"config\""));
}

#[test]
fn an_unexpected_guest_exit_is_a_first_failure_not_a_success() {
    let failure = run(startup_config(99)).expect_err("the wrong exit status must fail");

    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "unexpected-exit");
    assert!(failure.message.contains("expected ProcessExit(99)"));
    assert!(failure.to_json().contains("\"code\":\"unexpected-exit\""));
}

#[test]
fn an_unresolved_package_import_stops_with_structured_diagnostics() {
    let failure = run(package_config(CHAIN_NO_QUAD))
        .expect_err("a missing package export must fail before guest entry");

    assert_eq!(failure.phase, FailurePhase::Imports);
    assert_eq!(failure.code, "unresolved-imports");
    assert!(failure.message.contains("unresolved"));
    assert!(failure.to_json().contains("\"phase\":\"imports\""));
}
