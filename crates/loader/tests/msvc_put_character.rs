// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the narrow output-character path: sputc writing
//! through the put area and falling to the guest overflow override, EOF
//! propagation, and ostream::put with width padding, width reset, left and
//! right adjustment, unitbuf sync and the badbit merge.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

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
    .map_err(|e| {
        eprintln!("startup error: {:?}", e);
        e
    })
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn output_characters_put_and_overflow() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-put-character/msvc-put-character.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}
