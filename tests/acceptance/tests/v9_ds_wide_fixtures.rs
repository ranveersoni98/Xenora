// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in data-share wide-copy and narrow-read
//! fixtures.
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder:
//!
//! - The wide copies write two to four dwords built from the lane input and
//!   xor constants at a per-lane disjoint wide slot, read them back after the
//!   barrier and emit a shifted xor reduction of the lanes.
//! - The narrow reads write the lane input dword at a per-lane disjoint
//!   dword-aligned slot and read back one byte or halfword — at the base, at
//!   `offset:3`, at `offset:2`, or through the odd-base `1|addr` plus
//!   `offset:1` trick — with unsigned zero extension or signed sign
//!   extension.
//!
//! `the_ds_wide_fixtures_match_the_hand_derived_output` is the headless CPU
//! case; `the_ds_wide_fixtures_match_on_native_metal` is the ignored Metal
//! case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;
/// High byte 0xa5, byte two 0x03, byte one 0xff, byte zero 0xcd; bits 18..22
/// are clear so the lane index can occupy them for the wide copies.
const OPERAND: u32 = 0xa503_ffcd;

/// Wide-copy input: lane index in bits 18..22 selects the disjoint wide slot.
fn wide_input() -> Vec<u32> {
    (0..LANES).map(|lane| (lane << 18) | OPERAND).collect()
}

/// Narrow-read input: lane index in bits 2..6 selects the disjoint dword.
fn narrow_input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| (OPERAND & !0x7c) | (lane << 2))
        .collect()
}

fn wide_b64_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&x| x.wrapping_shl(5) ^ (x ^ 0x3210_89fe))
        .collect()
}

fn wide_b96_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&x| x.wrapping_shl(5) ^ (x ^ 0x3210_89fe).wrapping_shl(11) ^ (x ^ 0x85eb_ca6b))
        .collect()
}

fn wide_b128_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&x| {
            x.wrapping_shl(5)
                ^ (x ^ 0x3210_89fe).wrapping_shl(11)
                ^ (x ^ 0x85eb_ca6b).wrapping_shl(17)
                ^ (x ^ 0x9e37_79b9)
        })
        .collect()
}

/// Byte three of the written dword, zero extended: the operand high byte.
fn read_u8_copy_expected(_data: &[u32]) -> Vec<u32> {
    vec![0xa5; LANES as usize]
}

/// Byte three of the written dword, sign extended.
fn read_i8_copy_expected(_data: &[u32]) -> Vec<u32> {
    vec![0xffff_ffa5; LANES as usize]
}

/// Bytes two and three of the written dword, zero extended: 0xa503.
fn read_u16_copy_expected(_data: &[u32]) -> Vec<u32> {
    vec![0xa503; LANES as usize]
}

/// Bytes two and three of the written dword, sign extended: bit fifteen of
/// the halfword is set.
fn read_i16_copy_expected(_data: &[u32]) -> Vec<u32> {
    vec![0xffff_a503; LANES as usize]
}

/// Byte zero of the written dword, zero extended: the operand low byte with
/// bits two through six replaced by the lane index.
fn read_u8_base_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|&x| x & 0xff).collect()
}

/// The odd-base fixture reads the same bytes two and three as the i16 copy.
fn read_i16_odd_base_expected(_data: &[u32]) -> Vec<u32> {
    vec![0xffff_a503; LANES as usize]
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    data: fn() -> Vec<u32>,
    expected: fn(&[u32]) -> Vec<u32>,
}

macro_rules! cases {
    ($($name:literal => ($data:expr, $expected:expr),)*) => {
        vec![$(Case {
            name: $name,
            bytes: include_bytes!(concat!("../../../fixtures/rdna2/", $name, ".bin")),
            data: $data,
            expected: $expected,
        },)*]
    };
}

fn cases() -> Vec<Case> {
    cases![
        "ds-wide-b64-copy" => (wide_input, wide_b64_expected as fn(&[u32]) -> Vec<u32>),
        "ds-wide-b96-copy" => (wide_input, wide_b96_expected as fn(&[u32]) -> Vec<u32>),
        "ds-wide-b128-copy" => (wide_input, wide_b128_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-u8-copy" => (narrow_input, read_u8_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-i8-copy" => (narrow_input, read_i8_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-u16-copy" => (narrow_input, read_u16_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-i16-copy" => (narrow_input, read_i16_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-u8-base" => (narrow_input, read_u8_base_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read-i16-odd-base" => (narrow_input, read_i16_odd_base_expected as fn(&[u32]) -> Vec<u32>),
    ]
}

#[test]
fn the_ds_wide_fixtures_match_the_hand_derived_output() {
    for case in cases() {
        let data = (case.data)();
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_ds_wide_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = (case.data)();
        let expected = (case.expected)(&data);
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
