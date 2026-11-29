// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/vcruntime-search/vcruntime-search.exe");

#[test]
fn guest_resolves_and_calls_the_three_exact_vcruntime_search_exports() {
    let probe = probe_pe_bytes(IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    for symbol in ["strchr", "strrchr", "strstr"] {
        let name = ImportName::Name(symbol.into());
        let mut matches = probe
            .imports
            .iter()
            .filter(|entry| entry.import_name == name);
        assert_eq!(matches.next().unwrap().dll, "vcruntime140.dll");
        assert!(matches.next().is_none(), "{symbol}");

        let canonical = registry.resolve("ucrtbase.dll", &name).unwrap();
        let alias = registry.resolve("vcruntime140.dll", &name).unwrap();
        assert!(std::ptr::eq(alias, canonical), "{symbol}");
    }

    let layout = StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = run_synthetic_startup(IMAGE, layout, registry, 100_000).unwrap();
    assert_eq!(result.bound_imports, 4);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}
