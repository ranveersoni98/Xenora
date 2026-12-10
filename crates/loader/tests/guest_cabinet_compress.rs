// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end cabinet.dll Compression API and Cabinet archive fixture coverage
//! in the native ARM64 DBT and x86-64 interpreter.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_loader::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
};

const BUDGET: usize = 4_000_000;

fn build_image() -> Vec<u8> {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cabinet-compress-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/cabinet-compress/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build cabinet compression witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    std::fs::read(&output).expect("read compiled cabinet compression witness")
}

fn state_and_registry() -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    (state, registry)
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x2_6200_0000,
        stack_top: 0x2_1201_0000,
        tls_base: 0x3_1200_0000,
    }
}

fn run_dbt(quantum: usize) {
    let image = build_image();
    let (state, registry) = state_and_registry();
    let result = run_synthetic_startup_scheduled(
        &image,
        layout(),
        registry,
        Arc::clone(&state),
        BUDGET,
        quantum,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("cabinet compression witness: {error}"));
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn dbt_buffer_mode_fdi_and_error_contract() {
    run_dbt(64);
}

#[test]
fn dbt_buffer_mode_fdi_and_error_contract_quantum_1() {
    run_dbt(1);
}

#[test]
fn interpreter_buffer_mode_fdi_and_error_contract() {
    let image = build_image();
    let (state, registry) = state_and_registry();
    let result = run_synthetic_startup_interpreted_scheduled(
        &image,
        layout(),
        registry,
        Arc::clone(&state),
        BUDGET,
        64,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("cabinet compression witness: {error}"));
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}
