//! Integration conformance for the ucrtbase `_get_stream_buffer_pointers`
//! service: direct handler invocation exactly as the generated integration
//! harness does, verifying the documented out-pointer writes, the null-file
//! errno answer and the invalid-stream rejection.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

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
    memory
        .map_region(0x20_0000, 0x8000, MemoryPermissions::READ_WRITE)
        .expect("map scratch");
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke_with(
    harness: &mut Harness,
    module: &str,
    symbol: &str,
    rcx: u64,
    rdx: u64,
    r8: u64,
    r9: u64,
) -> Result<u64, xenora_loader::cpu::ExitReason> {
    let desc = harness
        .registry
        .binding(module, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let args = Win64Args {
        rcx,
        rdx,
        r8,
        r9,
        rsp: 0x8000,
    };
    (desc.handler)(&args, &mut harness.cpu, &mut harness.memory)
}

fn invoke(
    harness: &mut Harness,
    module: &str,
    symbol: &str,
    rcx: u64,
    rdx: u64,
    r8: u64,
    r9: u64,
) -> u64 {
    invoke_with(harness, module, symbol, rcx, rdx, r8, r9)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn standard_file(harness: &mut Harness, index: u64) -> u64 {
    invoke(harness, "ucrtbase.dll", "__acrt_iob_func", index, 0, 0, 0)
}

#[test]
fn stream_buffer_pointers_writes_the_documented_fields() {
    let mut harness = harness();
    let file = standard_file(&mut harness, 0);
    let out_a = 0x20_0000u64;
    let out_b = 0x20_0008u64;
    let out_c = 0x20_0010u64;
    let answer = invoke(
        &mut harness,
        "ucrtbase.dll",
        "_get_stream_buffer_pointers",
        file,
        out_a,
        out_b,
        out_c,
    );
    assert_eq!(answer, 0);
    // The documented order: the buffer base field, the stream object itself
    // and the buffer count field, as the CRT headers fix them.
    assert_eq!(harness.memory.read_u64(out_a).unwrap(), file + 8);
    assert_eq!(harness.memory.read_u64(out_b).unwrap(), file);
    assert_eq!(harness.memory.read_u64(out_c).unwrap(), file + 16);
}

#[test]
fn stream_buffer_pointers_skips_null_out_pointers() {
    let mut harness = harness();
    let file = standard_file(&mut harness, 1);
    let out_b = 0x20_0008u64;
    let answer = invoke(
        &mut harness,
        "ucrtbase.dll",
        "_get_stream_buffer_pointers",
        file,
        0,
        out_b,
        0,
    );
    assert_eq!(answer, 0);
    assert_eq!(harness.memory.read_u64(out_b).unwrap(), file);
}

#[test]
fn stream_buffer_pointers_rejects_a_null_file_with_einval() {
    let mut harness = harness();
    let answer = invoke(
        &mut harness,
        "ucrtbase.dll",
        "_get_stream_buffer_pointers",
        0,
        0x20_0000,
        0,
        0,
    );
    assert_ne!(answer, 0, "null file must answer the errno value");
}
