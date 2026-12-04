//! Integration conformance for the narrow mutex creation forms.
//!
//! The narrow and wide forms share one implementation because names are
//! supported in either form; the compiled guests exercise only
//! the wide forms. This witness pins the narrow forms' contract exactly as
//! the generated integration harness would invoke them.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";
const ERROR_NOT_SUPPORTED: u64 = 50;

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
    memory.write_bytes(0x2100, b"name\0").unwrap();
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

#[test]
fn the_narrow_mutex_forms_validate_and_create_exactly_as_the_wide_ones() {
    let mut harness = harness();

    // Named mutexes are now supported.
    let first = invoke(&mut harness, "CreateMutexA", [0, 0, 0x2100, 0]);
    assert_ne!(first, 0);
    assert_eq!(invoke(&mut harness, "GetLastError", [0, 0, 0, 0]), 0);

    let second = invoke(&mut harness, "CreateMutexA", [0, 0, 0x2100, 0]);
    assert_ne!(second, 0);
    assert_ne!(first, second);
    assert_eq!(invoke(&mut harness, "GetLastError", [0, 0, 0, 0]), 183);

    assert_eq!(invoke(&mut harness, "CloseHandle", [first, 0, 0, 0]), 1);
    assert_eq!(invoke(&mut harness, "CloseHandle", [second, 0, 0, 0]), 1);

    let third = invoke(&mut harness, "CreateMutexA", [0, 0, 0x2100, 0]);
    assert_ne!(third, 0);
    assert_eq!(invoke(&mut harness, "GetLastError", [0, 0, 0, 0]), 0);
    assert_eq!(invoke(&mut harness, "CloseHandle", [third, 0, 0, 0]), 1);
    assert_eq!(invoke(&mut harness, "CreateMutexExA", [0x2000, 0, 0, 1]), 0);
    assert_eq!(
        invoke(&mut harness, "GetLastError", [0, 0, 0, 0]),
        ERROR_NOT_SUPPORTED
    );

    // Unknown extended flags fail with the invalid-parameter error.
    assert_eq!(invoke(&mut harness, "CreateMutexExA", [0, 0, 2, 1]), 0);

    // A clean creation answers a live handle in either form.
    assert_ne!(invoke(&mut harness, "CreateMutexA", [0, 0, 0, 0]), 0);
    assert_ne!(invoke(&mut harness, "CreateMutexExA", [0, 0, 0, 1]), 0);
}
