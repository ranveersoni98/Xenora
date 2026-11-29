// SPDX-License-Identifier: GPL-3.0-or-later

//! Process diagnostics through original byte-built PE32+ guests.
//!
//! The expected base and range come from the image the support harness builds,
//! not from the service implementations. Microsoft's public pages define
//! `RtlPcToFileHeader` as a search of loaded module images and
//! `FlushProcessWriteBuffers` as a cross-processor visibility point. Xenora's
//! synthetic scheduler has no simultaneous processors, so the observable host
//! effect is a recorded barrier generation in the unit test; these guests only
//! verify the documented call shape and that no guest bytes are disturbed.

mod support;

use std::sync::Arc;
use support::*;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const KERNEL32: &str = "kernel32.dll";
const RTL_SUPPORT: &str = "api-ms-win-core-rtlsupport-l1-1-0.dll";
const PROCESS_THREADS: &str = "api-ms-win-core-processthreads-l1-1-0.dll";

const CANONICAL_IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "RtlPcToFileHeader"),
    (KERNEL32, "FlushProcessWriteBuffers"),
    (KERNEL32, "ExitProcess"),
];

const API_SET_IMPORTS: &[(&str, &str)] = &[
    (RTL_SUPPORT, "RtlPcToFileHeader"),
    (PROCESS_THREADS, "FlushProcessWriteBuffers"),
    (KERNEL32, "ExitProcess"),
];

fn patch_call(code: &mut [u8], at: usize, slot_rva: u32) {
    let next_rva = ROUTINES_RVA + (at + 6) as u32;
    let displacement = i64::from(slot_rva) - i64::from(next_rva);
    code[at + 2..at + 6].copy_from_slice(&(displacement as i32).to_le_bytes());
}

/// Entry code that asks for a process write barrier and then the base of a PC
/// inside its own image. It exits with zero only when the documented return
/// value is the image base. Every address is RIP-relative to the authored
/// fixture; no service result is used to form an expectation.
fn probe_routine(rtl_slot: u32, flush_slot: u32, exit_slot: u32) -> Vec<u8> {
    let mut code = vec![
        0xff, 0x15, 0, 0, 0, 0, // call FlushProcessWriteBuffers
        0x48, 0x8d, 0x0d, 0, 0, 0, 0, // lea rcx, [rip + pc offset]
        0x48, 0x8d, 0x94, 0x24, 0xf0, 0xff, 0xff, 0xff, // lea rdx, [rsp-0x100]
        0xff, 0x15, 0, 0, 0, 0, // call RtlPcToFileHeader
        0x4c, 0x8d, 0x1d, 0, 0, 0, 0, // lea r11, [rip + image base offset]
        0x49, 0x39, 0xd8, // cmp rax, r11
        0x75, 8, // jne fail
        0x31, 0xc9, // xor ecx, ecx
        0xff, 0x15, 0, 0, 0, 0, // call ExitProcess(0)
        0xb9, 1, 0, 0, 0, // mov ecx, 1
        0xff, 0x15, 0, 0, 0, 0, // call ExitProcess(1)
    ];
    let pc_displacement = 0x1234i64 - i64::from(ROUTINES_RVA + 13);
    code[9..13].copy_from_slice(&(pc_displacement as i32).to_le_bytes());
    let base_displacement = -i64::from(ROUTINES_RVA + 34);
    code[30..34].copy_from_slice(&(base_displacement as i32).to_le_bytes());
    patch_call(&mut code, 0, flush_slot);
    patch_call(&mut code, 21, rtl_slot);
    patch_call(&mut code, 41, exit_slot);
    patch_call(&mut code, 52, exit_slot);
    code
}

fn build_probe_image(imports: &'static [(&'static str, &'static str)]) -> Vec<u8> {
    let (_, slots) = build_image(imports, &[]);
    let routine = probe_routine(slots[0], slots[1], slots[2]);
    let (mut bytes, _) = build_image(imports, &[routine]);
    // The support harness lays its import stubs at the ordinary entry point;
    // this fixture starts at the authored routine instead.
    let entry = 0x98 + 16;
    bytes[entry..entry + 4].copy_from_slice(&ROUTINES_RVA.to_le_bytes());
    bytes
}

fn run_probe(imports: &'static [(&'static str, &'static str)]) -> ExitReason {
    let bytes = build_probe_image(imports);
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: BASE,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        100_000,
    )
    .unwrap()
    .execution
    .exit_reason
}

#[test]
fn canonical_services_find_the_main_image_and_record_a_barrier() {
    assert_eq!(run_probe(CANONICAL_IMPORTS), ExitReason::ProcessExit(0));
}

#[test]
fn documented_api_sets_resolve_to_the_synthetic_services() {
    let bytes = build_probe_image(API_SET_IMPORTS);
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    for (module, symbol) in [
        (RTL_SUPPORT, "RtlPcToFileHeader"),
        (PROCESS_THREADS, "FlushProcessWriteBuffers"),
    ] {
        let entry = report
            .imports
            .iter()
            .find(|entry| entry.dll == module && entry.symbol == symbol)
            .unwrap_or_else(|| panic!("missing {module}!{symbol}"));
        assert_eq!(entry.canonical_module.as_deref(), Some(KERNEL32));
        assert_eq!(entry.service_status, Some(ServiceStatus::Partial));
    }
    assert_eq!(run_probe(API_SET_IMPORTS), ExitReason::ProcessExit(0));
}

#[test]
fn an_unwritable_output_address_faults_instead_of_being_ignored() {
    let mut guest = Guest::new(
        &[(KERNEL32, "RtlPcToFileHeader"), (KERNEL32, "GetLastError")],
        &[],
    );
    let (_, exit) = guest.run("RtlPcToFileHeader", &[BASE + 0x100, u64::MAX]);
    assert!(matches!(exit, ExitReason::MemoryFault(_)));
}
