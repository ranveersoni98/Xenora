// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the narrow basic_ios stream buffer accessors:
//! the borrowed pointer, the replacing setter with its clear() update, the
//! silent setter and a switched put area, with invalid-receiver and
//! exception-mask controls.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

fn run(bytes: &[u8]) -> ExitReason {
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
fn narrow_stream_buffer_accessors_switch_and_clear() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-narrow-streambuf/msvc-narrow-streambuf.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn narrow_stream_buffer_invalid_receiver_faults() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-narrow-streambuf/msvc-narrow-streambuf-invalid.exe"
        )),
        ExitReason::MemoryFault(_)
    ));
}

#[test]
fn narrow_stream_buffer_exception_mask_stops_the_guest() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-narrow-streambuf/msvc-narrow-streambuf-exception.exe"
        )),
        LIMIT
    );
}
