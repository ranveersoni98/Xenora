//! Integration conformance for the MSVCP istream integer extraction surface.
//!
//! The guests the operator serves are ordinary compiled iostreams programs;
//! these tests build the documented object layout in guest memory directly
//! and invoke the registered handlers exactly as the generated integration
//! harness does, verifying the extraction arithmetic the Microsoft STL
//! documents: whitespace skipping, base detection, saturation on overflow
//! and the failbit contract.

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
const DEC: u32 = 0x0200;
const STREAMBUF_GNEXT_PTR: u64 = 40;
const STREAMBUF_GCOUNT_PTR: u64 = 56;

const EXTRACT_I32: &str = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAH@Z";
const EXTRACT_U32: &str = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAI@Z";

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
fn extraction_skips_whitespace_and_honors_base_flags() {
    let mut extraction = setup(b"  -42 0x1a", SKIPWS | DEC);
    assert_eq!(invoke(&mut extraction, EXTRACT_I32), extraction.istream);
    assert_eq!(
        extraction.memory.read_u32(extraction.out).unwrap() as i32,
        -42
    );
    assert_eq!(state(&extraction), GOODBIT);

    extraction
        .memory
        .write_u32(extraction.istream + ISTREAM_IOS + IOS_FLAGS_OFFSET, SKIPWS)
        .unwrap();
    assert_eq!(invoke(&mut extraction, EXTRACT_U32), extraction.istream);
    assert_eq!(extraction.memory.read_u32(extraction.out).unwrap(), 0x1a);
    assert_eq!(state(&extraction), EOFBIT);
}

#[test]
fn extraction_reads_auto_base_zero_as_a_complete_integer() {
    let mut extraction = setup(b"0", SKIPWS);
    assert_eq!(invoke(&mut extraction, EXTRACT_U32), extraction.istream);
    assert_eq!(extraction.memory.read_u32(extraction.out).unwrap(), 0);
    assert_eq!(state(&extraction), EOFBIT);
}

#[test]
fn extraction_sets_failbit_on_overflow_and_empty_input() {
    let mut extraction = setup(b"99999999999999", SKIPWS | DEC);
    assert_eq!(invoke(&mut extraction, EXTRACT_I32), extraction.istream);
    assert_eq!(
        extraction.memory.read_u32(extraction.out).unwrap() as i32,
        i32::MAX
    );
    assert_eq!(state(&extraction), FAILBIT | EOFBIT);

    let mut empty = setup(b"   ", SKIPWS | DEC);
    assert_eq!(invoke(&mut empty, EXTRACT_I32), empty.istream);
    assert_eq!(state(&empty), FAILBIT | EOFBIT);
}

#[test]
fn boolean_extraction_keeps_the_existing_registered_behavior() {
    let symbol = "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEA_N@Z";
    for (input, expected, flags) in [
        (&b"0"[..], 0, EOFBIT),
        (&b"1"[..], 1, EOFBIT),
        (&b"2"[..], 1, EOFBIT | FAILBIT),
    ] {
        let mut extraction = setup(input, SKIPWS | DEC);
        assert_eq!(invoke(&mut extraction, symbol), extraction.istream);
        assert_eq!(extraction.memory.read_u8(extraction.out).unwrap(), expected);
        assert_eq!(state(&extraction), flags);
    }
}
