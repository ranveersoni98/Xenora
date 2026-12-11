// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in VOP2 fixtures.
//!
//! `vector-f32.s` writes each lane's word through add, subtract, reversed
//! subtract, multiply by the literal 1.25, minimum against 0.75 and a maximum
//! against -0 under a partial EXEC mask. `vector-integer.s` chains the four
//! 24-bit multiplies, signed and unsigned min/max, XNOR and the three no-carry
//! add/subtract forms. `vector-vcc.s` derives VCC from `x == 0`, runs the three
//! carry/borrow forms and stores the final mask. `vop2-f16.s` folds the low
//! binary16 halves of add, subtract, reversed subtract, multiply, minimum,
//! maximum and fused multiply-add. `vop2-pkrtz.s` packs the round-toward-zero
//! conversion of the lane and of 1.0, then folds the 65520 midpoint case.
//! `vop2-legacy-mul.s` multiplies by 1.5 and folds one zero-times-infinity
//! result with the unpinned forced-zero sign cleared.
//!
//! The expected words below come from those listings and the public RDNA 2 ISA
//! guide sections 12.7 (VOP2 definitions, printed pages 131-135) and 3.9 (VCC
//! output). They are not taken from the reference interpreter, the compiler or
//! the decoder. Every case writes every lane's dword, so the zeroed output
//! fill cannot leak into an expectation.
//!
//! `the_vop2_fixtures_match_the_hand_derived_output` is the headless CPU case;
//! `the_vop2_fixtures_match_on_native_metal` is the ignored Metal case.

use xenora_shader::{compile, Architecture, ENTRY_POINT};

/// Exact binary16 encoding of a value that is already representable in
/// binary16 (the fixture inputs and results are chosen for that).
fn f16_exact(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) as u16) & 0x8000;
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let fraction = ((bits >> 13) & 0x3ff) as u16;
    assert!(
        (1..=30).contains(&exponent),
        "{value} is not normal in binary16"
    );
    assert_eq!(bits & 0x1fff, 0, "{value} is not exact in binary16");
    sign | (exponent as u16) << 10 | fraction
}

/// Guide page 132: a quiet NaN gives the other operand, a +0/-0 pair gives -0,
/// otherwise S0 < S1 ? S0 : S1.
fn min_f32(first: f32, second: f32) -> f32 {
    if first.to_bits() & 0x7fff_ffff == 0 && second.to_bits() & 0x7fff_ffff == 0 {
        return f32::from_bits(first.to_bits() | second.to_bits());
    }
    if first < second {
        first
    } else {
        second
    }
}

/// Guide page 133: a +0/-0 pair gives +0, otherwise S0 >= S1 ? S0 : S1.
fn max_f32(first: f32, second: f32) -> f32 {
    if first.to_bits() & 0x7fff_ffff == 0 && second.to_bits() & 0x7fff_ffff == 0 {
        return f32::from_bits(first.to_bits() & second.to_bits());
    }
    if first >= second {
        first
    } else {
        second
    }
}

/// `vector-f32.s`: lane values are multiples of 0.5 from -8.0 to 7.5, so every
/// result is exact in binary32. Odd lanes alone execute the maximum.
fn f32_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| ((lane as f32) - 16.0).mul_add(0.5, 0.0).to_bits())
        .collect()
}

fn f32_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .enumerate()
        .map(|(lane, &word)| {
            let x = f32::from_bits(word);
            let add = x + 1.25;
            let sub = x - 1.25;
            let subrev = 1.25 - x;
            let mul = 1.25 * x;
            let minimum = min_f32(0.75, x);
            let maximum = if lane % 2 == 0 {
                x
            } else {
                max_f32(f32::from_bits(0x8000_0000), x)
            };
            add.to_bits()
                ^ sub.to_bits()
                ^ subrev.to_bits()
                ^ mul.to_bits()
                ^ minimum.to_bits()
                ^ maximum.to_bits()
        })
        .collect()
}

/// Boundary words covering both 24-bit signs, the bits above bit 23, zero and
/// the signed and unsigned extremes.
const INTEGER_INPUT: [u32; 12] = [
    0,
    1,
    5,
    0x007f_ffff,
    0x0080_0000,
    0x00ff_ffff,
    0x0123_4567,
    0x7fff_ffff,
    0x8000_0000,
    0x89ab_cdef,
    0xff80_0001,
    u32::MAX,
];

fn integer_input(len: usize) -> Vec<u32> {
    INTEGER_INPUT.iter().copied().cycle().take(len).collect()
}

/// `vector-integer.s`, from the guide's 12.7 pseudocode: `.i24` reads and
/// sign-extends bits 23:0, `.u24` zero-extends them, the four multiplies keep
/// the low or high 32 bits of the exact product, SUBREV is S1 - S0 and the
/// `_NC` forms write no carry.
fn integer_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&x| {
            let i24 = |value: u32| i64::from(((value << 8) as i32) >> 8);
            let u24 = |value: u32| i64::from(value & 0x00ff_ffff);
            let s8 = 0x0080_0001_u32;
            let v2 = (i24(x) * -3) as u32;
            let v3 = ((i24(s8) * i24(x)) >> 32) as u32;
            let v4 = (0x0012_3456 * u24(x)) as u32;
            let v5 = ((u24(s8) * u24(x)) >> 32) as u32;
            let v6 = (x as i32).min(v2 as i32) as u32;
            let v7 = 5_i32.max(x as i32) as u32;
            let v8 = v3.min(x);
            let v9 = s8.max(x);
            let v10 = !(v4 ^ v5);
            let v11 = v6.wrapping_add(v7);
            let v12 = v8.wrapping_sub(v9);
            let v13 = v11.wrapping_sub(v10);
            v2 ^ v3 ^ v4 ^ v5 ^ v6 ^ v7 ^ v8 ^ v9 ^ v10 ^ v11 ^ v12 ^ v13
        })
        .collect()
}

/// `vector-vcc.s`: zeros and nonzeros across two full waves and a short wave.
fn vcc_input(len: usize) -> Vec<u32> {
    [0, 1, u32::MAX, 5, 0, 7]
        .into_iter()
        .cycle()
        .take(len)
        .collect()
}

/// The final VCC mask of each wave, copied to every lane of that wave. The
/// listing derives it from `x == 0`; every carry chain returns the same bit.
fn vcc_expected(data: &[u32]) -> Vec<u32> {
    data.chunks(32)
        .flat_map(|wave| {
            let mask = wave
                .iter()
                .enumerate()
                .fold(0, |mask, (lane, &x)| mask | (u32::from(x == 0) << lane));
            std::iter::repeat_n(mask, wave.len())
        })
        .collect()
}

/// Binary16 values whose sum with 1.0, difference with 1.0, halving and 0.5
/// addition all stay exact.
const HALF_VALUES: [f32; 8] = [0.5, 1.5, 2.25, 3.0, 0.25, 1.75, 2.5, 4.0];

/// Both halves carry the same value, so a packed implementation would leave a
/// nonzero high half in every result and fail the fold; the documented scope
/// reads only the low halves and zero-extends.
fn half_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| {
            let bits = u32::from(f16_exact(HALF_VALUES[lane % HALF_VALUES.len()]));
            bits | bits << 16
        })
        .collect()
}

/// `vop2-f16.s`: SRC1 is 1.0, the accumulate starts at 0.5 and the six results
/// plus the fused one xor together. Every result is exact in binary16.
fn half_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&word| {
            let x = half_to_f32(word as u16);
            let add = f16_exact(x + 1.0);
            let sub = f16_exact(x - 1.0);
            let subrev = f16_exact(1.0 - x);
            let mul = f16_exact(x);
            let minimum = f16_exact(if x < 1.0 { x } else { 1.0 });
            let maximum = f16_exact(if x >= 1.0 { x } else { 1.0 });
            let fmac = f16_exact(0.5 + x);
            u32::from(add)
                ^ u32::from(sub)
                ^ u32::from(subrev)
                ^ u32::from(mul)
                ^ u32::from(minimum)
                ^ u32::from(maximum)
                ^ u32::from(fmac)
        })
        .collect()
}

/// Exact widening of a binary16 normal value, used only to rebuild the
/// fixture's inputs for the expectation.
fn half_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f) - 15;
    let fraction = f32::from(bits & 0x3ff) / 1024.0;
    sign * (1.0 + fraction) * 2f32.powi(exponent)
}

/// Binary32 values that convert to binary16 exactly under round-toward-zero.
const PKRTZ_VALUES: [f32; 8] = [1.0, 2.0, 3.0, 0.5, 4.0, 0.25, 6.0, 8.0];

fn pkrtz_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| PKRTZ_VALUES[lane % PKRTZ_VALUES.len()].to_bits())
        .collect()
}

/// `vop2-pkrtz.s` folds the conversion of the lane with the 65520 midpoint.
/// Both results pack 1.0 in the high half, so the high halves cancel and 65520
/// truncates to 65504 (`0x7bff`) in the low half.
fn pkrtz_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&word| u32::from(f16_exact(f32::from_bits(word))) ^ 0x7bff)
        .collect()
}

/// Nonzero multiples of 0.5 from 0.5 to 16.0, all normal in binary32.
fn legacy_input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|lane| ((lane as f32) + 1.0).mul_add(0.5, 0.0).to_bits())
        .collect()
}

/// `vop2-legacy-mul.s`: the first result is the exact product with 1.5; the
/// second is zero because a zero operand wins over infinity, with the sign bit
/// cleared because the guide does not pin the forced-zero sign.
fn legacy_expected(data: &[u32]) -> Vec<u32> {
    data.iter()
        .map(|&word| {
            let product = f32::from_bits(word) * 1.5;
            product.to_bits()
        })
        .collect()
}

struct Case {
    name: &'static str,
    forms: &'static [&'static str],
    len: usize,
    input: fn(usize) -> Vec<u32>,
    expected: fn(&[u32]) -> Vec<u32>,
    bytes: &'static [u8],
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "vector-f32",
            forms: &[
                "v_add_f32",
                "v_sub_f32",
                "v_subrev_f32",
                "v_mul_f32",
                "v_min_f32",
                "v_max_f32",
            ],
            len: 64,
            input: f32_input,
            expected: f32_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vector-f32.bin"),
        },
        Case {
            name: "vector-integer",
            forms: &[
                "v_mul_i32_i24",
                "v_mul_hi_i32_i24",
                "v_mul_u32_u24",
                "v_mul_hi_u32_u24",
                "v_min_i32",
                "v_max_i32",
                "v_min_u32",
                "v_max_u32",
                "v_xnor_b32",
                "v_add_nc_u32",
                "v_sub_nc_u32",
                "v_subrev_nc_u32",
            ],
            len: 64,
            input: integer_input,
            expected: integer_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vector-integer.bin"),
        },
        Case {
            name: "vector-vcc",
            forms: &[
                "v_cndmask_b32",
                "v_add_co_ci_u32",
                "v_sub_co_ci_u32",
                "v_subrev_co_ci_u32",
            ],
            len: 67,
            input: vcc_input,
            expected: vcc_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vector-vcc.bin"),
        },
        Case {
            name: "vop2-f16",
            forms: &[
                "v_add_f16",
                "v_sub_f16",
                "v_subrev_f16",
                "v_mul_f16",
                "v_min_f16",
                "v_max_f16",
                "v_fmac_f16",
            ],
            len: 64,
            input: half_input,
            expected: half_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop2-f16.bin"),
        },
        Case {
            name: "vop2-pkrtz",
            forms: &["v_cvt_pkrtz_f16_f32"],
            len: 64,
            input: pkrtz_input,
            expected: pkrtz_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop2-pkrtz.bin"),
        },
        Case {
            name: "vop2-legacy-mul",
            forms: &["v_mul_legacy_f32"],
            len: 64,
            input: legacy_input,
            expected: legacy_expected,
            bytes: include_bytes!("../../../fixtures/rdna2/vop2-legacy-mul.bin"),
        },
    ]
}

/// Every promoted row is exercised by at least one case.
fn covered_forms() -> Vec<&'static str> {
    let mut forms: Vec<&'static str> = cases()
        .iter()
        .flat_map(|case| case.forms)
        .copied()
        .collect();
    forms.sort_unstable();
    forms.dedup();
    forms
}

#[test]
fn the_vop2_fixtures_match_the_hand_derived_output() {
    assert_eq!(
        covered_forms(),
        [
            "v_add_co_ci_u32",
            "v_add_f16",
            "v_add_f32",
            "v_add_nc_u32",
            "v_cndmask_b32",
            "v_cvt_pkrtz_f16_f32",
            "v_fmac_f16",
            "v_max_f16",
            "v_max_f32",
            "v_max_i32",
            "v_max_u32",
            "v_min_f16",
            "v_min_f32",
            "v_min_i32",
            "v_min_u32",
            "v_mul_f16",
            "v_mul_f32",
            "v_mul_hi_i32_i24",
            "v_mul_hi_u32_u24",
            "v_mul_i32_i24",
            "v_mul_legacy_f32",
            "v_mul_u32_u24",
            "v_sub_co_ci_u32",
            "v_sub_f16",
            "v_sub_f32",
            "v_sub_nc_u32",
            "v_subrev_co_ci_u32",
            "v_subrev_f16",
            "v_subrev_f32",
            "v_subrev_nc_u32",
            "v_xnor_b32",
        ]
    );
    for case in cases() {
        let data = (case.input)(case.len);
        let expected = (case.expected)(&data);
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_vop2_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let data = (case.input)(case.len);
        let expected = (case.expected)(&data);
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
