//! Integration conformance for the MSVCP istream float and pointer
//! extraction surface, mirroring the integer extraction witness: direct
//! handler invocation against the documented object layout.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const MODULE: &str = "msvcp140.dll";
const ISTREAM_IOS: u64 = 24;
const IOS_STATE_OFFSET: u64 = 16;
const IOS_FLAGS_OFFSET: u64 = 24;
const IOS_RDBUF_OFFSET: u64 = 72;
const GOODBIT: u32 = 0;
const EOFBIT: u32 = 1;
const FAILBIT: u32 = 2;
const SKIPWS: u32 = 0x0001;
const STREAMBUF_GNEXT_PTR: u64 = 40;
const STREAMBUF_GCOUNT_PTR: u64 = 56;

const EXTRACT_F32: &str = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAM@Z";
const EXTRACT_F64: &str = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAN@Z";
const EXTRACT_PTR: &str = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAPEAX@Z";

struct Extraction {
    registry: ImportRegistry,
    cpu: CpuState,
    memory: GuestMemory,
    istream: u64,
    out: u64,
}

fn setup(input: &[u8], flags: u32) -> Extraction {
    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    register_standard_services(&mut registry, state);
    let mut memory = GuestMemory::new();
    let base = 0x10_0000u64;
    memory
        .map_region(base, 0x4000, MemoryPermissions::READ_WRITE)
        .expect("map");
    let istream = base;
    let ios = istream + ISTREAM_IOS;
    let rdbuf = base + 0x1000;
    let gnext_ptr = base + 0x1200;
    let gcount_ptr = base + 0x1208;
    let buf = base + 0x2000;
    let out = base + 0x3000;

    memory.write_bytes(buf, input).expect("write input");
    memory.write_u64(gnext_ptr, buf).expect("write gnext");
    memory
        .write_u32(gcount_ptr, input.len() as u32)
        .expect("write gcount");
    memory
        .write_u64(rdbuf + STREAMBUF_GNEXT_PTR, gnext_ptr)
        .expect("write rdbuf gnext");
    memory
        .write_u64(rdbuf + STREAMBUF_GCOUNT_PTR, gcount_ptr)
        .expect("write rdbuf gcount");
    memory
        .write_u32(ios + IOS_STATE_OFFSET, GOODBIT)
        .expect("write state");
    memory
        .write_u32(ios + IOS_FLAGS_OFFSET, flags)
        .expect("write flags");
    memory
        .write_u64(ios + IOS_RDBUF_OFFSET, rdbuf)
        .expect("write rdbuf");

    Extraction {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
        istream,
        out,
    }
}

fn invoke(extraction: &mut Extraction, symbol: &str) -> u64 {
    let desc = extraction
        .registry
        .binding(MODULE, symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let args = Win64Args {
        rcx: extraction.istream,
        rdx: extraction.out,
        r8: 0,
        r9: 0,
        rsp: 0x8000,
    };
    (desc.handler)(&args, &mut extraction.cpu, &mut extraction.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn state(extraction: &Extraction) -> u32 {
    extraction
        .memory
        .read_u32(extraction.istream + ISTREAM_IOS + IOS_STATE_OFFSET)
        .unwrap()
}

#[test]
fn float_extraction_skips_whitespace_and_parses_decimal() {
    let mut extraction = setup(b"  2.5", SKIPWS);
    assert_eq!(invoke(&mut extraction, EXTRACT_F32), extraction.istream);
    assert_eq!(
        f32::from_bits(extraction.memory.read_u32(extraction.out).unwrap()),
        2.5
    );
    assert_eq!(state(&extraction), EOFBIT);

    let mut double = setup(b"-0.25", SKIPWS);
    assert_eq!(invoke(&mut double, EXTRACT_F64), double.istream);
    assert_eq!(
        f64::from_bits(double.memory.read_u64(double.out).unwrap()),
        -0.25
    );
    assert_eq!(state(&double), EOFBIT);
}

#[test]
fn pointer_extraction_reads_hexadecimal_addresses() {
    let mut extraction = setup(b"0x1a", SKIPWS);
    assert_eq!(invoke(&mut extraction, EXTRACT_PTR), extraction.istream);
    assert_eq!(extraction.memory.read_u64(extraction.out).unwrap(), 0x1a);
    assert_eq!(state(&extraction), EOFBIT);
}

#[test]
fn extraction_sets_failbit_on_empty_input() {
    let mut extraction = setup(b"   ", SKIPWS);
    assert_eq!(invoke(&mut extraction, EXTRACT_F32), extraction.istream);
    assert_eq!(state(&extraction), FAILBIT | EOFBIT);
}
