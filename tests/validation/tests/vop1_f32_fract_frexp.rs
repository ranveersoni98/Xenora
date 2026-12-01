// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the VOP1 binary32 fractional-part and
//! free-exponent forms (`V_FRACT_F32`, `V_FREXP_MANT_F32`,
//! `V_FREXP_EXP_I32_F32`) of AMD RDNA 2 ISA guide §12.8 (printed page 148) on
//! the pinned binary32 round and denormal modes (§6.4). Expectations come from
//! exact binary64 arithmetic: every binary32 value is exactly representable in
//! binary64, the fractional residual is exact there in this domain, and the
//! mantissa/exponent are recomputed from the binary fields. Nothing here
//! imports the production decoder, the registry or either reference.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

const FORMS: [(u32, &str); 3] = [
    (32, "v_fract_f32"),
    (64, "v_frexp_mant_f32"),
    (63, "v_frexp_exp_i32_f32"),
];

fn vgpr(index: u32) -> u32 {
    256 + index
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

/// Expected fractional part, or `None` for NaN/infinity.
fn fract_expected(bits: u32) -> Option<u32> {
    let value = f32::from_bits(bits);
    if value.is_nan() || value.is_infinite() {
        return None;
    }
    let wide = f64::from(value);
    let residual = wide - wide.floor();
    Some((residual as f32).to_bits())
}

/// Expected binary significant, or `None` for NaN.
fn mant_expected(bits: u32) -> Option<u32> {
    let sign = bits & 0x8000_0000;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some(bits);
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(bits);
        }
        let mut significand = fraction;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
        }
        return Some(sign | (126 << 23) | (significand & 0x7f_ffff));
    }
    Some(sign | (126 << 23) | fraction)
}

/// Expected free exponent, zero for zero, infinity and NaN.
fn exp_expected(bits: u32) -> u32 {
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return (-125 - shift) as u32;
    }
    (raw_exp as i32 - 126) as u32
}

/// Deterministic binary32 pattern sweep mixing binary16-derived values with
/// pseudorandom words and directed fractions.
fn pattern(lane: u32) -> u32 {
    if lane.is_multiple_of(4) {
        let half = (lane % 65536) as u16;
        f16_to_f32_bits(half).unwrap_or(0x3f80_0000)
    } else if lane % 4 == 1 {
        (lane.wrapping_mul(2_654_435_761).rotate_left(13)) | 1
    } else if lane % 4 == 2 {
        let offset = (lane % 32) as i32 - 16;
        let base = match (lane / 4) % 4 {
            0 => 0.5_f32,
            1 => 2f32.powi(-25),
            2 => 1.0,
            _ => -2.0,
        };
        (base + offset as f32).to_bits()
    } else {
        lane.wrapping_mul(0x9e37_79b9)
    }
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
        family: "vop1 f32 fract/frexp",
        label,
        code: program(alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let raw = pattern(block * 4096 + lane);
                    let refused = match op {
                        32 => (raw & 0x7f80_0000) == 0x7f80_0000,
                        64 => raw & 0x7f80_0000 == 0x7f80_0000 && raw & 0x007f_ffff != 0,
                        _ => false,
                    };
                    if refused { 0x3f80_0000 } else { raw }
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&bits| match op {
                    32 => fract_expected(bits).unwrap(),
                    64 => mant_expected(bits).unwrap(),
                    _ => exp_expected(bits),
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
        for (index, bits) in [
            0x0000_0000u32,
            0x8000_0000,
            0x3f80_0000,
            0xbf80_0000,
            0x7f7f_ffff,
            0xff7f_ffff,
            0x0000_0001,
            0x8000_0001,
        ]
        .iter()
        .enumerate()
        {
            let expected = match op {
                32 => fract_expected(*bits).unwrap(),
                64 => mant_expected(*bits).unwrap(),
                _ => exp_expected(*bits),
            };
            cases.push(case(
                name,
                format!("{name} literal {index}"),
                &vop1_literal(op, 2, *bits),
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
fn f32_fract_and_frexp_match_the_exact_model_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 3 * (16 + 8));
    check_cpu_interpreters(&cases);
    eprintln!(
        "vop1_f32_fract_frexp: {} CPU cases per interpreter",
        cases.len()
    );
}

#[test]
fn compiler_accepts_the_f32_fract_frexp_domain() {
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
fn unsupported_f32_fract_frexp_encodings_are_refused() {
    let offset = 12;
    let mut count = 0;
    let mut reject = |label: String, alu: Vec<u32>| {
        assert_rejected(&program(&alu), offset, &label);
        count += 1;
    };
    for selector in [128u32, 160, 192, 208] {
        for op in [32u32, 63, 64] {
            reject(
                format!("inline selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    for selector in [107u32, 124, 125, 126, 127, 240, 247, 254] {
        for op in [32u32, 63, 64] {
            reject(
                format!("special selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    for op in [0u32, 2, 3, 4, 9, 12, 13, 15, 16, 21, 22] {
        reject(
            format!("unsupported VOP1 opcode {op}"),
            vop1(op, 2, vgpr(1)),
        );
    }
    assert_eq!(count, 4 * 3 + 8 * 3 + 11);
    eprintln!("vop1_f32_fract_frexp: {count} controlled rejections");
}

#[test]
fn nan_inputs_follow_the_fract_frexp_rules() {
    for op in [32u32, 64] {
        let code = program(&vop1(op, 2, vgpr(1)));
        assert!(compile(Architecture::Gfx1030, &code).is_ok());
        for input in [0x7fc0_0000u32, 0xffc0_0000] {
            let reference = xenora_ref::execute(&code, &[input]).expect_err("NaN");
            assert_eq!(reference.offset, 12);
            let independent = independent_ref::execute(&code, &[input]).expect_err("NaN");
            assert!(independent.starts_with("0xc:"));
        }
    }
    // The fractional part also refuses infinity; the exponent form follows the
    // guide's zero rule for both NaN and infinity.
    let code = program(&vop1(32, 2, vgpr(1)));
    for input in [0x7f80_0000u32, 0xff80_0000] {
        assert!(xenora_ref::execute(&code, &[input]).is_err());
        assert!(independent_ref::execute(&code, &[input]).is_err());
    }
    let code = program(&vop1(63, 2, vgpr(1)));
    for input in [0x7fc0_0000u32, 0x7f80_0000, 0xff80_0000] {
        let reference = xenora_ref::execute(&code, &[input]).expect("exponent input");
        assert_eq!(reference, vec![0]);
        let independent = independent_ref::execute(&code, &[input]).expect("exponent input");
        assert_eq!(independent, vec![0]);
    }
    eprintln!("vop1_f32_fract_frexp: NaN/infinity rules checked");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn f32_fract_and_frexp_match_the_exact_model_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact model");
    eprintln!(
        "vop1_f32_fract_frexp: {} Metal cases in {programs} programs",
        cases.len()
    );
}
