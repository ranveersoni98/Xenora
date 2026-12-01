//! Integration conformance for the kernel32 heap-compaction query.
//!
//! Heap allocations use separate guest memory regions with no free-block
//! list to compact, so HeapCompact answers zero for both a valid heap and
//! an invalid handle exactly as the module documentation bounds the service.
//! The test invokes the registered service handler directly exactly as the
//! generated integration harness does.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const KERNEL32: &str = "kernel32.dll";

#[test]
fn heap_compact_always_reports_no_compaction() {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut cpu = CpuState::new(0x1000, 0x8000);

    let desc = registry
        .binding(KERNEL32, "HeapCompact")
        .expect("HeapCompact not registered");
    for handle in [0x1_0000, 0, 0xdead] {
        let args = Win64Args {
            rcx: handle,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x8000,
        };
        let answer = (desc.handler)(&args, &mut cpu, &mut memory)
            .unwrap_or_else(|reason| panic!("HeapCompact failed: {reason:?}"));
        assert_eq!(answer, 0);
    }
}
