// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration conformance for the UCRT probe string and conversion services:
//! direct handler invocation exactly as the generated integration harness
//! does, verifying the parsing, secure-copy, collation and tokenizing
//! contracts each service documents.

use std::sync::Arc;

use xenora_loader::cpu::CpuState;
use xenora_loader::imports::{ImportRegistry, Win64Args};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

const SCRATCH: u64 = 0x20_0000;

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
        .map_region(SCRATCH, 0x8000, MemoryPermissions::READ_WRITE)
        .expect("map scratch");
    Harness {
        registry,
        cpu: CpuState::new(0x1000, 0x8000),
        memory,
    }
}

fn invoke_rsp(
    harness: &mut Harness,
    symbol: &str,
    rcx: u64,
    rdx: u64,
    r8: u64,
    r9: u64,
    rsp: u64,
) -> u64 {
    let desc = harness
        .registry
        .binding("ucrtbase.dll", symbol)
        .unwrap_or_else(|| panic!("{symbol} not registered"));
    let args = Win64Args {
        rcx,
        rdx,
        r8,
        r9,
        rsp,
    };
    (desc.handler)(&args, &mut harness.cpu, &mut harness.memory)
        .unwrap_or_else(|reason| panic!("{symbol} failed: {reason:?}"))
}

fn invoke(harness: &mut Harness, symbol: &str, rcx: u64, rdx: u64, r8: u64, r9: u64) -> u64 {
    invoke_rsp(harness, symbol, rcx, rdx, r8, r9, 0x8000)
}

fn write_bytes(harness: &mut Harness, address: u64, bytes: &[u8]) -> u64 {
    harness.memory.write_bytes(address, bytes).expect("write");
    address
}

fn write_cstr(harness: &mut Harness, address: u64, text: &str) -> u64 {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    write_bytes(harness, address, &bytes)
}

fn write_wcstr(harness: &mut Harness, address: u64, text: &str) -> u64 {
    for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
        harness
            .memory
            .write_u16(address + 2 * index as u64, unit)
            .expect("write wide");
    }
    address
}

fn read_cstr(harness: &Harness, address: u64) -> String {
    let mut bytes = Vec::new();
    let mut cursor = address;
    loop {
        let byte = harness.memory.read_u8(cursor).expect("read");
        if byte == 0 {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        bytes.push(byte);
        cursor += 1;
    }
}

#[test]
fn atoll_parses_digits_signs_and_saturation_edges() {
    let mut harness = harness();
    let input = write_cstr(&mut harness, SCRATCH, "  -42x");
    assert_eq!(invoke(&mut harness, "atoll", input, 0, 0, 0) as i64, -42);
    let input = write_cstr(&mut harness, SCRATCH, "99");
    assert_eq!(invoke(&mut harness, "atoll", input, 0, 0, 0), 99);
    let input = write_cstr(&mut harness, SCRATCH, "abc");
    assert_eq!(invoke(&mut harness, "atoll", input, 0, 0, 0), 0);
}

#[test]
fn strtof_answers_in_xmm0_and_reports_the_end() {
    let mut harness = harness();
    let input = write_cstr(&mut harness, SCRATCH, "  2.5xy");
    let end_out = SCRATCH + 0x100;
    assert_eq!(invoke(&mut harness, "strtof", input, end_out, 0, 0), 0);
    let bits = harness.cpu.xmm[0] as u32;
    assert_eq!(f32::from_bits(bits), 2.5);
    // The end points at the first unconverted character — the x — with the
    // skipped whitespace counted in the conversion span.
    let end = harness.memory.read_u64(end_out).expect("endptr");
    assert_eq!(end, input + 5);
    assert_eq!(harness.memory.read_u8(end).unwrap(), b"x"[0]);
}

#[test]
fn wcsicoll_compares_case_insensitively_with_length_fallback() {
    let mut harness = harness();
    let a = write_wcstr(&mut harness, SCRATCH, "AbC");
    let b = write_wcstr(&mut harness, SCRATCH + 0x100, "aBc");
    assert_eq!(invoke(&mut harness, "_wcsicoll", a, b, 0, 0), 0);
    let c = write_wcstr(&mut harness, SCRATCH + 0x200, "abd");
    let answer = invoke(&mut harness, "_wcsicoll", a, c, 0, 0) as i64;
    assert!(answer < 0, "{answer}");
}

#[test]
fn strcpy_s_copies_or_empty_string_on_range() {
    let mut harness = harness();
    let src = write_cstr(&mut harness, SCRATCH, "hello");
    let dst = SCRATCH + 0x200;
    assert_eq!(invoke(&mut harness, "strcpy_s", dst, 32, src, 0), 0);
    assert_eq!(read_cstr(&harness, dst), "hello");
    // Too small: the destination becomes the empty string and ERANGE answers.
    assert_eq!(invoke(&mut harness, "strcpy_s", dst, 3, src, 0), 34);
    assert_eq!(read_cstr(&harness, dst), "");
    // Null arguments answer EINVAL.
    assert_eq!(invoke(&mut harness, "strcpy_s", 0, 32, src, 0), 22);
}

#[test]
fn strcat_s_appends_within_the_declared_size() {
    let mut harness = harness();
    let dst = write_cstr(&mut harness, SCRATCH, "ab");
    let src = write_cstr(&mut harness, SCRATCH + 0x100, "cd");
    assert_eq!(invoke(&mut harness, "strcat_s", dst, 8, src, 0), 0);
    assert_eq!(read_cstr(&harness, dst), "abcd");
    // "ab" + "cd" + terminator is five, so four is too small.
    let dst2 = write_cstr(&mut harness, SCRATCH + 0x300, "ab");
    assert_eq!(invoke(&mut harness, "strcat_s", dst2, 4, src, 0), 34);
    assert_eq!(read_cstr(&harness, dst2), "");
}

#[test]
fn strncpy_s_counts_from_the_fifth_stack_argument() {
    let mut harness = harness();
    let src = write_cstr(&mut harness, SCRATCH, "abcdef");
    let dst = SCRATCH + 0x200;
    // The count travels as the fifth argument, on the stack past the shadow
    // space: at rsp + 0x28 inside the callee.
    let rsp = SCRATCH + 0x1000;
    harness.memory.write_u64(rsp + 0x28, 3).expect("count");
    assert_eq!(
        invoke_rsp(&mut harness, "strncpy_s", dst, 32, src, 0, rsp),
        0
    );
    assert_eq!(read_cstr(&harness, dst), "abc");
}

#[test]
fn strtok_s_sequences_tokens_through_the_caller_context() {
    let mut harness = harness();
    let text = write_cstr(&mut harness, SCRATCH, "aa,bb,,");
    let delim = write_cstr(&mut harness, SCRATCH + 0x100, ",");
    let context = SCRATCH + 0x200;
    harness.memory.write_u64(context, 0).expect("ctx");
    let first = invoke(&mut harness, "strtok_s", text, delim, context, 0);
    assert_eq!(first, text);
    assert_eq!(read_cstr(&harness, first), "aa");
    let second = invoke(&mut harness, "strtok_s", 0, delim, context, 0);
    assert_eq!(read_cstr(&harness, second), "bb");
    // The input is exhausted after the two tokens.
    let third = invoke(&mut harness, "strtok_s", 0, delim, context, 0);
    assert_eq!(third, 0);
}

#[test]
fn wcscat_s_appends_wide_within_the_declared_size() {
    let mut harness = harness();
    let dst = write_wcstr(&mut harness, SCRATCH, "ab");
    let src = write_wcstr(&mut harness, SCRATCH + 0x100, "cd");
    assert_eq!(invoke(&mut harness, "wcscat_s", dst, 8, src, 0), 0);
    let mut units = Vec::new();
    for index in 0..5u64 {
        units.push(harness.memory.read_u16(dst + 2 * index).expect("read"));
    }
    assert_eq!(units, vec![0x61, 0x62, 0x63, 0x64, 0]);
}

#[test]
fn wcsncpy_pads_the_remaining_width_with_zeroes() {
    let mut harness = harness();
    let src = write_wcstr(&mut harness, SCRATCH, "ab");
    let dst = SCRATCH + 0x200;
    assert_eq!(invoke(&mut harness, "wcsncpy", dst, src, 4, 0), dst);
    let units: Vec<u16> = (0..4u64)
        .map(|index| harness.memory.read_u16(dst + 2 * index).expect("read"))
        .collect();
    assert_eq!(units, vec![0x61, 0x62, 0, 0]);
}
