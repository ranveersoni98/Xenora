// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/crt-inverse-trig/crt-inverse-trig.exe");
const MATH_API: &str = "api-ms-win-crt-math-l1-1-0.dll";
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

#[test]
fn original_guest_runs_exact_binary32_acosf_and_asinf_imports() {
    let probe = probe_pe_bytes(IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);

    for (dll, symbol) in [
        ("ucrtbase.dll", "_errno"),
        ("kernel32.dll", "CloseHandle"),
        ("kernel32.dll", "CreateThread"),
        ("kernel32.dll", "ExitProcess"),
        ("kernel32.dll", "GetExitCodeThread"),
        ("kernel32.dll", "WaitForSingleObject"),
    ] {
        let name = ImportName::Name(symbol.into());
        assert!(
            probe
                .imports
                .iter()
                .any(|entry| entry.dll == dll && entry.import_name == name)
        );
    }

    for symbol in ["acosf", "asinf"] {
        let name = ImportName::Name(symbol.into());
        let mut imports = probe
            .imports
            .iter()
            .filter(|entry| entry.import_name == name);
        assert_eq!(imports.next().unwrap().dll, MATH_API);
        assert!(imports.next().is_none(), "{symbol}");
    }

    for quantum in [16, 64] {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        for symbol in ["acosf", "asinf"] {
            let name = ImportName::Name(symbol.into());
            let canonical = registry.resolve("ucrtbase.dll", &name).unwrap();
            let alias = registry.resolve(MATH_API, &name).unwrap();
            assert_eq!(canonical.status, ServiceStatus::Partial);
            assert!(std::ptr::eq(alias, canonical), "{symbol}");
        }
        let result = run_synthetic_startup_scheduled(
            IMAGE,
            LAYOUT,
            registry,
            Arc::clone(&state),
            100_000,
            quantum,
            |_| {},
        )
        .unwrap();
        assert_eq!(result.bound_imports, 8);
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0),
            "quantum={quantum}; nonzero exit identifies the C check line"
        );
        assert_eq!(state.open_handle_count(), 0, "quantum={quantum}");
    }
}
