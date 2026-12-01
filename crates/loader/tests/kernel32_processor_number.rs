//! Integration conformance for the kernel32 current-processor-number query.
//!
//! The simulated machine assigns every runnable thread to virtual processor
//! zero, so the query answers zero for any thread at any time. The test
//! invokes the registered service handler directly exactly as the generated
//! integration harness does.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";

#[test]
fn the_current_processor_number_is_always_zero_on_the_simulated_machine() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut cpu = CpuState::new(0x1000, 0x8000);

    let desc = registry
        .binding(KERNEL32, "GetCurrentProcessorNumber")
        .expect("GetCurrentProcessorNumber not registered");
    let args = Win64Args {
        rcx: 0,
        rdx: 0,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    let answer = (desc.handler)(&args, &mut cpu, &mut memory)
        .unwrap_or_else(|reason| panic!("GetCurrentProcessorNumber failed: {reason:?}"));
    assert_eq!(answer, 0);
}
