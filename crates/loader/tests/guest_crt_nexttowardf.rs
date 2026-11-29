// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/crt-nexttowardf/crt-nexttowardf.exe");
const MATH_API: &str = "api-ms-win-crt-math-l1-1-0.dll";

#[test]
fn original_guest_steps_toward_an_exact_binary64_direction() {
    let probe = probe_pe_bytes(IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let name = ImportName::Name("nexttowardf".into());
    let mut entries = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == name);
    assert_eq!(entries.next().unwrap().dll, MATH_API);
    assert!(entries.next().is_none());

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    assert_eq!(
        registry.resolve(MATH_API, &name).unwrap().status,
        ServiceStatus::Partial
    );

    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup(IMAGE, layout, registry, 100_000).unwrap();
    assert_eq!(result.bound_imports, 3);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}
