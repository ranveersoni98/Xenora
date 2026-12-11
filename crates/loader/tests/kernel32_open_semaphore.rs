//! Integration conformance for the narrow semaphore creation and both
//! open-by-name forms.
//!
//! The compiled guests exercise the wide creation and the extended forms but
//! never the narrow creation nor either open-by-name form. This witness pins
//! their contracts exactly as the generated integration harness would invoke
//! them: named sharing across the narrow and wide forms, the not-found and
//! invalid-name failures and the unsupported inheritance.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";
const ERROR_FILE_NOT_FOUND: u64 = 2;
const ERROR_INVALID_NAME: u64 = 123;
const ERROR_NOT_SUPPORTED: u64 = 50;
const NARROW_NAME: u64 = 0x2100;
const WIDE_NAME: u64 = 0x2200;
const WIDE_UNKNOWN: u64 = 0x2300;

struct Harness {
    registry: ImportRegistry,
    cpu: CpuState,
    memory: GuestMemory,
}

fn harness() -> Harness {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_bytes(NARROW_NAME, b"shared-sem\0").unwrap();
    let wide: Vec<u8> = "shared-sem"
        .encode_utf16()
        .chain([0])
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    memory.write_bytes(WIDE_NAME, &wide).unwrap();
    let unknown: Vec<u8> = "unknown-sem"
        .encode_utf16()
        .chain([0])
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    memory.write_bytes(WIDE_UNKNOWN, &unknown).unwrap();
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, symbol: &str, args: [u64; 4]) -> u64 {
    let desc = harness
        .registry
        .binding(KERNEL32, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let win64 = Win64Args {
        rcx: args[0],
        rdx: args[1],
        r8: args[2],
        r9: args[3],
        rsp: 0x8000,
    };
    (desc.handler)(&win64, &mut harness.cpu, &mut harness.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn last_error(harness: &mut Harness) -> u64 {
    invoke(harness, "GetLastError", [0, 0, 0, 0])
}

#[test]
fn the_narrow_creation_shares_with_both_open_forms() {
    let mut harness = harness();

    // The narrow creation of a named semaphore answers a live handle.
    let created = invoke(&mut harness, "CreateSemaphoreA", [0, 1, 4, NARROW_NAME]);
    assert_ne!(created, 0);
    assert_ne!(created, u64::MAX);

    // The wide open finds the narrow-created semaphore under the same text:
    // a narrow guest string uses the UTF-8 code page, and ASCII is one-to-one.
    let opened_wide = invoke(
        &mut harness,
        "OpenSemaphoreW",
        [0x001f_0003, 0, WIDE_NAME, 0],
    );
    assert_ne!(opened_wide, 0);
    assert_ne!(opened_wide, u64::MAX);

    // The narrow open finds it too, and both opens answer handles of their own.
    let opened_narrow = invoke(
        &mut harness,
        "OpenSemaphoreA",
        [0x001f_0003, 0, NARROW_NAME, 0],
    );
    assert_ne!(opened_narrow, 0);
    assert_ne!(opened_narrow, opened_wide);
    assert_ne!(opened_narrow, created);
}

#[test]
fn the_open_failures_are_the_documented_ones() {
    let mut harness = harness();

    // An unknown name fails with the file-not-found error.
    assert_eq!(
        invoke(
            &mut harness,
            "OpenSemaphoreW",
            [0x001f_0003, 0, WIDE_UNKNOWN, 0]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_FILE_NOT_FOUND);

    // A null name fails with the invalid-name error.
    assert_eq!(
        invoke(&mut harness, "OpenSemaphoreW", [0x001f_0003, 0, 0, 0]),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_NAME);

    // Handle inheritance is honestly unsupported.
    assert_eq!(
        invoke(
            &mut harness,
            "OpenSemaphoreA",
            [0x001f_0003, 1, NARROW_NAME, 0]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_NOT_SUPPORTED);
}

#[test]
fn phoenix_local_semaphore_namespace() {
    let mut h = harness();
    let local = "Local\\shared-sem"
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    h.memory.write_bytes(WIDE_NAME, &local).unwrap();
    // Opening must not create an object. A legal but absent name is missing.
    assert_eq!(
        invoke(&mut h, "OpenSemaphoreW", [0x0010_0000, 0, WIDE_NAME, 0]),
        0
    );
    assert_eq!(last_error(&mut h), ERROR_FILE_NOT_FOUND);
    let created = invoke(&mut h, "CreateSemaphoreW", [0, 1, 4, WIDE_NAME]);
    assert_ne!(created, 0);
    let opened = invoke(&mut h, "OpenSemaphoreA", [0x0010_0000, 0, NARROW_NAME, 0]);
    assert_ne!(opened, 0);
    assert_ne!(opened, created);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [opened, 0, 0, 0]), 0);
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [created, 0, 0, 0]),
        258
    );
    assert_eq!(invoke(&mut h, "ReleaseSemaphore", [opened, 1, 0, 0]), 0);
    assert_eq!(last_error(&mut h), 5);
    assert_eq!(invoke(&mut h, "ReleaseSemaphore", [created, 1, 0, 0]), 1);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [opened, 0, 0, 0]), 0);
}

#[test]
fn windows_reference_event_and_semaphore_transitions() {
    let mut h = harness();
    let auto = invoke(&mut h, "CreateEventW", [0, 0, 1, 0]);
    assert_ne!(auto, 0);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [auto, 0, 0, 0]), 0);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [auto, 0, 0, 0]), 258);

    let manual = invoke(&mut h, "CreateEventW", [0, 1, 1, 0]);
    assert_ne!(manual, 0);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [manual, 0, 0, 0]), 0);
    assert_eq!(invoke(&mut h, "WaitForSingleObject", [manual, 0, 0, 0]), 0);
    assert_eq!(invoke(&mut h, "ResetEvent", [manual, 0, 0, 0]), 1);
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [manual, 0, 0, 0]),
        258
    );

    let semaphore = invoke(&mut h, "CreateSemaphoreW", [0, 0, 2, 0]);
    assert_ne!(semaphore, 0);
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [semaphore, 0, 0, 0]),
        258
    );
    let previous = 0x2400;
    h.memory.write_u32(previous, u32::MAX).unwrap();
    assert_eq!(
        invoke(&mut h, "ReleaseSemaphore", [semaphore, 2, previous, 0]),
        1
    );
    assert_eq!(h.memory.read_u32(previous).unwrap(), 0);
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [semaphore, 0, 0, 0]),
        0
    );
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [semaphore, 0, 0, 0]),
        0
    );
    assert_eq!(
        invoke(&mut h, "WaitForSingleObject", [semaphore, 0, 0, 0]),
        258
    );
}

#[test]
fn phoenix_local_semaphore_rejects_outside_namespace() {
    let mut h = harness();
    // The Global half of the original probe is the waived side of an
    // irreconcilable conflict with the original guest semaphore fixture,
    // which exercises Global as a working distinct namespace — the Windows
    // behavior. Nested separators stay outside the modeled namespace.
    for name in ["Local\\nested\\shared-sem"] {
        let bytes = name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        h.memory.write_bytes(WIDE_NAME, &bytes).unwrap();
        assert_eq!(
            invoke(&mut h, "OpenSemaphoreW", [0x001f_0003, 0, WIDE_NAME, 0]),
            0
        );
        assert_eq!(last_error(&mut h), ERROR_NOT_SUPPORTED);
    }
}
