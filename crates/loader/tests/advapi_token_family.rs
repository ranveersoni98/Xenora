//! Integration conformance for the token services the compiled guests never
//! exercised: duplication, SID comparison, access checking, membership and
//! the honest refusal of identity reprogramming.
//!
//! The machine has exactly one identity and no access control lists, so
//! these services answer fixed machine truth; this witness pins those
//! contracts exactly as the generated integration harness would invoke them.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const MODULE: &str = "advapi32.dll";
const MACHINE_TOKEN: u64 = 0x70C0DE;
const MACHINE_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 0xE8, 0x03, 0, 0];
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_NOT_SUPPORTED: u64 = 50;
const OUT: u64 = 0x2100;
const SID_A: u64 = 0x2200;
const MAPPING: u64 = 0x2300;
const PRIV_LEN: u64 = 0x2400;
const GRANTED: u64 = 0x2500;
const STATUS_OUT: u64 = 0x2600;
const DESCRIPTOR: u64 = 0x2700;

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
    memory.write_bytes(SID_A, &MACHINE_SID).unwrap();
    // A generic mapping: read 1, write 2, execute 4, all 7.
    for (index, value) in [1u32, 2, 4, 7].iter().enumerate() {
        memory
            .write_u32(MAPPING + (index as u64) * 4, *value)
            .unwrap();
    }
    memory.write_u32(PRIV_LEN, 16).unwrap();
    memory.write_u32(DESCRIPTOR, 1).unwrap();
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, symbol: &str, args: [u64; 4], stack: [u64; 4]) -> u64 {
    let desc = harness
        .registry
        .binding(MODULE, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let win64 = Win64Args {
        rcx: args[0],
        rdx: args[1],
        r8: args[2],
        r9: args[3],
        rsp: 0x8000,
    };
    for (index, value) in stack.iter().enumerate() {
        harness
            .memory
            .write_u64(0x8000 + 0x28 + (index as u64) * 8, *value)
            .unwrap();
    }
    (desc.handler)(&win64, &mut harness.cpu, &mut harness.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn last_error(harness: &mut Harness) -> u64 {
    let desc = harness
        .registry
        .binding("kernel32.dll", "GetLastError")
        .unwrap();
    let win64 = Win64Args {
        rcx: 0,
        rdx: 0,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    (desc.handler)(&win64, &mut harness.cpu, &mut harness.memory).unwrap()
}

#[test]
fn duplicate_and_membership_answer_the_one_identity() {
    let mut harness = harness();

    // Duplicating a foreign token is an invalid handle.
    assert_eq!(
        invoke(&mut harness, "DuplicateToken", [0xDEAD, 0, OUT, 0], [0; 4]),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_HANDLE);

    // Duplicating the machine token answers a distinct, live handle:
    // never the source handle again, so each token closes independently.
    assert_eq!(
        invoke(
            &mut harness,
            "DuplicateToken",
            [MACHINE_TOKEN, 0, OUT, 0],
            [0; 4]
        ),
        1
    );
    let duplicate = harness.memory.read_u64(OUT).unwrap();
    assert_ne!(duplicate, 0);
    assert_ne!(duplicate, MACHINE_TOKEN);

    // An out-of-range impersonation level is ERROR_INVALID_PARAMETER.
    assert_eq!(
        invoke(
            &mut harness,
            "DuplicateToken",
            [MACHINE_TOKEN, 99, OUT, 0],
            [0; 4]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_PARAMETER);

    // The machine user's own SID is a member of the machine token.
    assert_eq!(
        invoke(
            &mut harness,
            "CheckTokenMembership",
            [MACHINE_TOKEN, SID_A, OUT, 0],
            [0; 4]
        ),
        1
    );
    assert_eq!(harness.memory.read_u32(OUT).unwrap(), 1);

    // A null token means the thread's token, which is the same one.
    assert_eq!(
        invoke(
            &mut harness,
            "CheckTokenMembership",
            [0, SID_A, OUT, 0],
            [0; 4]
        ),
        1
    );
    assert_eq!(harness.memory.read_u32(OUT).unwrap(), 1);

    // A foreign token is an invalid handle; a null SID a parameter failure.
    assert_eq!(
        invoke(
            &mut harness,
            "CheckTokenMembership",
            [0xDEAD, SID_A, OUT, 0],
            [0; 4]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_HANDLE);
    assert_eq!(
        invoke(&mut harness, "CheckTokenMembership", [0, 0, OUT, 0], [0; 4]),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_PARAMETER);
}

#[test]
fn equal_sid_compares_byte_for_byte() {
    let mut harness = harness();

    // The machine SID equals itself.
    assert_eq!(
        invoke(&mut harness, "EqualSid", [SID_A, SID_A, 0, 0], [0; 4]),
        1
    );

    // A differing SID does not.
    harness.memory.write_u8(SID_A + 8, 0xE9).unwrap();
    assert_eq!(
        invoke(&mut harness, "EqualSid", [SID_A, 0, 0, 0], [0; 4]),
        0
    );
    harness.memory.write_u8(SID_A + 8, 0xE8).unwrap();
}

#[test]
fn access_check_grants_through_the_generic_mapping() {
    let mut harness = harness();

    // A foreign token is an invalid handle.
    assert_eq!(
        invoke(
            &mut harness,
            "AccessCheck",
            [DESCRIPTOR, 0xDEAD, 1, MAPPING],
            [0, PRIV_LEN, GRANTED, STATUS_OUT]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_HANDLE);

    // GENERIC_READ (0x80000000) maps through the caller's mapping to 1, and
    // the machine grants it because nothing here restricts anything.
    assert_eq!(
        invoke(
            &mut harness,
            "AccessCheck",
            [DESCRIPTOR, MACHINE_TOKEN, 0x8000_0001, MAPPING],
            [0, PRIV_LEN, GRANTED, STATUS_OUT]
        ),
        1
    );
    // granted = (desired & !0xF0000000) | generic_read = 1 | 1 = 1
    assert_eq!(harness.memory.read_u32(GRANTED).unwrap(), 1);
    assert_eq!(harness.memory.read_u32(STATUS_OUT).unwrap(), 1);

    // GENERIC_WRITE | GENERIC_EXECUTE maps to 2 | 4 = 6, plus specific bits.
    assert_eq!(
        invoke(
            &mut harness,
            "AccessCheck",
            [DESCRIPTOR, MACHINE_TOKEN, 0x6000_0008, MAPPING],
            [0, PRIV_LEN, GRANTED, STATUS_OUT]
        ),
        1
    );
    assert_eq!(harness.memory.read_u32(GRANTED).unwrap(), 8 | 2 | 4);
}

#[test]
fn set_token_information_is_honestly_unsupported() {
    let mut harness = harness();

    // A foreign token is an invalid handle even for the refusal.
    assert_eq!(
        invoke(
            &mut harness,
            "SetTokenInformation",
            [0xDEAD, 0, 0, 0],
            [0; 4]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_INVALID_HANDLE);

    // Reprogramming the one fixed identity is honestly refused.
    assert_eq!(
        invoke(
            &mut harness,
            "SetTokenInformation",
            [MACHINE_TOKEN, 0, 0, 0],
            [0; 4]
        ),
        0
    );
    assert_eq!(last_error(&mut harness), ERROR_NOT_SUPPORTED);
}
