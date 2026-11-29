// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiled guests exercise the UCRT `strtod` conversion through
//! the conversion API set and the canonical `ucrtbase.dll` binding. The two
//! control guests sit on one-ulp and end-pointer boundaries: each exits
//! successfully only for the adjacent wrong answer, so its expected nonzero
//! status proves that the boundary was reached.

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/crt-strtod/crt-strtod.exe");
const CANONICAL_IMAGE: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-strtod/crt-strtod-canonical.exe");
const ROUNDING_CONTROL: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-strtod/crt-strtod-rounding-control.exe");
const END_CONTROL: &[u8] =
    include_bytes!("../../../fixtures/pe/crt-strtod/crt-strtod-end-control.exe");
const UCRT: &str = "ucrtbase.dll";
const CONVERT_API: &str = "api-ms-win-crt-convert-l1-1-0.dll";

fn strtod_import_module(image: &[u8]) -> String {
    let probe = probe_pe_bytes(image, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let name = ImportName::Name("strtod".into());
    let mut entries = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == name);
    let module = entries.next().expect("strtod import").dll.clone();
    assert!(entries.next().is_none(), "exactly one strtod import");
    module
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
    .unwrap();
    assert_eq!(result.bound_imports, bound_imports);
    result.execution.exit_reason
}

#[test]
fn registry_binds_strtod_canonically_and_through_the_convert_api_set() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let name = ImportName::Name("strtod".into());
    let canonical = registry.resolve(UCRT, &name).expect("canonical strtod");
    let alias = registry
        .resolve(CONVERT_API, &name)
        .expect("conversion API-set strtod");
    assert_eq!(canonical.status, ServiceStatus::Partial);
    assert!(std::ptr::eq(alias, canonical));
}

#[test]
fn original_guest_converts_decimal_hexadecimal_and_range_inputs() {
    assert_eq!(strtod_import_module(IMAGE), CONVERT_API);
    assert_eq!(run(IMAGE, 3), ExitReason::ProcessExit(0));
}

#[test]
fn original_guest_also_binds_the_canonical_ucrtbase_export() {
    assert_eq!(strtod_import_module(CANONICAL_IMAGE), UCRT);
    assert_eq!(run(CANONICAL_IMAGE, 3), ExitReason::ProcessExit(0));
}

#[test]
fn rounding_control_reaches_the_one_ulp_boundary() {
    assert_eq!(strtod_import_module(ROUNDING_CONTROL), CONVERT_API);
    assert_eq!(run(ROUNDING_CONTROL, 2), ExitReason::ProcessExit(90));
}

#[test]
fn end_pointer_control_reaches_the_malformed_exponent_boundary() {
    assert_eq!(strtod_import_module(END_CONTROL), CONVERT_API);
    assert_eq!(run(END_CONTROL, 2), ExitReason::ProcessExit(91));
}
