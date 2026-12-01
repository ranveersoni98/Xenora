// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the VOP1 half-precision conversions of AMD
//! RDNA 2 ISA guide §12.8 (printed pages 138-139): `V_CVT_F32_F16`,
//! `V_CVT_F16_F32`, `V_CVT_F16_U16` and `V_CVT_F16_I16` on the pinned
//! round-to-nearest-even and allow-denormals modes (§6.4, printed page 47).
//! Expectations come from an exact integer model of binary16 and binary32:
//! values are represented as exact integers times a power of two and rounded
//! once, never through host floating-point arithmetic. Nothing here imports
//! the production decoder, the registry or either reference implementation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

/// VOP1 opcode, mnemonic and source kind of each form.
const FORMS: [(u32, &str); 6] = [
    (10, "v_cvt_f16_f32"),
    (11, "v_cvt_f32_f16"),
    (80, "v_cvt_f16_u16"),
    (81, "v_cvt_f16_i16"),
    (82, "v_cvt_u16_f16"),
    (83, "v_cvt_i16_f16"),
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP1 encoding: ENCODING 0b0111111 in bits 31:25, VDST 24:17, OP 16:9 and
/// SRC0 in 8:0.
fn vop1(op: u32, dst: u32, source: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | (source & 0x1ff)]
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

/// VOP1 with one literal source word.
fn vop1_literal(op: u32, dst: u32, literal: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | 255, literal]
}

fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

/// Load the lane word into v1, run the optional setup and conversion, and store
/// the dword destination v2.
fn program(setup: &[[u32; 2]], alu: &[u32]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.extend_from_slice(alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// Round `negative * magnitude * 2^exponent` to binary16 with
/// round-to-nearest-even, using integer division remainders.
fn round_to_f16(negative: bool, magnitude: u128, exponent: i32) -> u16 {
    let sign = if negative { 0x8000u16 } else { 0 };
    if magnitude == 0 {
        return sign;
    }
    let top = 127 - magnitude.leading_zeros() as i32;
    let mut value_exp = exponent + top;
    if value_exp > 15 {
        return sign | 0x7c00;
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
            return sign | 0x7c00;
        }
        return sign | (((value_exp + 15) as u16) << 10) | ((mantissa & 0x3ff) as u16);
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
        sign | 0x0400
    } else {
        sign | rounded as u16
    }
}

/// Exact binary16 (low 16 bits) to binary32 bits, or `None` for NaN.
fn f16_to_f32_bits(half: u16) -> Option<u32> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    let sign = u32::from(negative) << 31;
    if raw_exp == 31 {
        return if fraction != 0 {
            None
        } else {
            Some(sign | 0x7f80_0000)
        };
    }
    if raw_exp == 0 && fraction == 0 {
        return Some(sign);
    }
    let (significand, exponent) = if raw_exp == 0 {
        let mut value = fraction;
        let mut exponent = -24;
        while value % 2 == 0 {
            value /= 2;
            exponent += 1;
        }
        (value, exponent)
    } else {
        (fraction + 1024, i32::from(raw_exp) - 25)
    };
    let top = 31 - significand.leading_zeros();
    let unbiased = exponent + top as i32;
    Some(sign | (((unbiased + 127) as u32) << 23) | ((significand << (23 - top)) & 0x7f_ffff))
}

/// Exact binary32 bits to binary16 bits, or `None` for NaN.
fn f32_to_f16_bits(bits: u32) -> Option<u16> {
    let negative = bits & 0x8000_0000 != 0;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return if fraction != 0 {
            None
        } else {
            Some(if negative { 0xfc00 } else { 0x7c00 })
        };
    }
    if raw_exp == 0 {
        return Some(if negative { 0x8000 } else { 0 });
    }
    Some(round_to_f16(
        negative,
        u128::from(fraction | 0x80_0000),
        raw_exp as i32 - 127 - 23,
    ))
}

fn expected(form: u32, lane: u32) -> u32 {
    match form {
        11 => f16_to_f32_bits((lane & 0xffff) as u16).expect("the sweep skips NaN sources"),
        10 => u32::from(f32_to_f16_bits(lane).expect("the sweep skips NaN sources")),
        80 => u32::from(round_to_f16(false, u128::from(lane & 0xffff), 0)),
        81 => {
            let bits = (lane & 0xffff) as u16;
            let negative = bits & 0x8000 != 0;
            let magnitude = u128::from(if negative {
                (!bits).wrapping_add(1)
            } else {
                bits
            });
            u32::from(round_to_f16(negative, magnitude, 0))
        }
        82 => u32::from(f16_to_int((lane & 0xffff) as u16, false)),
        83 => u32::from(f16_to_int((lane & 0xffff) as u16, true)),
        _ => unreachable!("not a conversion form"),
    }
}

fn case(
    form: &'static str,
    label: String,
    setup: &[[u32; 2]],
    alu: &[u32],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form,
        family: "vop1 f16 conversion",
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

/// Truncating binary16 to 16-bit integer conversion with saturation, the
/// expected value of the two FP16-to-integer forms.
fn f16_to_int(half: u16, signed: bool) -> u16 {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = i64::from(half & 0x3ff);
    let (low, high) = if signed {
        (i64::from(i16::MIN), i64::from(i16::MAX))
    } else {
        (0i64, i64::from(u16::MAX))
    };
    if raw_exp == 0x1f {
        return if fraction != 0 {
            0
        } else if negative {
            low as i16 as u16
        } else {
            high as u16
        };
    }
    if raw_exp == 0 || (negative && !signed) {
        return 0;
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = fraction + 1024;
    let shift = 10 - exponent;
    let mut value = if shift > 0 {
        magnitude / 2_i64.pow(shift as u32)
    } else {
        magnitude * 2_i64.pow((-shift) as u32)
    };
    if negative {
        value = -value;
    }
    value.clamp(low, high) as u16
}

/// Non-NaN binary16 patterns, used as exact binary32 inputs for the
/// round-trip sweep.
fn f16_as_f32(half: u16) -> u32 {
    f16_to_f32_bits(half).expect("the pattern list excludes NaN")
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        // Exhaustive 16-bit input sweeps: all 65,536 source patterns split into
        // sixteen bounded programs of 4,096 lanes.
        for block in 0..16u32 {
            let raw_input: Vec<u32> = (0..4096u32).map(|lane| block * 4096 + lane).collect();
            // The binary16-to-binary32 sweep skips the NaN patterns by
            // replacing them with +infinity in both the input and the
            // expectation; NaN refusal has its own test.
            let input: Vec<u32> = if matches!(op, 11 | 82 | 83) {
                raw_input
                    .iter()
                    .map(|&raw| {
                        let half = (raw & 0xffff) as u16;
                        if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                            0x7c00
                        } else {
                            raw
                        }
                    })
                    .collect()
            } else {
                raw_input
            };
            let expected: Vec<u32> = match op {
                11 => input
                    .iter()
                    .map(|&raw| f16_to_f32_bits((raw & 0xffff) as u16).unwrap())
                    .collect(),
                10 => input
                    .iter()
                    .map(|&raw| match f32_to_f16_bits(raw) {
                        Some(value) => u32::from(value),
                        None => 0,
                    })
                    .collect(),
                _ => input.iter().map(|&raw| expected(op, raw)).collect(),
            };
            let alu = if op == 11 {
                // The fp16 source is the low half of the lane word; the high
                // half is ignored.
                vop1(op, 2, vgpr(1))
            } else {
                vop1(op, 2, vgpr(1))
            };
            cases.push(case(
                name,
                format!("{name} sweep block {block}"),
                &[],
                &alu,
                input,
                expected,
            ));
        }
        // The first operand position of the f32 source uses exact binary16
        // values so the 16-bit round trip is observable.
        if op == 10 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let half = (lane * 7) as u16;
                    if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                        f16_as_f32(0)
                    } else {
                        f16_as_f32(half)
                    }
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&bits| u32::from(f32_to_f16_bits(bits).unwrap()))
                .collect();
            cases.push(case(
                name,
                "v_cvt_f16_f32 exact f16 inputs".into(),
                &[],
                &vop1(op, 2, vgpr(1)),
                input,
                expected,
            ));
        }
    }

    // The VOP3 encodings of the same two conversions. The VOP3 rule in this
    // batch accepts a VGPR source only.
    for (vop1_op, vop3_op, name) in [
        (10u32, 394u32, "v_cvt_f16_f32_vop3"),
        (11, 395, "v_cvt_f32_f16_vop3"),
        (80, 464, "v_cvt_f16_u16_vop3"),
        (81, 465, "v_cvt_f16_i16_vop3"),
        (82, 466, "v_cvt_u16_f16_vop3"),
        (83, 467, "v_cvt_i16_f16_vop3"),
    ] {
        for block in 0..16u32 {
            let raw_input: Vec<u32> = (0..4096u32).map(|lane| block * 4096 + lane).collect();
            let input: Vec<u32> = if matches!(vop1_op, 11 | 82 | 83) {
                raw_input
                    .iter()
                    .map(|&raw| {
                        let half = (raw & 0xffff) as u16;
                        if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                            0x7c00
                        } else {
                            raw
                        }
                    })
                    .collect()
            } else {
                raw_input
            };
            let expected: Vec<u32> = match vop1_op {
                11 => input
                    .iter()
                    .map(|&raw| f16_to_f32_bits((raw & 0xffff) as u16).unwrap())
                    .collect(),
                10 => input
                    .iter()
                    .map(|&raw| match f32_to_f16_bits(raw) {
                        Some(value) => u32::from(value),
                        None => 0,
                    })
                    .collect(),
                _ => input.iter().map(|&raw| expected(vop1_op, raw)).collect(),
            };
            cases.push(case(
                name,
                format!("{name} sweep block {block}"),
                &[],
                &vop3_unary(vop3_op, 2, vgpr(1)),
                input,
                expected,
            ));
        }
    }
    // Directed boundaries: the overflow threshold, subnormal boundary, signed
    // zeros and infinities for the binary32 source.
    let directed = [
        0x7f80_0000u32, // +inf
        0xff80_0000,    // -inf
        0x0000_0000,    // +0
        0x8000_0000,    // -0
        0x3880_0000,    // 2^-14, the smallest normal binary16
        0x387f_ffff,    // just below 2^-14
        0x3300_0000,    // 2^-24, the smallest subnormal binary16
        0x4700_0000,    // 32768
        0x477f_e000,    // 65504, the largest finite binary16
        0x477f_f000,    // 65520, the overflow midpoint
        0x477f_efff,    // just below the overflow midpoint
        0x477f_f001,    // just above the overflow midpoint
        0x4780_0000,    // 65536, overflows
        0x7f7f_ffff,    // the largest finite binary32
    ];
    let input: Vec<u32> = directed.iter().copied().cycle().take(16).collect();
    let expectation: Vec<u32> = input
        .iter()
        .map(|&bits| match f32_to_f16_bits(bits) {
            Some(value) => u32::from(value),
            None => 0,
        })
        .collect();
    cases.push(case(
        "v_cvt_f16_f32",
        "v_cvt_f16_f32 boundaries".into(),
        &[],
        &vop1(10, 2, vgpr(1)),
        input,
        expectation,
    ));
    // The same values as literal sources.
    for (index, &bits) in directed.iter().enumerate().take(8) {
        if f32_to_f16_bits(bits).is_none() {
            continue;
        }
        let expected_bits = u32::from(f32_to_f16_bits(bits).unwrap());
        cases.push(case(
            "v_cvt_f16_f32",
            format!("v_cvt_f16_f32 literal {index}"),
            &[],
            &vop1_literal(10, 2, bits),
            vec![0; 4],
            vec![expected_bits; 4],
        ));
    }
    // Boundaries for the FP16 to integer forms: largest finite positive and
    // negative values, infinities, signed zeros, subnormals and values around
    // the signed saturation limits.
    let half_boundaries: [u32; 16] = [
        0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x0000, 0x8000, 0x0001, 0x8001, 0x3c00, 0xbc00, 0x7800,
        0xf800, 0x7b00, 0xfb00, 0x0400, 0x8400,
    ];
    for op in [82u32, 83] {
        let input: Vec<u32> = half_boundaries.iter().copied().cycle().take(16).collect();
        let expectation: Vec<u32> = input.iter().map(|&raw| expected(op, raw)).collect();
        cases.push(case(
            if op == 82 {
                "v_cvt_u16_f16"
            } else {
                "v_cvt_i16_f16"
            },
            format!("{op} half boundaries"),
            &[],
            &vop1(op, 2, vgpr(1)),
            input,
            expectation,
        ));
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
fn half_conversions_match_the_exact_model_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 6 * 16 + 1 + 1 + 8 + 2 + 6 * 16);
    check_cpu_interpreters(&cases);
    eprintln!(
        "vop1_f16_conversions: {} CPU cases per interpreter",
        cases.len()
    );
}

#[test]
fn compiler_accepts_the_half_conversion_domain() {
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
fn unsupported_half_conversion_encodings_are_refused() {
    let setup = [vmov(3, 0x3c01_b2a1)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut reject = |label: String, alu: Vec<u32>| {
        assert_rejected(&program(&setup, &alu), offset, &label);
        count += 1;
    };
    // Integer and float inline constants are outside the narrowed float source
    // domain of the two binary16/binary32 conversion forms.
    for selector in [128u32, 160, 192, 208] {
        for op in [10u32, 11, 82, 83] {
            reject(
                format!("inline selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    // Special and reserved selectors are refused for every form.
    for selector in [107u32, 124, 125, 126, 127, 240, 247, 254] {
        for op in [10u32, 11, 80, 81, 82, 83] {
            reject(
                format!("special selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    // Unsupported VOP1 opcodes.
    for op in [3u32, 4, 9, 12, 13, 15, 16, 21, 25] {
        reject(
            format!("unsupported VOP1 opcode {op}"),
            vop1(op, 2, vgpr(1)),
        );
    }
    assert_eq!(count, 4 * 4 + 8 * 6 + 9);
    eprintln!("vop1_f16_conversions: {count} controlled rejections");
}

#[test]
fn nan_conversion_inputs_are_refused_at_run_time() {
    let setup: [[u32; 2]; 0] = [];
    let offset = 12;
    for op in [10u32, 11, 82, 83] {
        let code = program(&setup, &vop1(op, 2, vgpr(1)));
        assert!(compile(Architecture::Gfx1030, &code).is_ok());
        let input = if matches!(op, 11 | 82 | 83) {
            0x7e00
        } else {
            0x7fc0_0000
        };
        let reference = xenora_ref::execute(&code, &[input]).expect_err("NaN");
        assert_eq!(reference.offset, offset);
        let independent = independent_ref::execute(&code, &[input]).expect_err("NaN");
        assert!(independent.starts_with(&format!("{offset:#x}:")));
    }
    // A quiet NaN as a literal f32 source.
    let code = program(&[], &vop1_literal(10, 2, 0x7fc0_0000));
    assert!(xenora_ref::execute(&code, &[0]).is_err());
    assert!(independent_ref::execute(&code, &[0]).is_err());
    eprintln!("vop1_f16_conversions: NaN domain refusals checked");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn half_conversions_match_the_exact_model_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact model");
    eprintln!(
        "vop1_f16_conversions: {} Metal cases in {programs} programs",
        cases.len()
    );
}
