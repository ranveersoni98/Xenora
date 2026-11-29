// SPDX-License-Identifier: GPL-3.0-or-later

//! `RtlCaptureStackBackTrace` through original byte-built PE32+ guests.
//!
//! Microsoft's public page defines the four Win64 arguments, the pointer
//! array, the optional hash and the returned frame count. The expected return
//! addresses here come from the authored image and the values this test writes
//! into the guest stack, not from the service. Xenora's walk deliberately uses
//! only the saved return-address chain, so the guest needs no exception
//! directory and no unwind info for this fixture.

mod support;

use std::sync::Arc;
use support::*;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::{ImportRegistry, ServiceStatus};
use xenora_loader::probe::{ProbeConfig, probe_pe_bytes};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";
const RTL_SUPPORT: &str = "api-ms-win-core-rtlsupport-l1-1-0.dll";
const NTDLL: &str = "ntdll.dll";

const IMPORTS: &[(&str, &str)] = &[(KERNEL32, "RtlCaptureStackBackTrace")];
const API_SET_IMPORTS: &[(&str, &str)] = &[(RTL_SUPPORT, "RtlCaptureStackBackTrace")];

const OUTPUT: u64 = SCRATCH + 0x100;
const HASH: u64 = SCRATCH + 0x200;
const SENTINEL: u64 = 0xDEAD_BEEF_1234_5678;
const FRAME_A: u64 = BASE + 0x1800;
const FRAME_B: u64 = BASE + 0x1810;
const FRAME_C: u64 = BASE + 0x1840;

/// Return address the authored import stub pushes before the service runs.
fn first_return() -> u64 {
    BASE + u64::from(CODE_RVA) + 6
}

fn guest_with_chain(imports: &'static [(&'static str, &'static str)], second: u64) -> Guest {
    let mut guest = Guest::new(imports, &[]);
    // The service sees RSP after the guest CALL, so `[RSP]` is the stub return
    // address and `[RSP + 8]` onward is the caller's saved return chain.
    guest.memory.write_u64(STACK_TOP, FRAME_A).unwrap();
    guest.memory.write_u64(STACK_TOP + 8, second).unwrap();
    guest.memory.write_u64(STACK_TOP + 16, 0).unwrap();
    for offset in [0, 8, 16, 24] {
        guest.memory.write_u64(OUTPUT + offset, SENTINEL).unwrap();
    }
    guest.memory.write_u32(HASH, 0xDEAD_BEEF).unwrap();
    guest
}

fn read_u64(guest: &Guest, address: u64) -> u64 {
    guest.memory.read_u64(address).unwrap()
}

fn read_u32(guest: &Guest, address: u64) -> u32 {
    guest.memory.read_u32(address).unwrap()
}

#[test]
fn skipping_captures_the_saved_return_chain_and_a_stable_hash() {
    let mut guest = guest_with_chain(IMPORTS, FRAME_B);
    let (count, exit) = guest.run("RtlCaptureStackBackTrace", &[1, 2, OUTPUT, HASH]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(count, 2);
    assert_eq!(read_u64(&guest, OUTPUT), FRAME_A);
    assert_eq!(read_u64(&guest, OUTPUT + 8), FRAME_B);
    assert_eq!(read_u64(&guest, OUTPUT + 16), SENTINEL);
    let hash = read_u32(&guest, HASH);
    // FNV-1a over the little-endian bytes of FRAME_A, FRAME_B, computed from
    // the public FNV constants and these authored pointers.
    assert_eq!(hash, 0x8BBF_9815);

    // The same pointer sequence gives the same hash in a fresh guest.
    let mut repeat = guest_with_chain(IMPORTS, FRAME_B);
    let (repeat_count, repeat_exit) = repeat.run("RtlCaptureStackBackTrace", &[1, 2, OUTPUT, HASH]);
    assert_eq!(repeat_exit, ExitReason::Halt);
    assert_eq!(repeat_count, count);
    assert_eq!(read_u32(&repeat, HASH), hash);

    // A different pointer changes the synthetic diagnostic hash.
    let mut changed = guest_with_chain(IMPORTS, FRAME_C);
    let (changed_count, changed_exit) =
        changed.run("RtlCaptureStackBackTrace", &[1, 2, OUTPUT, HASH]);
    assert_eq!(changed_exit, ExitReason::Halt);
    assert_eq!(changed_count, count);
    assert_eq!(read_u64(&changed, OUTPUT + 8), FRAME_C);
    assert_ne!(read_u32(&changed, HASH), hash);
}

#[test]
fn the_first_frame_is_the_call_site_and_a_null_hash_is_suppressed() {
    let mut guest = guest_with_chain(IMPORTS, FRAME_B);
    let (count, exit) = guest.run("RtlCaptureStackBackTrace", &[0, 2, OUTPUT, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(count, 2);
    assert_eq!(read_u64(&guest, OUTPUT), first_return());
    assert_eq!(read_u64(&guest, OUTPUT + 8), FRAME_A);
}

#[test]
fn zero_frames_and_excessive_skips_write_no_pointers() {
    for (skip, capture) in [(0u64, 0u64), (100, 2)] {
        let mut guest = guest_with_chain(IMPORTS, FRAME_B);
        let (count, exit) = guest.run("RtlCaptureStackBackTrace", &[skip, capture, OUTPUT, HASH]);
        assert_eq!(exit, ExitReason::Halt);
        assert_eq!(count, 0);
        assert_eq!(read_u64(&guest, OUTPUT), SENTINEL);
        assert_eq!(read_u32(&guest, HASH), 0);
    }
}

#[test]
fn an_unwritable_output_faults_before_any_store() {
    let mut guest = guest_with_chain(IMPORTS, FRAME_B);
    let (_, exit) = guest.run("RtlCaptureStackBackTrace", &[0, 2, u64::MAX, HASH]);
    assert!(matches!(exit, ExitReason::MemoryFault(_)));
    assert_eq!(read_u32(&guest, HASH), 0xDEAD_BEEF);
}

#[test]
fn documented_api_sets_bind_the_synthetic_service() {
    let bytes = build_image(API_SET_IMPORTS, &[]).0;
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    let entry = report
        .imports
        .iter()
        .find(|entry| entry.dll == RTL_SUPPORT && entry.symbol == "RtlCaptureStackBackTrace")
        .unwrap();
    assert_eq!(entry.canonical_module.as_deref(), Some(KERNEL32));
    assert_eq!(entry.service_status, Some(ServiceStatus::Partial));

    let (bytes, _) = build_image(&[(NTDLL, "RtlCaptureStackBackTrace")], &[]);
    let report = probe_pe_bytes(&bytes, &ProbeConfig::default()).unwrap();
    assert_eq!(report.import_error, None);
    let entry = report
        .imports
        .iter()
        .find(|entry| entry.dll == NTDLL && entry.symbol == "RtlCaptureStackBackTrace")
        .unwrap();
    assert_eq!(entry.canonical_module.as_deref(), Some(KERNEL32));

    // The original guest reaches the same service through the API-set alias.
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    assert!(
        registry
            .resolve(
                RTL_SUPPORT,
                &xenora_loader::import_table::ImportName::Name(
                    "RtlCaptureStackBackTrace".to_owned()
                ),
            )
            .is_some()
    );

    let mut guest = guest_with_chain(API_SET_IMPORTS, FRAME_B);
    let (count, exit) = guest.run("RtlCaptureStackBackTrace", &[1, 1, OUTPUT, 0]);
    assert_eq!(exit, ExitReason::Halt);
    assert_eq!(count, 1);
    assert_eq!(read_u64(&guest, OUTPUT), FRAME_A);
}
