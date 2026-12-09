// SPDX-License-Identifier: GPL-3.0-or-later

//! Exercise Xenora's tagged software sparse memory through its guest imports.

mod support;

use std::process::Command;

use support::{Guest, SCRATCH};
use xenora_loader::{ExitReason, MemoryError};

const FIXTURE: &str = "xenora_d3d12_xs_fixture.dll";
const IMPORTS: &[(&str, &str)] = &[
    (FIXTURE, "ConfigureSparseFixture"),
    (FIXTURE, "CommitSparseFixture"),
    (FIXTURE, "QuerySparseUsageFixture"),
    (FIXTURE, "FillGuestMemoryFixture"),
    (FIXTURE, "DecommitSparseFixture"),
    (FIXTURE, "CommitReservedSparseFixture"),
    (FIXTURE, "ReleaseSparseReservation"),
];

const MIB: u64 = 1024 * 1024;
const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65_536;
const REGION: u64 = 32 * MIB;
const LOGICAL_CAP: u64 = 2 * REGION;

#[test]
fn sparse_budget_stress() {
    // Set process-wide budgets only for the re-executed trial, never for a
    // concurrently running test. Ignore unrelated inherited guest settings.
    for resident_mib in [16, 32] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("XENORA_") {
                command.env_remove(key);
            }
        }
        let status = command
            .args(["--ignored", "--exact", "sparse_budget_trial", "--nocapture"])
            .env("XENORA_XMEM_LOGICAL_MIB", "64")
            .env("XENORA_XMEM_RESIDENT_MIB", resident_mib.to_string())
            .status()
            .expect("start the isolated sparse budget trial");
        assert!(
            status.success(),
            "sparse budget trial at {resident_mib} MiB"
        );
    }
}

fn assert_usage(guest: &mut Guest, logical: u64, payload: u64) {
    // Both output words must be written, even when the expected usage is zero.
    guest.memory.write_u64(SCRATCH, u64::MAX).unwrap();
    guest.memory.write_u64(SCRATCH + 8, u64::MAX).unwrap();
    assert_eq!(guest.call("QuerySparseUsageFixture", &[SCRATCH]), 0);
    assert_eq!(
        (guest.u64_at(SCRATCH), guest.u64_at(SCRATCH + 8)),
        (logical, payload)
    );
}

fn assert_bytes(guest: &Guest, scratch: &mut [u8], base: u64, length: u64, expected: u8) {
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(scratch.len() as u64) as usize;
        let bytes = &mut scratch[..count];
        bytes.fill(!expected);
        guest.memory.read_bytes(base + offset, bytes).unwrap();
        if let Some(index) = bytes.iter().position(|&actual| actual != expected) {
            panic!(
                "byte at range offset {:#x}: expected {expected:#04x}, got {:#04x}",
                offset + index as u64,
                bytes[index]
            );
        }
        offset += count as u64;
    }
}

#[test]
#[ignore = "the sparse_budget_stress test supplies bounded subprocess budgets"]
fn sparse_budget_trial() {
    // Check the environment before opening the guest so direct invocations
    // cannot run the witness with a host-derived or unbounded budget.
    assert_eq!(
        std::env::var("XENORA_XMEM_LOGICAL_MIB").as_deref(),
        Ok("64")
    );
    let resident = match std::env::var("XENORA_XMEM_RESIDENT_MIB").as_deref() {
        Ok("16") => 16 * MIB,
        Ok("32") => 32 * MIB,
        _ => panic!("run sparse_budget_stress to select a bounded resident budget"),
    };

    let mut guest = Guest::new(IMPORTS, &[]);
    let mut scratch = vec![0; GRANULARITY as usize];
    assert_eq!(guest.call("ConfigureSparseFixture", &[0x314d5658, 4]), 0);
    assert_usage(&mut guest, 0, 0);
    let first = guest.call("CommitSparseFixture", &[REGION]);
    assert_ne!(first, 0);
    assert_eq!(first % GRANULARITY, 0);
    let second = guest.call("CommitSparseFixture", &[REGION]);
    assert_eq!(second, first + REGION);
    assert_usage(&mut guest, LOGICAL_CAP, 0);
    assert_eq!(guest.call("CommitSparseFixture", &[GRANULARITY]), 0);
    assert_usage(&mut guest, LOGICAL_CAP, 0);

    // Check that the entire span starts at zero while no sparse pages exist.
    assert_bytes(&guest, &mut scratch, first, LOGICAL_CAP, 0);
    assert_usage(&mut guest, LOGICAL_CAP, 0);
    assert_eq!(
        guest.call("FillGuestMemoryFixture", &[first, resident, 0xa5]),
        0
    );
    assert_usage(&mut guest, LOGICAL_CAP, resident);
    assert_bytes(&guest, &mut scratch, first, resident, 0xa5);

    // The failed fill crosses from a committed payload page into an untouched
    // one. At 32 MiB it also crosses the boundary between the two allocations.
    let boundary = first + resident;
    assert_eq!(
        guest.fails("FillGuestMemoryFixture", &[boundary - PAGE / 2, PAGE, 0x3c]),
        ExitReason::MemoryFault(MemoryError::AllocationFailed)
    );
    assert_usage(&mut guest, LOGICAL_CAP, resident);
    assert_bytes(&guest, &mut scratch, first, resident, 0xa5);
    assert_bytes(&guest, &mut scratch, boundary, LOGICAL_CAP - resident, 0);

    assert_eq!(guest.call("DecommitSparseFixture", &[first]), 1);
    assert_usage(&mut guest, REGION, 0);
    assert_eq!(
        guest.memory.read_bytes(first, &mut scratch[..1]),
        Err(MemoryError::UnmappedAddress(first))
    );
    assert_eq!(guest.call("CommitReservedSparseFixture", &[first]), first);
    assert_usage(&mut guest, LOGICAL_CAP, 0);
    assert_bytes(&guest, &mut scratch, first, LOGICAL_CAP, 0);

    // The witness supplies replacement contents after explicit discard and
    // recommit. The guest allocator must not restore the retired payload.
    assert_eq!(
        guest.call("FillGuestMemoryFixture", &[first, resident, 0x5a]),
        0
    );
    assert_usage(&mut guest, LOGICAL_CAP, resident);
    assert_bytes(&guest, &mut scratch, first, resident, 0x5a);
    assert_bytes(&guest, &mut scratch, boundary, LOGICAL_CAP - resident, 0);
    assert_eq!(guest.call("ReleaseSparseReservation", &[first]), 1);
    assert_usage(&mut guest, REGION, 0);
    assert_eq!(guest.call("ReleaseSparseReservation", &[second]), 1);
    assert_usage(&mut guest, 0, 0);

    println!(
        "sparse-budget-stress logical_bytes={LOGICAL_CAP} resident_payload_bytes={resident} exact_bytes=true refusal_atomic=true recommitted=true final_payload_bytes=0"
    );
}
