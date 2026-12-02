// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in SOP2 scalar-ALU fixtures.
//!
//! `scalar-alu.s` chains a carry and a borrow through `s_add_u32`/`s_addc_u32`
//! and `s_sub_u32`/`s_subb_u32`, folds bitwise results into SCC, branches on it
//! and includes two signed overflows. `scalar-logic.s` covers ANDN2/ORN2/NAND/
//! NOR/XNOR and the three shifts. `docs/shaders/scalar-alu.md` derives both
//! expected images by hand: `input ^ 0x0000000e` and `input ^ 0x887f00f8`.
//! The table there also documents every form's exact definition and SCC rule.
//!
//! The expected words below are recomputed from those documented constants and
//! the lane input; they do not come from the reference interpreter, the
//! compiler or the decoder. A 32-lane dispatch writes every output word, so the
//! initial image fill cannot leak into the expectation.
//!
//! `the_sop2_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_sop2_fixtures_match_on_native_metal` is the ignored Metal case.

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

/// The assembly comment in `scalar-alu.s` and `scalar-alu.md` state this mask.
fn alu_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|word| word ^ 0x0000_000e).collect()
}

/// The assembly comment in `scalar-logic.s` works this mask out by hand from
/// the SGPR results (0xff0fffff ^ 0x787ffff8 ^ 0xffffffff ^ 0x00f00000 ^ 0xf000ff00).
fn logic_expected(data: &[u32]) -> Vec<u32> {
    data.iter().map(|word| word ^ 0x887f_00f8).collect()
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [Case; 2] {
    [
        Case {
            name: "scalar-alu",
            bytes: include_bytes!("../../../fixtures/rdna2/scalar-alu.bin"),
            expected: alu_expected,
        },
        Case {
            name: "scalar-logic",
            bytes: include_bytes!("../../../fixtures/rdna2/scalar-logic.bin"),
            expected: logic_expected,
        },
    ]
}

#[test]
fn the_sop2_fixtures_match_the_hand_derived_output() {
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
fn the_sop2_fixtures_match_on_native_metal() {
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
