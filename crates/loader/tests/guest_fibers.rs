// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end Win32 fibers fixture coverage in the native DBT and interpreter.

use std::sync::Arc;
use xenora_loader::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
    run_synthetic_startup_scheduled_parallel,
};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/fibers/fibers_context.exe");
const BUDGET: usize = 4_000_000;

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x2_5000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn registry(state: &Arc<ServicesState>) -> ImportRegistry {
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(state));
    registry
}

fn run_dbt(quantum: usize) {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    let result = run_synthetic_startup_scheduled(
        IMAGE,
        layout(),
        registry(&state),
        Arc::clone(&state),
        BUDGET,
        quantum,
        |_| {},
    )
    .unwrap();
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn fibers_context_ring_fls_seh_and_threads_run_in_the_dbt_quantum_64() {
    run_dbt(64);
}

#[test]
fn fibers_context_ring_fls_seh_and_threads_run_in_the_dbt_quantum_1() {
    run_dbt(1);
}

#[test]
fn fibers_context_ring_fls_seh_and_threads_run_in_the_interpreter() {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    let result = run_synthetic_startup_interpreted_scheduled(
        IMAGE,
        layout(),
        registry(&state),
        Arc::clone(&state),
        BUDGET,
        64,
        |_| {},
    )
    .unwrap();
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

fn run_parallel(quantum: usize) {
    let clock = Arc::new(MockClock::new(0));
    let state = Arc::new(ServicesState::new(clock));
    let result = run_synthetic_startup_scheduled_parallel(
        IMAGE,
        layout(),
        registry(&state),
        Arc::clone(&state),
        BUDGET,
        quantum,
        2,
        |_| {},
    )
    .unwrap();
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn fibers_context_ring_fls_seh_and_threads_run_in_parallel_dbt_quantum_64() {
    run_parallel(64);
}

#[test]
fn fibers_context_ring_fls_seh_and_threads_run_in_parallel_dbt_quantum_1() {
    run_parallel(1);
}
