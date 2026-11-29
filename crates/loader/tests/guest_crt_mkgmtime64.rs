// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/crt-mkgmtime64/crt-mkgmtime64.exe");
const TIME_API: &str = "api-ms-win-crt-time-l1-1-0.dll";

#[test]
fn original_guest_composes_and_normalizes_utc_calendar_values() {
    let probe = probe_pe_bytes(IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let name = ImportName::Name("_mkgmtime64".into());
    let mut entries = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == name);
    assert_eq!(entries.next().unwrap().dll, TIME_API);
    assert!(entries.next().is_none());

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let canonical = registry.resolve("ucrtbase.dll", &name).unwrap();
    assert_eq!(canonical.status, ServiceStatus::Partial);
    assert!(std::ptr::eq(
        registry.resolve(TIME_API, &name).unwrap(),
        canonical
    ));

    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup(IMAGE, layout, registry, 100_000).unwrap();
    assert_eq!(result.bound_imports, 3);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "nonzero exit identifies the C check line"
    );
}
