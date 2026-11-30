// SPDX-License-Identifier: GPL-3.0-or-later

//! Original compiled guests exercise every released Microsoft x64 `_Yarn`
//! export through its exact decorated name, including all three element
//! specializations and the explicit fault for an unowned pointer.

use std::sync::Arc;

use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup_scheduled};

fn run(bytes: &[u8]) -> ExitReason {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    run_synthetic_startup_scheduled(
        bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        state,
        20_000_000,
        4096,
        |_| {},
    )
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn compiled_guests_exercise_every_yarn_export() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-yarn/msvc-yarn.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn compiled_guest_rejects_an_unowned_yarn_pointer() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-yarn/msvc-yarn-badfree.exe"
        )),
        ExitReason::MemoryFault(_) | ExitReason::IllegalInstruction(0xFE)
    ));
}
