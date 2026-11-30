// SPDX-License-Identifier: GPL-3.0-or-later

//! Original guests exercise the UCRT floating-point rounding-mode services:
//! exact runtime API-set imports, all four modern mode values, preservation
//! and restoration of the rest of MXCSR, real changes in CVTSD2SI results,
//! invalid arguments without state change, and a fresh launch after a process
//! that ended in a non-default mode.

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, StartupResult, run_synthetic_startup};

const RUNTIME_API: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
const POSITIVE: &[u8] = include_bytes!("../../../fixtures/pe/crt-fp-rounding/crt-fp-rounding.exe");
const INVALID: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-fp-rounding/crt-fp-rounding-invalid.exe");

fn registry() -> ImportRegistry {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    registry
}

fn run(bytes: &[u8]) -> StartupResult {
    run_synthetic_startup(
        bytes,
        StartupLayout {
            image_base: 0x2_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry(),
        200_000,
    )
    .unwrap()
}

fn assert_exact_rounding_imports(bytes: &[u8]) {
    let report = probe_pe_bytes(bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    for name in ["fegetround", "fesetround"] {
        let symbol = ImportName::Name(name.into());
        let libraries: Vec<_> = report
            .imports
            .iter()
            .filter(|entry| entry.import_name == symbol)
            .map(|entry| entry.dll.as_str())
            .collect();
        assert_eq!(libraries, [RUNTIME_API], "{name}");
    }
}

#[test]
fn rounding_services_change_the_real_guest_mxcsr_and_survive_a_fresh_launch() {
    assert_exact_rounding_imports(POSITIVE);

    let first = run(POSITIVE);
    assert_eq!(first.bound_imports, 3);
    assert_eq!(
        first.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "fixture line number identifies a failed check"
    );
    assert_eq!(
        first.execution.final_state.mxcsr.0 & 0x6000,
        1 << 13,
        "the positive fixture deliberately ends in FE_DOWNWARD"
    );

    // The first process ended downward. A fresh startup still has the
    // architectural reset environment and passes the same nearest-mode entry
    // checks; nothing is process- or host-global.
    let second = run(POSITIVE);
    assert_eq!(second.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn invalid_rounding_modes_leave_the_guest_mxcsr_unchanged() {
    assert_exact_rounding_imports(INVALID);

    let result = run(INVALID);
    assert_eq!(result.bound_imports, 3);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "fixture line number identifies a failed check"
    );
}
