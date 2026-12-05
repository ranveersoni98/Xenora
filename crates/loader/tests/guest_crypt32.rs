// SPDX-License-Identifier: GPL-3.0-or-later

//! Original freestanding x86-64 guest exercising the local crypt32.dll subset
//! (string conversion, session DPAPI, memory protection and the in-memory
//! certificate store) through normal loader startup under both the ARM64 DBT
//! and the interpreter.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use xenora_loader::cpu::CpuState;
use xenora_loader::imports::ENTRY_RETURN;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::scheduler::{Outcome, Scheduler};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, MockClock, ServicesState, register_standard_services,
};

fn build_guest() -> std::path::PathBuf {
    let output =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("crypt32-{}", std::process::id()));
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat_fixtures/build-crypt32-guest.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build the original crypt32 guest");
    assert!(
        build.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    output.join("crypt32-guest.exe")
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x1_4000_0000,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    }
}

fn map(memory: &mut GuestMemory, range: std::ops::Range<u64>) {
    memory
        .map_region(
            range.start,
            (range.end - range.start) as usize,
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
}

#[test]
fn dbt_string_dpapi_memory_and_certstore_workflow() {
    let exe = build_guest();
    let bytes = std::fs::read(&exe).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    assert!(
        probe.imports.iter().any(|entry| entry.dll == "crypt32.dll"),
        "fixture imports crypt32.dll"
    );

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let result = run_synthetic_startup(&bytes, layout(), registry, 1_000_000)
        .expect("run the original crypt32 guest");
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert_eq!(
        (result.execution.exit_reason, state.exit_status()),
        (ExitReason::ProcessExit(0), Some(0)),
        "DBT execution must pass every crypt32 witness check"
    );
}

#[test]
fn interpreter_string_dpapi_memory_and_certstore_workflow() {
    let exe = build_guest();
    let bytes = std::fs::read(&exe).unwrap();
    let probe = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));

    let layout = layout();
    let pe = ParsedPe::parse(&bytes).unwrap();
    assert_eq!(pe.image_base, layout.image_base);
    let mut loaded = pe.load_into_memory(&bytes).unwrap();
    let memory = &mut loaded.memory;
    map(memory, layout.stack_range(Some(&bytes)).unwrap());
    map(memory, layout.tls_array_range().unwrap());
    let teb = layout.teb_range().unwrap();
    let gs_base = teb.start;
    map(memory, teb);
    memory.write_u64(gs_base + 0x30, gs_base).unwrap();
    memory.write_u64(gs_base + 0x58, layout.tls_base).unwrap();
    registry
        .bind_imports(&pe, &bytes, pe.image_base, memory)
        .unwrap();
    let rsp = layout.stack_top - 40;
    memory.write_u64(rsp, ENTRY_RETURN).unwrap();
    let mut cpu = CpuState::new(loaded.entry_point, rsp);
    cpu.gs_base = gs_base;

    let report = Scheduler::new(Arc::clone(&state), 1024)
        .run_interpreter(&registry, &mut loaded.memory, &cpu, 2_000_000)
        .unwrap();
    assert!(
        matches!(
            report.outcome,
            Outcome::Fault {
                reason: ExitReason::ProcessExit(0),
                ..
            }
        ),
        "interpreter execution must pass every crypt32 witness check: {:?}",
        report.outcome
    );
    assert_eq!(state.exit_status(), Some(0));
}
