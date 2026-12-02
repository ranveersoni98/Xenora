// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP3A binary32 rounding fixture.
//!
//! `fixtures/rdna2/vop3-unary-rounding.s` applies the four rounding forms to
//! the lane input and XOR-folds the raw result bits. The expected words below
//! use IEEE 754 rounding (toward zero, toward +infinity, nearest/ties-to-even
//! and toward -infinity), which is what `docs/shaders/vector-unary.md`
//! documents, including the signed-zero results and exact subnormal handling.
//!
//! The interpreters refuse NaN lane data (an unsupported operand variant), so
//! the dispatch uses a directed table of zeros, signs, ties, subnormals,
//! normals and infinities instead of arbitrary bit patterns.
//!
//! `the_rounding_fixture_matches_the_hand_derived_output` is the headless CPU
//! case; `the_rounding_fixture_matches_on_native_metal` is the ignored Metal
//! case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/vop3-unary-rounding.bin");

/// Directed lane values: signed zeros, half-integer ties, exact integers,
/// subnormals, normals and infinities. NaN is deliberately absent because the
/// CPU interpreters refuse it.
const INPUT: [u32; 32] = [
    0x0000_0000, // +0
    0x8000_0000, // -0
    0x3f00_0000, // 0.5
    0xbf00_0000, // -0.5
    0x3fc0_0000, // 1.5
    0xbfc0_0000, // -1.5
    0x4020_0000, // 2.5
    0xc020_0000, // -2.5
    0x4060_0000, // 3.5
    0xc060_0000, // -3.5
    0x3f80_0000, // 1.0
    0xbf80_0000, // -1.0
    0x4000_0000, // 2.0
    0xc000_0000, // -2.0
    0x7149_f2ca, // 1e30
    0xf149_f2ca, // -1e30
    0x0080_0000, // smallest normal
    0x8080_0000, // negative smallest normal
    0x0000_0001, // smallest positive subnormal
    0x8000_0001, // smallest negative subnormal
    0x0000_0003, // a few subnormal units
    0x8000_0003, // negative subnormal units
    0x3380_0000, // 2^-24
    0xb380_0000, // -2^-24
    0x4b00_0000, // 8388608.0 (2^23)
    0x4b00_0001, // 8388609.0
    0x0da2_4260, // 1e-30
    0x8da2_4260, // -1e-30
    0x7f80_0000, // +infinity
    0xff80_0000, // -infinity
    0x47f1_20c5, // 123456.789
    0xc7f1_20c5, // -123456.789
];

fn expected() -> Vec<u32> {
    INPUT
        .iter()
        .map(|&bits| {
            let value = f32::from_bits(bits);
            value.trunc().to_bits()
                ^ value.ceil().to_bits()
                ^ value.round_ties_even().to_bits()
                ^ value.floor().to_bits()
        })
        .collect()
}

#[test]
fn the_rounding_fixture_matches_the_hand_derived_output() {
    let data = INPUT.to_vec();
    let expected = expected();
    let actual = xenora_ref::execute(FIXTURE, &data)
        .unwrap_or_else(|error| panic!("vop3-unary-rounding: {error:?}"));
    assert_eq!(actual, expected, "vop3-unary-rounding");
    eprintln!("vop3-unary-rounding: {} words", expected.len());
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_rounding_fixture_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let compiled = compile(Architecture::Gfx1030, FIXTURE)
        .unwrap_or_else(|error| panic!("vop3-unary-rounding: {error:?}"));
    let data = INPUT.to_vec();
    let expected = expected();
    let actual = gpu
        .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
        .unwrap_or_else(|error| panic!("vop3-unary-rounding: {error:?}"));
    assert_eq!(actual, expected, "vop3-unary-rounding");
    eprintln!("vop3-unary-rounding: {} Metal words", expected.len());
}
