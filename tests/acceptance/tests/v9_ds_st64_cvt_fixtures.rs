// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in stride-64 data-share fixtures and
//! the `vop3-unary-conversion` fixture.
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder:
//!
//! - The st64 offsets count in units of 64 dwords (256 bytes). The copies
//!   exchange the lane input and the `0x321089fe` constant between the base
//!   slot and the +256 slot, reading both back after the barrier; the
//!   read-alias fixture points both pair offsets at the same +256 slot so
//!   both half-results carry the input.
//! - `vop3-unary-conversion` converts the lane input to binary32 through the
//!   signed and unsigned integer conversions plus the four byte extracts,
//!   xor-folding the raw result bits.
//!
//! `the_ds_st64_cvt_fixtures_match_the_hand_derived_output` is the headless
//! CPU case; `the_ds_st64_cvt_fixtures_match_on_native_metal` is the ignored
//! Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;
const OPERAND: u32 = 0xa503_ffcd;
const CONSTANT: u32 = 0x3210_89fe;

/// Lane input with the index in bits 18..22 selecting the disjoint slot.
fn ds_input() -> Vec<u32> {
    (0..LANES).map(|lane| (lane << 18) | OPERAND).collect()
}

/// Both strided copies produce `(input << 5) ^ 0x321089fe`.
fn st64_copy_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|&x| x.wrapping_shl(5) ^ CONSTANT).collect()
}

/// The read-alias fixture emits `(input << 7) ^ input`.
fn st64_alias_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|&x| x.wrapping_shl(7) ^ x).collect()
}

fn cvt_input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| lane.wrapping_mul(0x9e37_79b9).wrapping_add(0x7f4a_7c15))
        .collect()
}

fn cvt_one(x: u32) -> u32 {
    let v2 = (x as i32) as f32;
    let v3 = (x as u32) as f32;
    let v4 = (x & 0xff) as f32;
    let v5 = ((x >> 8) & 0xff) as f32;
    let v6 = ((x >> 16) & 0xff) as f32;
    let v7 = ((x >> 24) & 0xff) as f32;
    v2.to_bits() ^ v3.to_bits() ^ v4.to_bits() ^ v5.to_bits() ^ v6.to_bits() ^ v7.to_bits()
}

fn cvt_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|&x| cvt_one(x)).collect()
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
        "ds-read2st64-b32-copy" => (ds_input, st64_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-write2st64-b32-copy" => (ds_input, st64_copy_expected as fn(&[u32]) -> Vec<u32>),
        "ds-read2st64-b32-alias" => (ds_input, st64_alias_expected as fn(&[u32]) -> Vec<u32>),
        "vop3-unary-conversion" => (cvt_input, cvt_expected as fn(&[u32]) -> Vec<u32>),
    ]
}

#[test]
fn the_ds_st64_cvt_fixtures_match_the_hand_derived_output() {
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
fn the_ds_st64_cvt_fixtures_match_on_native_metal() {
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
