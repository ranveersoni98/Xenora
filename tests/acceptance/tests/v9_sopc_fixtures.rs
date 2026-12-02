// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in SOPC fixtures.
//!
//! Four fixtures together exercise every implemented SOPC form:
//!
//! - `scalar-compare` sets one bit of `s20` per 32-bit compare, then stores
//!   `input ^ s20`; its assembly comment derives `s20 = 0x00000d5b` by hand.
//! - `sopc-bit-tests-b32`, `sopc-bit-tests-b64` and `sopc-wide-compare` store
//!   one only when every bit-test or 64-bit compare succeeds.
//!
//! The expected words below come from those assembly comments and the guide's
//! compare/bit-test definitions; they do not come from the reference
//! interpreter, the compiler or the decoder. The dispatch uses 32 lanes so
//! every output word is written and the initial image value cannot leak into
//! the expectation.
//!
//! `the_sopc_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_sopc_fixtures_match_on_native_metal` is the ignored Metal case.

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

/// Every 32-bit compare in `scalar-compare` succeeds or fails as its comment
/// states, so `s20` is `0x00000d5b` and each output word is `in ^ s20`.
const SCALAR_COMPARE_MASK: u32 = 0x0000_0d5b;

fn scalar_compare_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|word| word ^ SCALAR_COMPARE_MASK).collect()
}

/// The bit-test and wide-compare fixtures store `1` only after every checked
/// predicate held; their assembly comments state each predicate is true.
fn all_ones_expected(data: &[u32]) -> Vec<u32> {
    vec![1; data.len()]
}

struct Case {
    name: &'static str,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [(Case, &'static [u8]); 4] {
    [
        (
            Case {
                name: "scalar-compare",
                expected: scalar_compare_expected,
            },
            include_bytes!("../../../fixtures/rdna2/scalar-compare.bin"),
        ),
        (
            Case {
                name: "sopc-bit-tests-b32",
                expected: all_ones_expected,
            },
            include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b32.bin"),
        ),
        (
            Case {
                name: "sopc-bit-tests-b64",
                expected: all_ones_expected,
            },
            include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b64.bin"),
        ),
        (
            Case {
                name: "sopc-wide-compare",
                expected: all_ones_expected,
            },
            include_bytes!("../../../fixtures/rdna2/sopc-wide-compare.bin"),
        ),
    ]
}

#[test]
fn the_sopc_fixtures_match_the_hand_derived_output() {
    for (case, bytes) in cases() {
        let data = input();
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_sopc_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for (case, bytes) in cases() {
        let compiled = compile(Architecture::Gfx1030, bytes)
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
