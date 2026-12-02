// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP3 integer and full-width multiply
//! fixtures.
//!
//! `fixtures/rdna2/vop3-integer.s` evaluates seventeen VOP3A integer forms per
//! lane and XOR-folds all results into one word; `vop3-mul32.s` folds the low
//! and high halves of a full-width multiply. The functions below replay that
//! dataflow with exact integer arithmetic taken from the AMD RDNA 2 ISA guide:
//! `.i24`/`.u24` read the low 24 bits (sign- or zero-extended), `MUL_HI` keeps
//! the high 32 bits of the widened product, `SUBREV` is `S1 - S0`, shifts use
//! the low five count bits, and every result is reduced modulo 2^32.
//!
//! The expected value is recomputed from the lane input word; it does not come
//! from the reference interpreter, the compiler or the decoder.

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

fn i24(x: u32) -> i64 {
    let value = i64::from(x & 0x00ff_ffff);
    if x & 0x0080_0000 != 0 {
        value - 0x0100_0000
    } else {
        value
    }
}

fn u24(x: u32) -> i64 {
    i64::from(x & 0x00ff_ffff)
}

/// `vop3-integer.s`, replaying every intermediate register and the XOR fold.
fn vop3_integer_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&x| {
            let v2 = (i24(x) * i24(x)) as u32;
            let v3 = ((i24(v2) * i24(x)) >> 32) as u32;
            let v4 = (u24(v2) * u24(x)) as u32;
            let v255 = ((u24(v4) * u24(x)) >> 32) as u32;
            let v6 = (x as i32).min(v2 as i32) as u32;
            let v7 = (x as i32).max(v4 as i32) as u32;
            let v8 = x.min(v3);
            let v9 = v255.max(v2);
            let v10 = !(x ^ v255);
            let v11 = v6.wrapping_sub(v10);
            let v1 = v9.wrapping_sub(x); // v_subrev_nc_u32 v1, v1, v9
            let shift = v1 & 31;
            let v14 = v2 >> shift;
            let v15 = ((v3 as i32) >> shift) as u32;
            let v16 = v4 << shift;
            let v17 = v6 & v10;
            let v18 = v7 | v11;
            let v19 = v8 ^ v9;
            [
                v2, v3, v4, v255, v6, v7, v8, v9, v10, v11, v1, v14, v15, v16, v17, v18, v19,
            ]
            .into_iter()
            .fold(0u32, |fold, value| fold ^ value)
        })
        .collect()
}

/// `vop3-mul32.s`: `v_mul_lo_u32`, `v_mul_hi_u32` and `v_mul_hi_i32` against the
/// full-width multiplier `0x81000001`, XOR-folded.
fn vop3_mul32_expected(data: &[u32]) -> Vec<u32> {
    const MULTIPLIER: u32 = 0x8100_0001;
    data.iter()
        .map(|&x| {
            let low = x.wrapping_mul(MULTIPLIER);
            let high_unsigned = ((u64::from(x) * u64::from(MULTIPLIER)) >> 32) as u32;
            let high_signed = ((i64::from(x as i32) * i64::from(MULTIPLIER as i32)) >> 32) as u32;
            low ^ high_unsigned ^ high_signed
        })
        .collect()
}

struct Case {
    name: &'static str,
    expected: fn(&[u32]) -> Vec<u32>,
}

fn cases() -> [(Case, &'static [u8]); 2] {
    [
        (
            Case {
                name: "vop3-integer",
                expected: vop3_integer_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vop3-integer.bin"),
        ),
        (
            Case {
                name: "vop3-mul32",
                expected: vop3_mul32_expected,
            },
            include_bytes!("../../../fixtures/rdna2/vop3-mul32.bin"),
        ),
    ]
}

#[test]
fn the_vop3_integer_fixtures_match_the_hand_derived_output() {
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
fn the_vop3_integer_fixtures_match_on_native_metal() {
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
