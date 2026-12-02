// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in `vop3-compare64`, `vop3-compare-f32`
//! and `vop3-compare-const` fixtures covering the implemented 64-bit integer,
//! float and constant compare `_e64` encoding variants.
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA definitions, never from the reference interpreter, the
//! compiler or the decoder:
//!
//! - `vop3-compare64` compares the zero-extended lane input against 7 as a
//!   64-bit integer through twelve forms and stores the final `vcc_lo` mask
//!   (`ge_u64`) as a uniform wave value; only the last compare is observable.
//! - `vop3-compare-f32` compares the lane input against 1.0f with source
//!   modifiers (`-v1`, `|v1|`, `-|v1|`, negated/absolute constant) through
//!   fourteen forms and folds `acc = (acc << 1) ^ mask` in program order, so
//!   the accumulator is uniform across the wave. Ordered compares are false
//!   when either source is NaN; the `n*` forms are true when unordered.
//! - `vop3-compare-const` ends with `v_cmp_t_u64`, which writes the full
//!   active-lane mask; `v_cmp_tru_f32` targets a dead SGPR.
//!
//! `the_vop3_compare_more_fixtures_match_the_hand_derived_output` is the
//! headless CPU case; `the_vop3_compare_more_fixtures_match_on_native_metal`
//! is the ignored Metal case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

fn lanes32() -> Vec<u32> {
    (0..LANES).collect()
}

/// `vop3-compare64`: the final compare is unsigned `input >= 7` with the high
/// dword zeroed on both sides, so lane bits 7..31 are set.
fn compare64_expected() -> Vec<u32> {
    let mut mask = 0u32;
    for lane in 0..LANES {
        if lane >= 7 {
            mask |= 1 << lane;
        }
    }
    vec![mask; LANES as usize]
}

/// `vop3-compare-const`: `v_cmp_t_u64` writes the full active mask.
fn compare_const_expected() -> Vec<u32> {
    vec![0xffff_ffff; LANES as usize]
}

fn f32_input() -> Vec<u32> {
    // Cycling bit patterns: 0.5, 1.0, 1.5, -0.5, -1.0, NaN, -0.0, 2.0 — the
    // wave straddles the 1.0 constant, exercises negative and signed-zero
    // lanes and carries a canonical NaN for the ordered/unordered forms.
    const PATTERNS: [u32; 8] = [
        0x3f00_0000, // 0.5
        0x3f80_0000, // 1.0
        0x3fc0_0000, // 1.5
        0xbf00_0000, // -0.5
        0xbf80_0000, // -1.0
        0x7fc0_0000, // canonical NaN
        0x8000_0000, // -0.0
        0x4000_0000, // 2.0
    ];
    (0..LANES)
        .map(|lane| PATTERNS[(lane as usize) % 8])
        .collect()
}

fn value(bits: u32) -> f32 {
    f32::from_bits(bits)
}

/// The fourteen float compares in program order, keyed as (compare, negate
/// src0, absolute src0, negate then absolute constant flag distinguishing
/// step five's `-|v3|`). Steps two through six carry the fixture's modifiers.
fn f32_expected(data: &[u32]) -> Vec<u32> {
    let one = 1.0f32;
    let mut acc = 0u32;
    for step in 0..14u32 {
        let mut mask = 0u32;
        for (lane, &bits) in data.iter().enumerate() {
            let (a, b) = match step {
                0 => (value(bits), one),
                1 => (-value(bits), one),
                2 => (value(bits).abs(), one),
                3 => (-value(bits).abs(), one),
                4 => (value(bits), -one.abs()),
                5 => (-value(bits), one.abs()),
                _ => (value(bits), one),
            };
            let unordered = a.is_nan() || b.is_nan();
            let passed = match step {
                0 => !unordered && a < b,
                1 => !unordered && a == b,
                2 => !unordered && a <= b,
                3 => !unordered && a > b,
                4 => !unordered && a != b,
                5 => !unordered && a >= b,
                6 => !unordered,
                7 => unordered,
                8 => unordered || a < b,
                9 => unordered || a == b,
                10 => unordered || a <= b,
                11 => unordered || a > b,
                12 => unordered || a != b,
                13 => unordered || a >= b,
                _ => unreachable!(),
            };
            if passed {
                mask |= 1 << lane;
            }
        }
        acc = acc.wrapping_shl(1) ^ mask;
    }
    vec![acc; LANES as usize]
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    data: fn() -> Vec<u32>,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 3] {
    [
        Case {
            name: "vop3-compare64",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-compare64.bin"),
            data: lanes32,
            expected: |_| compare64_expected(),
        },
        Case {
            name: "vop3-compare-f32",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-compare-f32.bin"),
            data: f32_input,
            expected: f32_expected,
        },
        Case {
            name: "vop3-compare-const",
            bytes: include_bytes!("../../../fixtures/rdna2/vop3-compare-const.bin"),
            data: lanes32,
            expected: |_| compare_const_expected(),
        },
    ]
}

#[test]
fn the_vop3_compare_more_fixtures_match_the_hand_derived_output() {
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
fn the_vop3_compare_more_fixtures_match_on_native_metal() {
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
