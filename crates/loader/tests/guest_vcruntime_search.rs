// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, ServiceStatus, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const IMAGE: &[u8] = include_bytes!("../../../fixtures/pe/vcruntime-search/vcruntime-search.exe");
const WIDE_IMAGE: &[u8] =
    include_bytes!("../../../fixtures/pe/vcruntime-search/vcruntime-wide-search.exe");
const LAYOUT: StartupLayout = StartupLayout {
    image_base: 0x1_4000_0000,
    stack_top: 0x2_0001_0000,
    tls_base: 0x3_0000_0000,
};

#[test]
fn guest_resolves_and_calls_the_three_exact_vcruntime_search_exports() {
    let probe = probe_pe_bytes(IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    for symbol in ["strchr", "strrchr", "strstr"] {
        let name = ImportName::Name(symbol.into());
        let mut matches = probe
            .imports
            .iter()
            .filter(|entry| entry.import_name == name);
        assert_eq!(matches.next().unwrap().dll, "vcruntime140.dll");
        assert!(matches.next().is_none(), "{symbol}");

        let canonical = registry.resolve("ucrtbase.dll", &name).unwrap();
        let alias = registry.resolve("vcruntime140.dll", &name).unwrap();
        assert!(std::ptr::eq(alias, canonical), "{symbol}");
    }

    let result = run_synthetic_startup(IMAGE, LAYOUT, registry, 100_000).unwrap();
    assert_eq!(result.bound_imports, 4);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn guest_resolves_and_calls_the_exact_vcruntime_wide_search_export() {
    let probe = probe_pe_bytes(WIDE_IMAGE, &ProbeConfig::default()).unwrap();
    assert_eq!(probe.import_error, None);
    let name = ImportName::Name("wcsrchr".into());
    let mut matches = probe
        .imports
        .iter()
        .filter(|entry| entry.import_name == name);
    assert_eq!(matches.next().unwrap().dll, "vcruntime140.dll");
    assert!(matches.next().is_none());

    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    assert_eq!(
        registry.resolve("vcruntime140.dll", &name).unwrap().status,
        ServiceStatus::Partial
    );
    assert!(registry.resolve("ucrtbase.dll", &name).is_none());
    let result = run_synthetic_startup(WIDE_IMAGE, LAYOUT, registry, 100_000).unwrap();
    assert_eq!(result.bound_imports, 2);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn wide_search_accepts_the_last_unit_within_its_scan_budget() {
    const BASE: u64 = 0x1000;
    const BUDGET: usize = 1 << 20;
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let name = ImportName::Name("wcsrchr".into());
    let handler = &registry.resolve("vcruntime140.dll", &name).unwrap().handler;
    let mut memory = GuestMemory::new();
    memory
        .map_region(BASE, BUDGET + 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(BASE, &vec![0x41; BUDGET]).unwrap();

    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, BASE);
    cpu.set(Register::Rdx, 0x4141);
    let args = Win64Args::new(&cpu);
    assert_eq!(
        handler(&args, &mut cpu, &mut memory),
        Err(ExitReason::IllegalInstruction(0xFE))
    );

    memory.write_u16(BASE + BUDGET as u64 - 2, 0).unwrap();
    assert_eq!(
        handler(&args, &mut cpu, &mut memory),
        Ok(BASE + BUDGET as u64 - 4)
    );
}
