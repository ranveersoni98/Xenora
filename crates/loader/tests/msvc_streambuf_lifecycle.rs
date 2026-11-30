// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the Microsoft x64 narrow `basic_streambuf<char>`
//! lifetime, empty and populated buffer ranges, cursor movement, base virtual
//! extraction and insertion loops, and locale ownership. Separate controls
//! fault an invalid object receiver and an invalid caller-supplied range.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::memory::MemoryError;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const INVALID: u64 = 0x41414141;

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
        20_000_000,
    )
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn narrow_streambuf_lifetime_ranges_streams_and_locale() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-streambuf-lifecycle/msvc-streambuf-lifecycle.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn narrow_streambuf_invalid_object_faults_before_construction() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-streambuf-lifecycle/msvc-streambuf-lifecycle-invalid-ctor.exe"
        )),
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(INVALID))
    );
}

#[test]
fn narrow_streambuf_invalid_range_faults_when_extracting() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-streambuf-lifecycle/msvc-streambuf-lifecycle-invalid-range.exe"
        )),
        ExitReason::MemoryFault(MemoryError::UnmappedAddress(INVALID))
    );
}
