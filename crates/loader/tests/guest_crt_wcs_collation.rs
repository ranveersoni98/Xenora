// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding guests exercise UCRT `wcscoll` and `wcsxfrm`
//! through the exact CRT string API-set imports. The expected ordering and
//! buffer limits follow Microsoft's `wcscoll` and `wcsxfrm` contracts for
//! the bounded C-locale case. The two control guests sit on adjacent wrong
//! answers: each exits successfully only when ordering equality or output
//! capacity was mishandled, so their expected nonzero statuses prove that
//! the correct boundary was reached. Rebuild the guests with
//! `sh fixtures/pe/crt-wcs-collation/build.sh` or verify them with `--check`.

use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const POSITIVE_O1: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O1-positive.exe");
const POSITIVE_O2: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O2-positive.exe");
const SIGN_CONTROL_O1: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O1-sign-control.exe");
const SIGN_CONTROL_O2: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O2-sign-control.exe");
const GUARD_CONTROL_O1: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O1-guard-control.exe");
const GUARD_CONTROL_O2: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-wcs-collation/crt-wcs-collation-O2-guard-control.exe");

const UCRT: &str = "ucrtbase.dll";
const STRING_API: &str = "api-ms-win-crt-string-l1-1-0.dll";

fn assert_string_imports(image: &[u8], expected: &[&str], label: &str) {
    let probe = probe_pe_bytes(image, &ProbeConfig::default()).expect("inspect PE imports");
    assert_eq!(probe.import_error, None, "{label}");
    let mut symbols: Vec<_> = probe
        .imports
        .iter()
        .filter(|entry| entry.dll.eq_ignore_ascii_case(STRING_API))
        .map(|entry| entry.symbol.clone())
        .collect();
    symbols.sort_unstable();
    let expected: Vec<_> = expected.iter().map(|symbol| (*symbol).to_owned()).collect();
    assert_eq!(symbols, expected, "{label}");
}

fn run(image: &[u8], bound_imports: usize) -> ExitReason {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let result = run_synthetic_startup(
        image,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        300_000,
    )
    .expect("run the original wide-collation guest");
    assert_eq!(result.bound_imports, bound_imports);
    result.execution.exit_reason
}

#[test]
fn registry_binds_wide_collation_canonically_and_through_the_string_api_set() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    for symbol in ["wcscoll", "wcsxfrm"] {
        let name = ImportName::Name(symbol.into());
        let canonical = registry
            .resolve(UCRT, &name)
            .expect("canonical wide collation");
        let alias = registry
            .resolve(STRING_API, &name)
            .expect("CRT string API-set wide collation");
        assert_eq!(canonical.status, ServiceStatus::Partial, "{symbol}");
        assert!(std::ptr::eq(alias, canonical), "{symbol}");
    }
}

#[test]
fn original_guests_collate_and_transform_in_the_c_locale() {
    for (label, image) in [("O1", POSITIVE_O1), ("O2", POSITIVE_O2)] {
        assert_string_imports(image, &["wcscmp", "wcscoll", "wcsxfrm"], label);
        assert_eq!(run(image, 4), ExitReason::ProcessExit(0), "{label}");
    }
}

#[test]
fn comparison_sign_control_reaches_the_equality_boundary() {
    for (label, image) in [("O1", SIGN_CONTROL_O1), ("O2", SIGN_CONTROL_O2)] {
        assert_string_imports(image, &["wcscoll"], label);
        assert_eq!(run(image, 2), ExitReason::ProcessExit(91), "{label}");
    }
}

#[test]
fn output_guard_control_reaches_the_short_destination_boundary() {
    for (label, image) in [("O1", GUARD_CONTROL_O1), ("O2", GUARD_CONTROL_O2)] {
        assert_string_imports(image, &["wcsxfrm"], label);
        assert_eq!(run(image, 2), ExitReason::ProcessExit(91), "{label}");
    }
}
