//! Integration conformance for the MSVCP classic ctype surface.
//!
//! Direct handler invocation exactly as the generated integration harness
//! does, verifying the documented `_Getctype` structure answer, the ASCII
//! case conversion and the locale-vector rejection quirk.

use std::sync::Arc;

use xenora_loader::cpu::{CpuState, ExitReason};
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const MODULE: &str = "msvcp140.dll";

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
        .map_region(0x10_0000, 0x8000, MemoryPermissions::READ_WRITE)
        .expect("map");
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke(harness: &mut Harness, symbol: &str, rcx: u64, rdx: u64) -> u64 {
    let desc = harness
        .registry
        .binding(MODULE, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let args = Win64Args {
        rcx,
        rdx,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    (desc.handler)(&args, &mut harness.cpu, &mut harness.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

#[test]
fn getctype_answers_the_documented_structure_with_a_classic_table() {
    let mut harness = harness();
    let result = 0x10_0000u64;
    assert_eq!(invoke(&mut harness, "_Getctype", result, 0), result);
    // The documented _Ctype structure: the first field is zero, the table
    // pointer follows, then the deletion flag.
    assert_eq!(harness.memory.read_u32(result).unwrap(), 0);
    let table = harness.memory.read_u64(result + 8).unwrap();
    assert_ne!(table, 0);
    let deletion = harness.memory.read_u32(result + 16).unwrap();
    assert!(deletion <= 1);
    // The classic table classifies exactly as the CRT documents: digits are
    // DIGIT|HEX, uppercase ASCII is UPPER, space is SPACE|BLANK.
    let digit = harness.memory.read_u16(table + (b'0' as u64) * 2).unwrap();
    assert_eq!(digit & 0x4, 0x4, "digit bit");
    assert_eq!(digit & 0x80, 0x80, "hex bit");
    let upper = harness.memory.read_u16(table + (b'A' as u64) * 2).unwrap();
    assert_eq!(upper & 0x1, 0x1, "upper bit");
    let space = harness.memory.read_u16(table + (b' ' as u64) * 2).unwrap();
    assert_eq!(space & 0x8, 0x8, "space bit");
    assert_eq!(space & 0x40, 0x40, "blank bit");
}

#[test]
fn case_conversion_converts_ascii_and_passes_other_values_through() {
    let mut harness = harness();
    assert_eq!(
        invoke(&mut harness, "_Tolower", u64::from(b'A'), 0),
        u64::from(b'a')
    );
    assert_eq!(
        invoke(&mut harness, "_Toupper", u64::from(b'a'), 0),
        u64::from(b'A')
    );
    // Non-letters pass through unchanged exactly as documented.
    assert_eq!(
        invoke(&mut harness, "_Tolower", u64::from(b'0'), 0),
        u64::from(b'0')
    );
    assert_eq!(
        invoke(&mut harness, "_Toupper", u64::from(b'Z'), 0),
        u64::from(b'Z')
    );
}

#[test]
fn case_conversion_rejects_a_named_locale_vector() {
    let mut harness = harness();
    // A locale vector whose name pointer is nonzero must hit the limit
    // answer exactly as the handwritten body did.
    let vector = 0x10_1000u64;
    harness.memory.write_u64(vector + 24, 1).unwrap();
    let desc = harness.registry.binding(MODULE, "_Tolower").unwrap();
    let args = Win64Args {
        rcx: u64::from(b'a'),
        rdx: vector,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    let outcome = (desc.handler)(&args, &mut harness.cpu, &mut harness.memory);
    assert!(
        matches!(outcome, Err(ExitReason::IllegalInstruction(0xFE))),
        "named locale vector must hit the limit answer, got {outcome:?}"
    );
}
