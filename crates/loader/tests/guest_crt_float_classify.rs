// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::import_table::ImportName;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const API_SET: &str = "api-ms-win-crt-math-l1-1-0.dll";
const PE: &[u8] = include_bytes!("../../../fixtures/pe/crt-float-classify/crt-float-classify.exe");

fn registry() -> ImportRegistry {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    registry
}

#[test]
fn original_guest_classifies_raw_bits_through_exact_math_api_set_imports() {
    let report = probe_pe_bytes(PE, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    for name in ["_dtest", "_fdtest", "_fdsign"] {
        let symbol = ImportName::Name(name.into());
        let libraries: Vec<_> = report
            .imports
            .iter()
            .filter(|entry| entry.import_name == symbol)
            .map(|entry| entry.dll.as_str())
            .collect();
        assert_eq!(libraries, [API_SET], "{name}");
    }
    let result = run_synthetic_startup(
        PE,
        StartupLayout {
            image_base: 0x2_5000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry(),
        100_000,
    )
    .unwrap();
    assert_eq!(result.bound_imports, 4);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "guest exit ranges 20–37 (_fdtest), 50–67 (_fdsign), and 80–97 (_dtest)"
    );
}

#[test]
fn isnan_classifies_xmm_low_double() {
    let registry = registry();
    let mut memory = GuestMemory::new();
    let mut cpu = CpuState::default();
    for module in [API_SET, "ucrtbase.dll"] {
        let service = registry.resolve(module, &ImportName::Name("_isnan".into())).unwrap();
        for (bits, expected) in [
            (0u64, 0), (1, 0), (f64::MAX.to_bits(), 0), (f64::INFINITY.to_bits(), 0),
            (0x7ff0_0000_0000_0001, 1), (0x7ff8_0000_0000_0000, 1),
        ] {
            for sign in [0, 1u64 << 63] {
                cpu.xmm[0] = (u128::from(u64::MAX) << 64) | u128::from(bits | sign);
                let args = Win64Args::new(&cpu);
                assert_eq!((service.handler)(&args, &mut cpu, &mut memory).unwrap(), expected);
            }
        }
    }
}

#[test]
fn classifier_checks_the_full_width_of_its_guest_operand() {
    const BASE: u64 = 0x1000;
    const SIZE: usize = 0x1000;
    const BITS: u32 = 0x8000_0001;
    let tail = BASE + SIZE as u64 - 4;
    let registry = registry();
    let mut memory = GuestMemory::new();
    memory
        .map_region(BASE, SIZE, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u32(tail, BITS).unwrap();
    let mut cpu = CpuState::default();
    cpu.set(Register::Rcx, tail);
    let single = registry
        .resolve(API_SET, &ImportName::Name("_fdtest".into()))
        .unwrap();
    let double = registry
        .resolve(API_SET, &ImportName::Name("_dtest".into()))
        .unwrap();
    let args = Win64Args::new(&cpu);
    let result = (single.handler)(&args, &mut cpu, &mut memory).unwrap();
    assert_eq!(result as i16, -2);
    assert!(matches!(
        (double.handler)(&args, &mut cpu, &mut memory),
        Err(ExitReason::MemoryFault(_))
    ));
    assert_eq!(memory.read_u32(tail).unwrap(), BITS);
}
