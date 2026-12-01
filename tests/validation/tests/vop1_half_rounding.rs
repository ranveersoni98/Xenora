// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the VOP1 binary16 rounding-to-integral forms
//! (`V_TRUNC_F16`, `V_FLOOR_F16`, `V_CEIL_F16`, `V_RNDNE_F16`) and the packed
//! saturation `V_SAT_PK_U8_I16` of AMD RDNA 2 ISA guide §12.8 (printed pages
//! 147-149), on the pinned binary16 round and denormal modes (§6.4).
//! Expectations come from binary64 arithmetic: every binary16 value is exactly
//! representable in binary64, so trunc/floor/ceil and the printed
//! round-to-nearest-even pseudocode are exact there, and the integral results
//! are encoded back with an independent integer model. Nothing here imports
//! the production decoder, the registry or either reference implementation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

/// VOP1 opcode, mnemonic and rounding mode (0 trunc, 1 floor, 2 ceil, 3 rndne).
/// Fract/frexp forms: fract, mantissa and free exponent.
const FRACT_FREXP: [(u32, &str); 3] = [
    (95, "v_fract_f16"),
    (89, "v_frexp_mant_f16"),
    (90, "v_frexp_exp_i16_f16"),
];

const ROUNDING: [(u32, &str, u8); 4] = [
    (93, "v_trunc_f16", 0),
    (91, "v_floor_f16", 1),
    (92, "v_ceil_f16", 2),
    (94, "v_rndne_f16", 3),
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP3 unary encoding: encoding 0b110101 in bits 31-26, VDST 7:0 and OP
/// 25:16 in the first word; the VGPR source and inline-zero unused fields in
/// the second.
fn vop3_unary(op: u32, dst: u32, source: u32) -> [u32; 2] {
    [
        0xd400_0000 | (op << 16) | dst,
        source | (128 << 9) | (128 << 18),
    ]
}

fn vop1(op: u32, dst: u32, source: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | (source & 0x1ff)]
}

fn vop1_literal(op: u32, dst: u32, literal: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | 255, literal]
}

fn program(alu: &[u32]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend_from_slice(alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// Exact binary16 to binary64 value. The pattern list excludes NaN.
fn f16_to_f64(half: u16) -> f64 {
    let sign = if half & 0x8000 != 0 { -1.0 } else { 1.0 };
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = f64::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return sign * f64::INFINITY;
    }
    if raw_exp == 0 {
        return sign * fraction * 2f64.powi(-24);
    }
    sign * (1024.0 + fraction) * 2f64.powi(i32::from(raw_exp) - 25)
}

/// Encode a small integral value as binary16. Expected integral results are at
/// most 2048 in magnitude, which is exactly representable.
fn encode_integral(value: f64) -> u16 {
    let negative = value.is_sign_negative();
    let sign = if negative { 0x8000u16 } else { 0 };
    let magnitude = value.abs();
    if magnitude.is_infinite() {
        return sign | 0x7c00;
    }
    if magnitude == 0.0 {
        return sign;
    }
    let magnitude = magnitude as u64;
    let top = 63 - magnitude.leading_zeros();
    let fraction = if top <= 10 {
        ((magnitude << (10 - top)) & 0x3ff) as u16
    } else {
        0
    };
    sign | (((top as u16) + 15) << 10) | fraction
}

/// Expected binary16 bits for a rounding form, or `None` for NaN.
fn rounding_expected(half: u16, mode: u8) -> Option<u16> {
    if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
        return None;
    }
    let value = f16_to_f64(half);
    // Every binary16 value at or above 1024 is already integral, so the
    // rounding forms return it unchanged and the encoding stays exact.
    if value.abs() >= 1024.0 {
        return Some(half);
    }
    let result = match mode {
        0 => value.trunc(),
        1 => value.floor(),
        2 => value.ceil(),
        // Round to nearest even on the exact value; this preserves the sign
        // of a zero result like the machine's other rounding forms.
        _ => value.round_ties_even(),
    };
    Some(encode_integral(result))
}

/// Exact round-to-nearest-even of `magnitude * 2^exponent` to binary16, the
/// expectation of the fractional residual.
fn round_f16_value(magnitude: u128, exponent: i32) -> u16 {
    if magnitude == 0 {
        return 0;
    }
    let top = 127 - magnitude.leading_zeros() as i32;
    let mut value_exp = exponent + top;
    if value_exp > 15 {
        return 0x7c00;
    }
    if value_exp >= -14 {
        let drop = top - 10;
        let mut mantissa = if drop > 0 {
            let divisor = 1u128 << drop as u32;
            let quotient = magnitude / divisor;
            let remainder = magnitude % divisor;
            let twice = remainder * 2;
            quotient + u128::from(twice > divisor || (twice == divisor && quotient % 2 == 1))
        } else {
            magnitude << (-drop) as u32
        };
        if mantissa == 0x800 {
            mantissa = 0x400;
            value_exp += 1;
        }
        if value_exp > 15 {
            return 0x7c00;
        }
        return (((value_exp + 15) as u16) << 10) | ((mantissa & 0x3ff) as u16);
    }
    let shift = exponent + 24;
    let (quotient, remainder, divisor) = if shift >= 0 {
        (magnitude << shift as u32, 0u128, 1u128)
    } else {
        let divisor = 1u128 << (-shift) as u32;
        (magnitude / divisor, magnitude % divisor, divisor)
    };
    let twice = remainder * 2;
    let rounded = quotient
        + u128::from(shift < 0 && (twice > divisor || (twice == divisor && quotient % 2 == 1)));
    if rounded > 1023 {
        0x0400
    } else {
        rounded as u16
    }
}

/// Expected fractional part, or `None` for NaN/infinity.
fn fract_expected(half: u16) -> Option<u32> {
    let sign = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return Some(if sign {
            u32::from(round_f16_value(u128::from((1u32 << 24) - fraction), -24))
        } else {
            u32::from(half)
        });
    }
    let exponent = raw_exp as i32 - 15;
    if exponent >= 11 {
        return Some(0);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = u128::from(fraction + 1024);
    let remainder = magnitude % (1u128 << drop);
    if remainder == 0 {
        return Some(0);
    }
    let residual = if sign {
        (1u128 << drop) - remainder
    } else {
        remainder
    };
    Some(u32::from(round_f16_value(residual, exponent - 10)))
}

/// Expected binary significant, or `None` for NaN.
fn mant_expected(half: u16) -> Option<u32> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return (fraction == 0).then_some(u32::from(half));
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(u32::from(half));
        }
        let mut significand = fraction;
        while significand & 0x400 == 0 {
            significand <<= 1;
        }
        return Some(u32::from(sign | (14 << 10) | (significand & 0x3ff)));
    }
    Some(u32::from(sign | (14 << 10) | fraction))
}

/// Expected free exponent, zero for zero, infinity and NaN.
fn exp_expected(half: u16) -> u32 {
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x400 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return u32::from((-13 - shift) as i16 as u16);
    }
    u32::from((raw_exp as i32 - 14) as i16 as u16)
}

/// Expected packed saturation: each signed 16-bit lane clamped to [-128, 127]
/// and stored as a byte with the upper destination half zero.
fn sat_pack_expected(source: u32) -> u32 {
    let saturate =
        |lane: u32| -> u32 { (i32::from(lane as u16 as i16).clamp(-128, 127) as i8 as u8) as u32 };
    saturate(source & 0xffff) | (saturate(source >> 16) << 8)
}

fn case(
    form: &'static str,
    label: String,
    alu: &[u32],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form,
        family: "vop1 half rounding",
        label,
        code: program(alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name, mode) in ROUNDING {
        // Exhaustive 65,536 binary16 patterns in sixteen bounded programs. NaN
        // patterns are outside the verified domain (refused separately), so
        // they are replaced by +infinity in both input and expectation.
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = (block * 4096 + lane) as u16;
                    if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        u32::from(0x7c00u16)
                    } else {
                        u32::from(half)
                    }
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&raw| u32::from(rounding_expected(raw as u16, mode).unwrap()))
                .collect();
            cases.push(case(
                name,
                format!("{name} sweep {block}"),
                &vop1(op, 2, vgpr(1)),
                input,
                expected,
            ));
        }
        for (index, half) in [
            0x0000u16, 0x8000, 0x3c00, 0xbc00, 0x7bff, 0xfbff, 0x7c00, 0xfc00,
        ]
        .iter()
        .enumerate()
        {
            let expected = u32::from(rounding_expected(*half, mode).unwrap());
            cases.push(case(
                name,
                format!("{name} literal {index}"),
                &vop1_literal(op, 2, u32::from(*half)),
                vec![0; 4],
                vec![expected; 4],
            ));
        }
    }
    // Packed saturation: pseudorandom words plus directed lane boundaries.
    for block in 0..4u32 {
        let input: Vec<u32> = (0..4096u32)
            .map(|lane| {
                (block * 4096 + lane)
                    .wrapping_mul(2_654_435_761)
                    .rotate_left(11)
            })
            .collect();
        let expected: Vec<u32> = input.iter().map(|&raw| sat_pack_expected(raw)).collect();
        cases.push(case(
            "v_sat_pk_u8_i16",
            format!("v_sat_pk_u8_i16 patterns {block}"),
            &vop1(98, 2, vgpr(1)),
            input,
            expected,
        ));
    }
    let lanes: [u32; 16] = [
        0x8000_8000,
        0x7fff_7fff,
        0x0000_ffff,
        0xffff_0000,
        0x0080_ff80,
        0x007f_ff7f,
        0x7f80_8080,
        0x8080_7f80,
        0x0100_ff00,
        0x00ff_ffff,
        0x8001_7ffe,
        0x1234_abcd,
        0xffff_ffff,
        0x0000_0000,
        0x0080_007f,
        0xff80_ff7f,
    ];
    let input: Vec<u32> = lanes.iter().copied().cycle().take(16).collect();
    let expected: Vec<u32> = input.iter().map(|&raw| sat_pack_expected(raw)).collect();
    cases.push(case(
        "v_sat_pk_u8_i16",
        "v_sat_pk_u8_i16 boundaries".into(),
        &vop1(98, 2, vgpr(1)),
        input,
        expected,
    ));
    // VOP3 encodings of the same rounding forms (VGPR-only source domain).
    for (op1, op3, name, mode) in [
        (93u32, 477u32, "v_trunc_f16_vop3", 0u8),
        (91, 475, "v_floor_f16_vop3", 1),
        (92, 476, "v_ceil_f16_vop3", 2),
        (94, 478, "v_rndne_f16_vop3", 3),
    ] {
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = (block * 4096 + lane) as u16;
                    u32::from(if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        0x7c00
                    } else {
                        half
                    })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&raw| u32::from(rounding_expected(raw as u16, mode).unwrap()))
                .collect();
            cases.push(case(
                name,
                format!("{name} sweep {block}"),
                &vop3_unary(op3, 2, vgpr(1)),
                input,
                expected,
            ));
        }
        let _ = op1;
    }
    // VOP3 encodings of the fract/frexp forms.
    for (op1, op3, name) in [
        (95u32, 479u32, "v_fract_f16_vop3"),
        (89, 473, "v_frexp_mant_f16_vop3"),
        (90, 474, "v_frexp_exp_i16_f16_vop3"),
    ] {
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let raw = (block * 4096 + lane) as u16;
                    let refused = match op1 {
                        95 => raw & 0x7c00 == 0x7c00,
                        89 => raw & 0x7c00 == 0x7c00 && raw & 0x03ff != 0,
                        _ => false,
                    };
                    u32::from(if refused { 0x3c00u16 } else { raw })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&raw| match op1 {
                    95 => fract_expected(raw as u16).unwrap(),
                    89 => mant_expected(raw as u16).unwrap(),
                    _ => exp_expected(raw as u16),
                })
                .collect();
            cases.push(case(
                name,
                format!("{name} sweep {block}"),
                &vop3_unary(op3, 2, vgpr(1)),
                input,
                expected,
            ));
        }
    }
    // Fract/frexp forms: exhaustive binary16 sweeps with the patterns the form
    // refuses replaced by an allowed value, plus directed literals.
    for (op, name) in FRACT_FREXP {
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let raw = (block * 4096 + lane) as u16;
                    let refused = match op {
                        95 => raw & 0x7c00 == 0x7c00,
                        89 => raw & 0x7c00 == 0x7c00 && raw & 0x03ff != 0,
                        _ => false,
                    };
                    u32::from(if refused { 0x3c00u16 } else { raw })
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&raw| match op {
                    95 => fract_expected(raw as u16).unwrap(),
                    89 => mant_expected(raw as u16).unwrap(),
                    _ => exp_expected(raw as u16),
                })
                .collect();
            cases.push(case(
                name,
                format!("{name} sweep {block}"),
                &vop1(op, 2, vgpr(1)),
                input,
                expected,
            ));
        }
        for (index, half) in [
            0x0000u16, 0x8000, 0x3c00, 0xbc00, 0x7bff, 0xfbff, 0x0001, 0x8001,
        ]
        .iter()
        .enumerate()
        {
            let expected = match op {
                95 => fract_expected(*half).unwrap(),
                89 => mant_expected(*half).unwrap(),
                _ => exp_expected(*half),
            };
            cases.push(case(
                name,
                format!("{name} literal {index}"),
                &vop1_literal(op, 2, u32::from(*half)),
                vec![0; 4],
                vec![expected; 4],
            ));
        }
    }
    cases
}

fn failures(
    cases: &[Case],
    execute: impl Fn(&[u8], &[u32]) -> Result<Vec<u32>, String>,
) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let output = execute(&case.code, &case.input);
            (output.as_deref().ok() != Some(case.expected.as_slice()))
                .then(|| format!("  {}: {output:?}, expected {:?}", case.label, case.expected))
        })
        .collect()
}

fn check_cpu_interpreters(cases: &[Case]) {
    let failed = failures(cases, |code, input| {
        xenora_ref::execute(code, input).map_err(|error| format!("{error:?}"))
    });
    assert!(
        failed.is_empty(),
        "reference disagrees:\n{}",
        failed.join("\n")
    );
    let failed = failures(cases, independent_ref::execute);
    assert!(
        failed.is_empty(),
        "independent interpreter disagrees:\n{}",
        failed.join("\n")
    );
}

#[test]
fn half_rounding_and_packing_match_the_exact_model_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 4 * (16 + 8) + 4 + 1 + 3 * (16 + 8) + 7 * 16);
    check_cpu_interpreters(&cases);
    eprintln!(
        "vop1_half_rounding: {} CPU cases per interpreter",
        cases.len()
    );
}

#[test]
fn compiler_accepts_the_half_rounding_domain() {
    for case in all_cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

fn assert_rejected(code: &[u8], offset: usize, label: &str) {
    let compiler = compile(Architecture::Gfx1030, code).expect_err(label);
    let compiler_offset = match &compiler {
        xenora_shader::CompileError::Verify { offset: at, .. } => *at,
        xenora_shader::CompileError::Decode(error) => error.offset,
        other => panic!("{label}: unexpected compiler error {other:?}"),
    };
    assert_eq!(compiler_offset, offset, "{label}: compiler {compiler:?}");
    let error = xenora_ref::execute(code, &[0, 1]).expect_err(label);
    assert_eq!(error.offset, offset, "{label}: reference {error:?}");
    let error = independent_ref::execute(code, &[0, 1]).expect_err(label);
    assert!(
        error.starts_with(&format!("{offset:#x}:")),
        "{label}: independent {error}"
    );
}

#[test]
fn unsupported_half_rounding_encodings_are_refused() {
    let offset = 12;
    let mut count = 0;
    let mut reject = |label: String, alu: Vec<u32>| {
        assert_rejected(&program(&alu), offset, &label);
        count += 1;
    };
    for selector in [128u32, 160, 192, 208] {
        for op in [89u32, 90, 91, 92, 93, 94, 95] {
            reject(
                format!("inline selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    for selector in [107u32, 124, 125, 126, 127, 240, 247, 254] {
        for op in [89u32, 90, 91, 92, 93, 94, 95, 98] {
            reject(
                format!("special selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    for op in [0u32, 2, 3, 4, 9, 15, 16, 21, 25, 26, 27] {
        reject(
            format!("unsupported VOP1 opcode {op}"),
            vop1(op, 2, vgpr(1)),
        );
    }
    assert_eq!(count, 4 * 7 + 8 * 8 + 11);
    eprintln!("vop1_half_rounding: {count} controlled rejections");
}

#[test]
fn nan_rounding_inputs_are_refused_at_run_time() {
    for op in [89u32, 91, 92, 93, 94, 95] {
        let code = program(&vop1(op, 2, vgpr(1)));
        assert!(compile(Architecture::Gfx1030, &code).is_ok());
        for input in [0x7e00u32, 0xfe00] {
            let reference = xenora_ref::execute(&code, &[input]).expect_err("NaN");
            assert_eq!(reference.offset, 12);
            let independent = independent_ref::execute(&code, &[input]).expect_err("NaN");
            assert!(independent.starts_with("0xc:"));
        }
    }
    // The free-exponent form follows the guide's NaN/infinity-to-zero rule.
    let code = program(&vop1(90, 2, vgpr(1)));
    for input in [0x7e00u32, 0xfe00, 0x7c00, 0xfc00] {
        let reference = xenora_ref::execute(&code, &[input]).expect("exponent input");
        assert_eq!(reference, vec![0]);
        let independent = independent_ref::execute(&code, &[input]).expect("exponent input");
        assert_eq!(independent, vec![0]);
    }
    eprintln!("vop1_half_rounding: NaN domain refusals checked");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn half_rounding_and_packing_match_the_exact_model_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact model");
    eprintln!(
        "vop1_half_rounding: {} Metal cases in {programs} programs",
        cases.len()
    );
}
