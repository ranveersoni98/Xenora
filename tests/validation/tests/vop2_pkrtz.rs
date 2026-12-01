// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for `V_CVT_PKRTZ_F16_F32`, the packed binary32 to
//! binary16 conversion with round-toward-zero (AMD RDNA 2 ISA guide §12.7,
//! printed page 135). Expectations come from an exact integer model of the
//! binary32 fields; nothing here imports the production decoder, the registry
//! or either reference implementation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP2 encoding: OP bits 25-30, VDST 24:17, VSRC1 16:9, SRC0 8:0.
fn vop2(dst: u32, src0: u32, vsrc1: u32) -> u32 {
    (dst << 17) | (vsrc1 << 9) | (47 << 25) | (src0 & 0x1ff)
}

fn vop2_literal(dst: u32, literal: u32, vsrc1: u32) -> [u32; 2] {
    [(dst << 17) | (vsrc1 << 9) | (47 << 25) | 0xff, literal]
}

fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

fn program(setup: &[[u32; 2]], alu: &[u32]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.extend_from_slice(alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// Exact binary32 to binary16 round-toward-zero conversion, or `None` for NaN.
fn rtz_expected(bits: u32) -> Option<u16> {
    let sign = (bits >> 31) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some((sign << 15) | 0x7c00);
    }
    if raw_exp == 0 {
        return Some(sign << 15);
    }
    let exponent = raw_exp as i32 - 127;
    if exponent > 15 {
        return Some((sign << 15) | 0x7c00);
    }
    let significand = fraction | 0x80_0000;
    if exponent >= -14 {
        let e16 = (exponent + 15) as u16;
        let mantissa = ((significand >> 13) & 0x3ff) as u16;
        return Some((sign << 15) | (e16 << 10) | mantissa);
    }
    let shift = (-exponent - 1) as u32;
    let value = if shift >= 32 { 0 } else { significand >> shift };
    Some((sign << 15) | (value as u16))
}

fn expected(first: u32, second: u32) -> u32 {
    u32::from(rtz_expected(first).expect("NaN is sanitized"))
        | (u32::from(rtz_expected(second).expect("NaN is sanitized")) << 16)
}

/// Deterministic binary32 pattern sweep mixing binary16-derived values with
/// pseudorandom words and directed conversion boundaries.
fn pattern(lane: u32) -> u32 {
    match lane % 4 {
        0 => {
            let half = (lane % 65536) as u16;
            // Expand the binary16 value exactly to binary32 through the same
            // integer model used by the expectation.
            let sign = u32::from(half & 0x8000) << 16;
            let raw_exp = (half >> 10) & 0x1f;
            let fraction = u32::from(half & 0x3ff);
            if raw_exp == 0 {
                if fraction == 0 {
                    sign
                } else {
                    let mut value = fraction;
                    let mut exponent = -14i32;
                    while value & 0x400 == 0 {
                        value <<= 1;
                        exponent -= 1;
                    }
                    sign | (((exponent + 127) as u32) << 23) | ((value & 0x3ff) << 13)
                }
            } else if raw_exp == 0x1f {
                sign | 0x7f80_0000 | (fraction << 13)
            } else {
                sign | ((u32::from(raw_exp) + 127 - 15) << 23) | (fraction << 13)
            }
        }
        1 => 0x477f_f000u32, // 65520, the binary16 overflow midpoint
        2 => (lane.wrapping_mul(2_654_435_761).rotate_left(9)) | 1,
        _ => (lane % 64) + 0x3f80_0000,
    }
}

fn case(
    label: String,
    setup: &[[u32; 2]],
    alu: &[u32],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form: "v_cvt_pkrtz_f16_f32",
        family: "vop2 pkrtz",
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let constants = [
        0x3f80_0000u32,
        0x477f_f000,
        0x4780_0000,
        0xbf80_0000,
        0x3880_0000,
        0x3300_0000,
        0x7f80_0000,
        0x0000_0001,
    ];
    for constant in constants {
        for block in 0..2u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| {
                    let raw = pattern(block * 4096 + lane);
                    if raw & 0x7f80_0000 == 0x7f80_0000 && raw & 0x007f_ffff != 0 {
                        0x7f80_0000
                    } else {
                        raw
                    }
                })
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&first| expected(first, constant))
                .collect();
            cases.push(case(
                format!("constant {constant:#010x} block {block}"),
                &[vmov(3, constant)],
                &[vop2(2, vgpr(1), 3)],
                input,
                expected,
            ));
        }
    }
    // Literal SRC0 variants against a fixed VSRC1.
    for literal in [0x477f_f000u32, 0x7f80_0000, 0x3f00_0000, 0x0000_0001] {
        let expected = vec![expected(literal, 0x3f80_0000); 4];
        cases.push(case(
            format!("literal {literal:#010x}"),
            &[vmov(3, 0x3f80_0000)],
            &vop2_literal(2, literal, 3),
            vec![0; 4],
            expected,
        ));
    }
    // Directed boundaries across both halves.
    let boundary = [
        0x477f_e000u32,
        0x477f_f000,
        0x477f_efff,
        0x4780_0000,
        0x7f80_0000,
        0xff80_0000,
        0x0000_0000,
        0x8000_0000,
        0x3880_0000,
        0x3300_0000,
        0x0000_0001,
        0x8000_0001,
        0xbf7f_ffff,
        0x4f7f_ffff,
        0xcf7f_ffff,
        0x7f7f_ffff,
    ];
    let input: Vec<u32> = boundary.iter().copied().cycle().take(16).collect();
    let expected: Vec<u32> = input
        .iter()
        .map(|&first| expected(first, 0x477f_f000))
        .collect();
    cases.push(case(
        "boundaries".into(),
        &[vmov(3, 0x477f_f000)],
        &[vop2(2, vgpr(1), 3)],
        input,
        expected,
    ));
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
fn pkrtz_matches_the_exact_model_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 2 * 8 + 4 + 1);
    check_cpu_interpreters(&cases);
    eprintln!("vop2_pkrtz: {} CPU cases per interpreter", cases.len());
}

#[test]
fn compiler_accepts_the_pkrtz_domain() {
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
fn unsupported_pkrtz_encodings_are_refused() {
    let offset = 12;
    let mut count = 0;
    let mut reject = |label: String, alu: Vec<u32>| {
        assert_rejected(&program(&[], &alu), offset, &label);
        count += 1;
    };
    for selector in [128u32, 160, 192, 208] {
        reject(
            format!("inline selector {selector}"),
            vec![vop2(2, selector, 3)],
        );
    }
    for selector in [107u32, 124, 125, 126, 127, 240, 247, 254] {
        reject(
            format!("special selector {selector}"),
            vec![vop2(2, selector, 3)],
        );
    }
    for op in [46u32, 48, 49, 55, 56, 63, 64, 101] {
        reject(
            format!("unsupported VOP2 opcode {op}"),
            vec![(2 << 17) | (3 << 9) | (op << 25) | 0x101],
        );
    }
    assert_eq!(count, 4 + 8 + 8);
    eprintln!("vop2_pkrtz: {count} controlled rejections");
}

#[test]
fn nan_conversion_inputs_are_refused_at_run_time() {
    let code = program(&[vmov(3, 0x7fc0_0000)], &[vop2(2, vgpr(1), 3)]);
    assert!(compile(Architecture::Gfx1030, &code).is_ok());
    for input in [0u32, 0x7fc0_0000] {
        let reference = xenora_ref::execute(&code, &[input]).expect_err("NaN");
        assert_eq!(reference.offset, 20);
        let independent = independent_ref::execute(&code, &[input]).expect_err("NaN");
        assert!(independent.starts_with("0x14:"));
    }
    eprintln!("vop2_pkrtz: NaN domain refusals checked");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn pkrtz_matches_the_exact_model_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact model");
    eprintln!(
        "vop2_pkrtz: {} Metal cases in {programs} programs",
        cases.len()
    );
}
