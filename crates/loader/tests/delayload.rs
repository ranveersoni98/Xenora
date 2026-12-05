// SPDX-License-Identifier: GPL-3.0-or-later

//! Where the delay-load resolve functions are exported.
//!
//! Expected placement comes from Microsoft Learn's "APIs present on all
//! Windows devices" export data: both `ResolveDelayLoadedAPI` and
//! `ResolveDelayLoadsFromDll` are exports of
//! `api-ms-win-core-delayload-l1-1-1.dll`; the
//! `api-ms-win-core-delayload-l1-1-0.dll` contract lists
//! `DelayLoadFailureHook` and neither resolve function. `kernel32.dll` (and
//! its `kernelbase.dll` alias) forward both.

use std::sync::Arc;

use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const LIBS: [&str; 3] = [
    "kernel32.dll",
    "kernelbase.dll",
    "api-ms-win-core-delayload-l1-1-1.dll",
];

fn registry() -> ImportRegistry {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    registry
}

fn name(symbol: &str) -> ImportName {
    ImportName::Name(symbol.to_owned())
}

#[test]
fn resolve_delay_loaded_api_is_registered_for_kernel32_kernelbase_and_l1_1_1() {
    let registry = registry();
    for library in LIBS {
        let descriptor = registry
            .resolve(library, &name("ResolveDelayLoadedAPI"))
            .unwrap_or_else(|| panic!("{library} exports ResolveDelayLoadedAPI"));
        assert_eq!(descriptor.module, "kernel32.dll");
        assert_eq!(descriptor.status, ServiceStatus::Partial);
    }
}

#[test]
fn resolve_delay_loads_from_dll_is_absent_from_the_l1_1_0_set() {
    let registry = registry();
    for symbol in ["ResolveDelayLoadedAPI", "ResolveDelayLoadsFromDll"] {
        assert!(
            registry
                .resolve("api-ms-win-core-delayload-l1-1-0.dll", &name(symbol))
                .is_none(),
            "api-ms-win-core-delayload-l1-1-0.dll does not export {symbol}"
        );
    }
    for library in LIBS {
        assert!(
            registry
                .resolve(library, &name("ResolveDelayLoadsFromDll"))
                .is_some(),
            "{library} exports ResolveDelayLoadsFromDll"
        );
    }
}
