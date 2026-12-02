// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in `vop3-unary-integer` and
//! `vop3-float-arithmetic` fixtures.
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder:
//!
//! - `vop3-unary-integer` complements the input, bit-reverses the complement,
//!   then chains the unsigned find-first-high (position of the most
//!   significant one, `u32::MAX` when zero), find-first-low (position of the
//!   least significant one, `u32::MAX` when zero) and signed find-first-high
//!   (count of leading sign bits before the first differing bit, `u32::MAX`
//!   when all bits equal), xor-folding every intermediate.
//! - `vop3-float-arithmetic` applies the six binary32 arithmetic forms
//!   against an initialized 1.25 source inside the pinned finite domain, with
//!   `v_max` executing under a halved EXEC mask (`0xaaaaaaaa`, odd lanes
//!   active) so even lanes keep the pre-mask register value, and xor-folds
//!   the raw result bits.
//!
//! `the_vop3_unary_float_fixtures_match_the_hand_derived_output` is the
//! headless CPU case; `the_vop3_unary_float_fixtures_match_on_native_metal`
//! is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

fn unary_input() -> Vec<u32> {
    (0..LANES)
        .map(|lane| lane.wrapping_mul(0x9e37_79b9).wrapping_add(0x7f4a_7c15))
        .collect()
}

fn ffbh_u32(value: u32) -> u32 {
    if value == 0 {
        u32::MAX
    } else {
        value.leading_zeros()
    }
}

fn ffbl_b32(value: u32) -> u32 {
    if value == 0 {
        u32::MAX
    } else {
        value.trailing_zeros()
    }
}

fn ffbh_i32(value: u32) -> u32 {
    let sign = value >> 31;
    for i in 1..32 {
        if (value >> (31 - i)) & 1 != sign {
            return i;
        }
    }
    u32::MAX
}

fn unary_one(x: u32) -> u32 {
    let v2 = !x;
    let v3 = v2.reverse_bits();
    let v4 = ffbh_u32(v3);
    let v5 = ffbl_b32(v4);
    let v6 = ffbh_i32(v5);
    v2 ^ v3 ^ v4 ^ v5 ^ v6
}

/// Finite nonzero binary32 lane inputs straddling the 1.25 constant in both
/// signs, keeping every operation and result inside the pinned domain.
fn float_input() -> Vec<u32> {
    const PATTERNS: [u32; 8] = [
        0x3f00_0000, // 0.5
        0x3f80_0000, // 1.0
        0x3fc0_0000, // 1.5
        0xbf00_0000, // -0.5
        0xbf80_0000, // -1.0
        0x4000_0000, // 2.0
        0x42c8_0000, // 100.0
        0xc2c8_0000, // -100.0
    ];
    (0..LANES)
        .map(|lane| PATTERNS[(lane as usize) % 8])
        .collect()
}

fn float_one(x: u32, lane: u32) -> u32 {
    let a = f32::from_bits(x);
    let b = 1.25f32;
    let v2 = a + b;
    let v4 = a - b;
    let v5 = b - a;
    let v6 = a * b;
    let v7 = if a < b { a } else { b };
    // The max executes under 0xaaaaaaaa: odd lanes update, even lanes keep
    // the pre-mask copy of the input.
    let v8 = if lane % 2 == 1 {
        if a > b { a } else { b }
    } else {
        a
    };
    v2.to_bits() ^ v4.to_bits() ^ v5.to_bits() ^ v6.to_bits() ^ v7.to_bits() ^ v8.to_bits()
}

fn unary_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|&x| unary_one(x)).collect()
}

fn float_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .enumerate()
        .map(|(lane, &x)| float_one(x, lane as u32))
        .collect()
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    data: fn() -> Vec<u32>,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 2] {
    [
        Case {
            name: "vop3-unary-integer",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-unary-integer.bin"),
            data: unary_input,
            expected: unary_expected,
        },
        Case {
            name: "vop3-float-arithmetic",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-float-arithmetic.bin"),
            data: float_input,
            expected: float_expected,
        },
    ]
}

#[test]
fn the_vop3_unary_float_fixtures_match_the_hand_derived_output() {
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
fn the_vop3_unary_float_fixtures_match_on_native_metal() {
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
