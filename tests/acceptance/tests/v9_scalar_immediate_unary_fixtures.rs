// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in SOPK immediate and SOP1 unary fixtures.
//!
//! `scalar-immediate.s` exercises the sixteen 16-bit-immediate SOPK forms and
//! folds every result into one word; its assembly comment derives the expected
//! mask `input ^ 0x40008275` by hand. `scalar-unary.s` exercises the
//! registry-declared SOP1 unary forms and derives `input ^ 0x0f0080f5`.
//! Both masks are recomputed here from the lane input; they do not come from
//! the reference interpreter, the compiler or the decoder.
//!
//! `the_scalar_fixtures_match_the_hand_derived_output` is the headless CPU
//! case; `the_scalar_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: usize = 32;

fn input() -> Vec<u32> {
    (0..LANES)
        .map(|index| {
            let index = index as u32;
            index.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a
        })
        .collect()
}

/// The `scalar-immediate.s` comment states `s20 ^ s9 ^ s10 ^ s11 = 0x40008275`.
fn immediate_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|word| word ^ 0x4000_8275).collect()
}

/// The `scalar-unary.s` comment works this mask out by hand.
fn unary_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|word| word ^ 0x0f00_80f5).collect()
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 2] {
    [
        Case {
            name: "scalar-immediate",
            bytes: include_bytes!("../../../fixtures/rdna2/scalar-immediate.bin"),
            expected: immediate_expected,
        },
        Case {
            name: "scalar-unary",
            bytes: include_bytes!("../../../fixtures/rdna2/scalar-unary.bin"),
            expected: unary_expected,
        },
    ]
}

#[test]
fn the_scalar_fixtures_match_the_hand_derived_output() {
    for case in cases() {
        let data = input();
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_scalar_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = input();
        let expected = (case.expected)(&data);
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
