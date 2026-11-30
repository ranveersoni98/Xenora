// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guest checking the bounded Microsoft x64 signed iostate mutators.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

fn run_guest(bytes: &[u8]) -> ExitReason {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    run_synthetic_startup(
        bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn stream_state_mutators_replace_merge_and_normalize() {
    assert_eq!(
        run_guest(include_bytes!("../../../fixtures/pe/msvc-stream-state.exe")),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn stream_state_exceptions_setter_throws_after_reclearing() {
    assert_eq!(
        run_guest(include_bytes!(
            "../../../fixtures/pe/msvc-stream-state-fault-setter.exe"
        )),
        ExitReason::IllegalInstruction(0xFE)
    );
}

#[test]
fn stream_state_clear_throws_on_intersecting_mask() {
    assert_eq!(
        run_guest(include_bytes!(
            "../../../fixtures/pe/msvc-stream-state-fault-clear.exe"
        )),
        ExitReason::IllegalInstruction(0xFE)
    );
}

#[test]
fn stream_state_reraise_shares_the_throw_boundary() {
    assert_eq!(
        run_guest(include_bytes!(
            "../../../fixtures/pe/msvc-stream-state-fault-reraise.exe"
        )),
        ExitReason::IllegalInstruction(0xFE)
    );
}

#[test]
fn stream_state_mutator_faults_on_invalid_receiver() {
    assert!(matches!(
        run_guest(include_bytes!(
            "../../../fixtures/pe/msvc-stream-state-fault-receiver.exe"
        )),
        ExitReason::MemoryFault(_)
    ));
}
