//! Integration conformance for GetSecurityInfo, the security-descriptor
//! query of a machine with one identity and no access control lists.
//!
//! The service answers the error code itself rather than zero on failure,
//! allocates the fixed SID copies from the process heap, and honestly
//! refuses the ACL shapes the machine does not model. This witness pins
//! those contracts exactly as the generated integration harness would
//! invoke them.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const MODULE: &str = "advapi32.dll";
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_NOT_SUPPORTED: u64 = 50;
const OWNER_OUT: u64 = 0x2100;
const GROUP_OUT: u64 = 0x2200;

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
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, args: [u64; 4], stack: [u64; 4]) -> u64 {
    let desc = harness
        .registry
        .binding(MODULE, "GetSecurityInfo")
        .expect("GetSecurityInfo not registered");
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
        .unwrap_or_else(|reason| panic!("GetSecurityInfo failed: {reason:?}"))
}

#[test]
fn the_query_answers_the_one_identity_and_refuses_acls() {
    let mut harness = harness();

    // A null handle is an invalid parameter, answered as the error itself.
    assert_eq!(
        invoke(&mut harness, [0, 0, 1, OWNER_OUT], [0, 0, 0, 0]),
        ERROR_INVALID_PARAMETER
    );

    // Unknown information bits are invalid parameters.
    assert_eq!(
        invoke(&mut harness, [0x1000, 0, 0x10, OWNER_OUT], [0, 0, 0, 0]),
        ERROR_INVALID_PARAMETER
    );

    // The DACL shape is honestly refused because the machine models no ACLs.
    assert_eq!(
        invoke(&mut harness, [0x1000, 0, 4, 0], [0, 0, 0, 0]),
        ERROR_NOT_SUPPORTED
    );

    // Asking for the owner writes a heap-allocated copy of the machine SID.
    assert_eq!(
        invoke(&mut harness, [0x1000, 0, 1, OWNER_OUT], [0, 0, 0, 0]),
        0
    );
    let owner = harness.memory.read_u64(OWNER_OUT).unwrap();
    assert_ne!(owner, 0);
    let mut sid = [0u8; 12];
    harness.memory.read_bytes(owner, &mut sid).unwrap();
    assert_eq!(sid, [1, 1, 0, 0, 0, 0, 0, 5, 0xE8, 0x03, 0, 0]);

    // Owner and group together answer two independent allocations.
    assert_eq!(
        invoke(
            &mut harness,
            [0x1000, 0, 3, OWNER_OUT],
            [GROUP_OUT, 0, 0, 0]
        ),
        0
    );
    let group = harness.memory.read_u64(GROUP_OUT).unwrap();
    assert_ne!(group, 0);
    assert_ne!(group, owner);
}
