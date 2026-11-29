// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/crt-secure-time/crt-secure-time.exe");
const DEFAULT_IMAGE: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-secure-time/crt-secure-time-default.exe");
const TIME_API: &str = "api-ms-win-crt-time-l1-1-0.dll";
const UCRT: &str = "ucrtbase.dll";
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

fn runtime() -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    (state, registry)
}

fn run(image: &[u8]) -> xenora_loader::startup::StartupResult {
    let (_, registry) = runtime();
    run_synthetic_startup(image, LAYOUT, registry, 100_000).unwrap()
}

fn import_modules(image: &[u8], symbol: &str) -> Vec<String> {
    let probe = probe_pe_bytes(image, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let name = ImportName::Name(symbol.into());
    let mut modules: Vec<_> = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == name)
        .map(|entry| entry.dll.clone())
        .collect();
    modules.sort_unstable();
    modules
}

#[test]
fn original_guest_checks_secure_time_calendar_bounds_sentinels_errno_and_callbacks() {
    for symbol in ["_gmtime64_s", "_localtime64_s"] {
        assert_eq!(
            import_modules(IMAGE, symbol),
            vec![TIME_API.to_owned(), UCRT.to_owned()],
            "{symbol}"
        );
    }

    let (_, registry) = runtime();
    for symbol in ["_gmtime64_s", "_localtime64_s"] {
        let name = ImportName::Name(symbol.into());
        let canonical = registry.resolve(UCRT, &name).unwrap();
        assert_eq!(canonical.status, ServiceStatus::Partial, "{symbol}");
        assert!(
            std::ptr::eq(registry.resolve(TIME_API, &name).unwrap(), canonical),
            "{symbol}: API-set route does not resolve to the canonical service"
        );
    }

    let result = run(IMAGE);
    assert_eq!(result.bound_imports, 7);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "a nonzero guest exit code identifies the fixture source line"
    );
}

#[test]
fn secure_time_default_invalid_parameter_control_terminates_the_process() {
    assert_eq!(import_modules(DEFAULT_IMAGE, "_gmtime64_s"), [TIME_API]);
    let result = run(DEFAULT_IMAGE);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0xc000_0417)
    );
}
