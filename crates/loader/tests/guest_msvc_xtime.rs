// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guests exercise the Microsoft xtime and performance-clock ABI:
//! the time-kind result, the 16-byte timespec64 layout, target-only
//! normalization, upward millisecond rounding, expired deadlines, signed
//! 32-bit returns and consistency with the Win32 guest clock, with write
//! and read fault controls.
use std::sync::Arc;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

/// January 1, 2025 UTC plus 123.4567 milliseconds in file-time units, so
/// the deterministic clock starts at a realistic positive time whose
/// nanosecond field is not a round number.
const INITIAL_FILETIME: u64 = 133_801_632_001_234_567;

fn run(bytes: &[u8]) -> ExitReason {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(
        INITIAL_FILETIME,
    ))));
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
fn xtime_and_performance_clock_follow_the_guest_clocks() {
    assert_eq!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-xtime/msvc-xtime.exe"
        )),
        ExitReason::ProcessExit(0)
    );
}

#[test]
fn xtime_get_write_into_unmapped_memory_faults_the_guest() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-xtime/msvc-xtime-write-fault.exe"
        )),
        ExitReason::MemoryFault(_)
    ));
}

#[test]
fn xtime_diff_read_from_unmapped_memory_faults_the_guest() {
    assert!(matches!(
        run(include_bytes!(
            "../../../fixtures/pe/msvc-xtime/msvc-xtime-read-fault.exe"
        )),
        ExitReason::MemoryFault(_)
    ));
}
