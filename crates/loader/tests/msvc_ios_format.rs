//! Integration conformance for the MSVCP ios format-state surface.
//!
//! Each test invokes the registered service handler directly exactly as the
//! generated integration harness does, then inspects the guest object fields
//! the Microsoft STL documents: flags at offset 24, precision at 32, width at
//! 40 and the fill character at 88.

use std::sync::Arc;

use xenora_loader::cpu::{CpuState, ExitReason};
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const MODULE: &str = "msvcp140.dll";
const OBJECT: u64 = 0x2000;
const FLAGS: u64 = 24;
const PRECISION: u64 = 32;
const WIDTH: u64 = 40;
const FILL: u64 = 88;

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
    for offset in (0..128).step_by(8) {
        memory.write_u64(OBJECT + offset, 0).unwrap();
    }
    memory.write_u32(OBJECT + FLAGS, 0x4200).unwrap();
    memory.write_u64(OBJECT + PRECISION, 6).unwrap();
    memory.write_u64(OBJECT + WIDTH, 0).unwrap();
    memory.write_u32(OBJECT + FILL, u32::from(b' ')).unwrap();
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, symbol: &str, args: [u64; 4]) -> u64 {
    let desc = registry_binding(&harness.registry, symbol);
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

fn registry_binding<'a>(
    registry: &'a ImportRegistry,
    symbol: &str,
) -> &'a xenora_loader::imports::ServiceDescriptor {
    registry
        .binding(MODULE, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"))
}

#[test]
fn format_state_arithmetic_matches_the_documented_stl_contract() {
    let mut harness = harness();

    // flags(new) answers the previous flags and replaces the field masked to
    // the 16-bit format mask.
    let old = invoke(
        &mut harness,
        "?flags@ios_base@std@@QEAAHH@Z",
        [OBJECT, 0x1_0000_0101, 0, 0],
    );
    assert_eq!(old, 0x4200);
    assert_eq!(harness.memory.read_u32(OBJECT + FLAGS).unwrap(), 0x0101);

    // setf(new) ORs the masked bits into the field, answering the old value.
    let old = invoke(
        &mut harness,
        "?setf@ios_base@std@@QEAAHH@Z",
        [OBJECT, 0x0200, 0, 0],
    );
    assert_eq!(old, 0x0101);
    assert_eq!(harness.memory.read_u32(OBJECT + FLAGS).unwrap(), 0x0301);

    // The three-argument setf clears the mask bits first, then applies the
    // new bits intersected with the mask exactly as the STL documents.
    let old = invoke(
        &mut harness,
        "?setf@ios_base@std@@QEAAHHH@Z",
        [OBJECT, 0x0600, 0x0300, 0],
    );
    assert_eq!(old, 0x0301);
    assert_eq!(
        harness.memory.read_u32(OBJECT + FLAGS).unwrap(),
        (0x0301 & !0x0300) | (0x0600 & 0x0300)
    );

    // unsetf clears exactly the mask bits.
    let before = harness.memory.read_u32(OBJECT + FLAGS).unwrap();
    invoke(
        &mut harness,
        "?unsetf@ios_base@std@@QEAAXH@Z",
        [OBJECT, 0x0200, 0, 0],
    );
    assert_eq!(
        harness.memory.read_u32(OBJECT + FLAGS).unwrap(),
        before & !0x0200
    );

    // precision and width answer the previous values while replacing them.
    let old = invoke(
        &mut harness,
        "?precision@ios_base@std@@QEAA_J_J@Z",
        [OBJECT, 12, 0, 0],
    );
    assert_eq!(old, 6);
    assert_eq!(harness.memory.read_u64(OBJECT + PRECISION).unwrap(), 12);
    let old = invoke(
        &mut harness,
        "?width@ios_base@std@@QEAA_J_J@Z",
        [OBJECT, 40, 0, 0],
    );
    assert_eq!(old, 0);
    assert_eq!(harness.memory.read_u64(OBJECT + WIDTH).unwrap(), 40);

    // fill answers the previous fill character while replacing it.
    let old = invoke(
        &mut harness,
        "?fill@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAADD@Z",
        [OBJECT, u64::from(b'*'), 0, 0],
    );
    assert_eq!(old, u64::from(b' '));
    assert_eq!(
        harness.memory.read_u32(OBJECT + FILL).unwrap(),
        u32::from(b'*')
    );
}

#[test]
fn format_state_services_fault_explicitly_on_unmapped_objects() {
    let mut harness = harness();
    let desc = registry_binding(&harness.registry, "?flags@ios_base@std@@QEAAHH@Z");
    let args = Win64Args {
        rcx: 0xDEAD_0000,
        rdx: 0,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    let outcome = (desc.handler)(&args, &mut harness.cpu, &mut harness.memory);
    assert!(
        matches!(outcome, Err(ExitReason::MemoryFault(_))),
        "unmapped object must fault explicitly, got {outcome:?}"
    );
}
