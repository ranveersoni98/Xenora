// SPDX-License-Identifier: GPL-3.0-or-later
//! Original PE fixture through the loader and guest execution engine.

use std::sync::Arc;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{ExitReason, ImportRegistry};

const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/phoenix-cxxxi-allocator.exe");

#[test]
fn atomic_allocator_initializes_once_and_creates_auto_backed_heap() {
    // This integration-test binary has one test and owns its process environment.
    unsafe { std::env::set_var("XENORA_CXXX_EXTENDED_HEAP", "1") };
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let outcome = run_synthetic_startup(
        GUEST,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        1_000_000,
    )
    .expect("execute authored atomic allocator fixture");
    assert_eq!(outcome.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(state.exit_status(), Some(0));
}
