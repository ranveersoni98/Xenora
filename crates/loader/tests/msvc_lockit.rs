// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the `_Lockit` guards, mutex helpers and shared
//! CRT locale lock: recursive ownership, independent slots, blocking and
//! resumption of a competing guest thread, the legacy mask-to-slot rule and
//! borrowed guard storage, with unowned-release and negative-kind controls.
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
        Arc::clone(&state),
        20_000_000,
        4096,
        |_| {},
    )
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn lockit_guards_slots_and_contended_resumption() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-lockit/msvc-lockit.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn lockit_unowned_release_stops_the_guest() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-lockit/msvc-lockit-unowned.exe"
        )),
        ExitReason::IllegalInstruction(0xFE) | ExitReason::MemoryFault(_)
    ));
}

#[test]
fn lockit_negative_kind_stops_the_guest() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-lockit/msvc-lockit-negative.exe"
        )),
        ExitReason::IllegalInstruction(0xFE) | ExitReason::MemoryFault(_)
    ));
}
