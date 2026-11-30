// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the narrow input-character path: sgetc reading
//! without consuming, sbumpc consuming through the documented get-area
//! bookkeeping, underflow and uflow fallback into guest overrides, EOF
//! propagation, and istream peek plus both single-character get overloads
//! with their exact gcount and iostate updates.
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
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn input_characters_peek_get_and_underflow() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-input-character/msvc-input-character.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}
