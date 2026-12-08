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

        let compat = report.compatibility_report_json();
        assert!(compat.contains(r#""schema_version":1"#), "{compat}");
        assert!(
            compat.contains(r#""kind":"session_compatibility_report""#),
            "{compat}"
        );
        assert!(compat.contains(r#""source":"xtre""#), "{compat}");
        assert!(compat.contains(r#""status":"completed""#), "{compat}");
        assert!(compat.contains(r#""graphics_backend":"none""#), "{compat}");
        assert!(
            compat.contains(r#""category":"runtime_initialization","state":"observed_completed""#),
            "{compat}"
        );
        assert!(
            compat.contains(r#""category":"cpu_execution","state":"observed_completed""#),
            "{compat}"
        );
        assert!(compat.contains(r#""open_handles":0"#), "{compat}");
        assert!(
            compat.contains(r#""category":"graphics_submission","state":"unsupported""#),
            "{compat}"
        );
        assert!(
            compat.contains(r#""category":"frame_presentation","state":"unsupported""#),
            "{compat}"
        );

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
fn launch_diagnostics_report_existing_counters_for_single_and_packaged_pe() {
    for config in [startup_config(0), package_config(CHAIN)] {
        let legacy = run(config.clone()).expect("launch through the existing API");
        let (report, diagnostics) = RuntimeSession::new(config)
            .expect("prepare the diagnostic launch")
            .launch_with_diagnostics()
            .expect("launch with diagnostics");

        assert_eq!(report.summary_json(), legacy.summary_json());
        assert_eq!(
            report.compatibility_report_json(),
            legacy.compatibility_report_json()
        );
        assert_eq!(diagnostics.entry_guest_steps, report.instructions_executed);
        assert!(diagnostics.entry_guest_steps > 0);
        assert!(diagnostics.dbt.instructions_executed > 0);
        assert!(diagnostics.dbt.native_bytes_emitted > 0);
        assert!(diagnostics.dbt.dbt_dispatches > 0);
        assert!(diagnostics.dbt.service_calls > 0);
    }
}

#[test]
fn package_reports_entry_failure_before_detach_failure() {
    let output = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("xtre-package-detach-{}", std::process::id()));
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/package-tls-detach-failure/build.sh");
    let build = std::process::Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("run the authored package fixture builder");
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let executable = std::fs::read(output.join("root.exe")).expect("read the entry image");
    let clean_provider = std::fs::read(output.join("0/provider.dll")).expect("read clean provider");
    let faulty_provider =
        std::fs::read(output.join("1/provider.dll")).expect("read faulty provider");
    let exiting_provider =
        std::fs::read(output.join("2/provider.dll")).expect("read provider that exits on detach");
    std::fs::remove_dir_all(&output).expect("remove built fixture images");

    let config = |provider: Vec<u8>, expected| {
        let mut config = ApplicationConfig::single("root.exe", executable.clone(), expected)
            .with_module("provider.dll", provider);
        config.layout.image_base = 0x1_5000_0000;
        config
    };

    let report = run(config(clean_provider, 42)).expect("detach completed");
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(42));
    assert!(
        report
            .milestones
            .iter()
            .any(|milestone| matches!(milestone, Milestone::PackageShutdown { records: 4 }))
    );

    let failure = run(config(faulty_provider.clone(), 0)).expect_err("entry and detach both fail");
    assert_eq!(failure.phase, FailurePhase::Execution);
    assert_eq!(failure.code, "unexpected-exit");
    assert!(
        failure
            .message
            .contains("guest process exited with status 42")
    );

    let failure = run(config(faulty_provider, 42)).expect_err("detach fault");
    assert_eq!(failure.phase, FailurePhase::Shutdown);
    assert_eq!(failure.code, "module-detach");
    assert!(failure.message.contains("provider.dll"));
    assert!(failure.message.contains("TlsDetach { callback_index: 1 }"));
    assert!(failure.message.contains("MemoryFault"));

    let failure = run(config(exiting_provider, 42)).expect_err("process exit during detach");
    assert_eq!(failure.phase, FailurePhase::Shutdown);
    assert_eq!(failure.code, "module-detach");
    assert!(failure.message.contains("provider.dll"));
    assert!(failure.message.contains("TlsDetach { callback_index: 1 }"));
    // The process retains its first exit code, but an exit during TLS detach is a failure.
    assert!(failure.message.contains("ProcessExit(42)"), "{failure:?}");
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

fn assert_layout_rejected(config: ApplicationConfig) {
    let failure = RuntimeSession::new(config)
        .err()
        .expect("overlapping or overflowing regions must be refused before session creation");
    assert_eq!(failure.phase, FailurePhase::Config, "{failure}");
    assert_eq!(failure.code, "invalid-field");
}

#[test]
fn guest_layout_rejects_tls_array_in_stack() {
    let mut config = startup_config(0);
    config.layout.tls_base = config.layout.stack_top - 0x10000;
    assert_layout_rejected(config);
}

#[test]
fn guest_layout_rejects_teb_in_stack() {
    let mut config = package_config(CHAIN);
    config.layout.tls_base = config.layout.stack_top - 0x12000;
    assert_layout_rejected(config);
}

#[test]
fn guest_layout_rejects_teb_in_image_arena() {
    let mut config = startup_config(0);
    config.layout.tls_base = config.layout.image_base - 0x10000;
    assert_layout_rejected(config);
}

#[test]
fn guest_layout_rejects_teb_overflow() {
    let mut config = startup_config(0);
    // The TLS array and TEB start fit, but the TEB end does not.
    config.layout.tls_base = u64::MAX - 0x10fff;
    assert_layout_rejected(config);
}

#[test]
fn guest_layout_preserves_the_stack_and_tls_error_fields() {
    let mut stack = startup_config(0);
    stack.layout.stack_top = 0x1000;
    assert_eq!(stack.validate().unwrap_err().field, "layout.stack_top");

    let mut tls = startup_config(0);
    tls.layout.tls_base = u64::MAX - 7;
    assert_eq!(tls.validate().unwrap_err().field, "layout.tls_base");
}

#[test]
fn guest_layout_checks_the_rounded_executable_stack_reserve() {
    let mut config = startup_config(0);
    let pe_offset = u32::from_le_bytes(config.image[0x3c..0x40].try_into().unwrap()) as usize;
    let reserve_offset = pe_offset + 24 + 72;
    config.image[reserve_offset..reserve_offset + 8].copy_from_slice(&0x18000_u64.to_le_bytes());
    // This TEB is below the unrounded reserve and inside the rounded 128 KiB stack.
    config.layout.tls_base = config.layout.stack_top - 0x2d000;
    assert_layout_rejected(config.clone());
    config.layout.tls_base = config.layout.stack_top - 0x20000 - 0x12000;
    let report = run(config).expect("a TEB ending at the bottom of the rounded stack may touch");
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn guest_layout_accepts_a_teb_adjacent_to_the_actual_stack() {
    let mut single = startup_config(0);
    // The original single executable declares a 1 MiB reserve.
    single.layout.tls_base = single.layout.stack_top - 0x100000 - 0x12000;
    let single = run(single).expect("single-image stack and TEB may touch");
    assert_eq!(single.exit_reason, ExitReason::ProcessExit(0));

    let mut package = package_config(CHAIN);
    // The package uses a fixed 64 KiB stack despite the original executable's
    // 1 MiB reserve.
    package.layout.tls_base = package.layout.stack_top - 0x10000 - 0x12000;
    let package = run(package).expect("package stack and TEB may touch");
    assert_eq!(package.exit_reason, ExitReason::ProcessExit(70));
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
