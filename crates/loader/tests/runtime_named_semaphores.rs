// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const SYNCH_API: &str = "api-ms-win-core-synch-l1-2-1.dll";
const PE: &[u8] = include_bytes!("../../../fixtures/pe/named-semaphore/named-semaphore.exe");

#[test]
fn original_guest_shares_named_semaphore_counts_and_lifetime() {
    let probe = probe_pe_bytes(PE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let imports: Vec<_> = probe
        .imports
        .iter()
        .filter(|entry| entry.symbol == "CreateSemaphoreW")
        .map(|entry| entry.dll.as_str())
        .collect();
    assert_eq!(imports, [SYNCH_API]);

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let name = ImportName::Name("CreateSemaphoreW".into());
    let canonical = registry.resolve("kernel32.dll", &name).unwrap();
    assert_eq!(canonical.status, ServiceStatus::Partial);
    for module in [SYNCH_API, "api-ms-win-core-synch-l1-1-0.dll"] {
        assert!(std::ptr::eq(
            registry.resolve(module, &name).unwrap(),
            canonical
        ));
    }
    let layout = StartupLayout {
        image_base: 0x2_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup(PE, layout, registry, 100_000).unwrap();
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "a nonzero exit code is the fixture source line"
    );
}
