// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the VOP1 binary32/integer conversions of AMD
//! RDNA 2 ISA guide §12.8: `V_CVT_U32_F32` and `V_CVT_I32_F32` (printed page
//! 138: truncation toward zero, saturation of out-of-range values and
//! infinity, NaN converted to zero) and `V_CVT_OFF_F32_I4` (printed page 139:
//! the exact signed 4-bit offset table from -0.5 to +0.4375). Expectations
//! come from an exact binary64 model of the binary32 input (every binary32
//! value is exactly representable in binary64) and the printed offset table
//! computed arithmetically. Nothing here imports the production decoder, the
//! registry or either reference implementation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

const FORMS: [(u32, &str); 5] = [
    (7, "v_cvt_u32_f32"),
    (8, "v_cvt_i32_f32"),
    (12, "v_cvt_rpi_i32_f32"),
    (13, "v_cvt_flr_i32_f32"),
    (14, "v_cvt_off_f32_i4"),
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP1 encoding: ENCODING 0b0111111 in bits 31:25, VDST 24:17, OP 16:9 and
/// SRC0 in 8:0.
fn vop1(op: u32, dst: u32, source: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | (source & 0x1ff)]
}

fn vop1_literal(op: u32, dst: u32, literal: u32) -> Vec<u32> {
    vec![0x7e00_0000 | dst << 17 | op << 9 | 255, literal]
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

/// The printed 4-bit offset table, computed from the signed nibble scaled by
/// 1/16, which is exact in binary32.
fn i4_expected(nibble: u32) -> u32 {
    let signed = if nibble & 0x8 != 0 {
        nibble as i32 - 16
    } else {
        nibble as i32
    };
    ((signed as f32) / 16.0).to_bits()
}

/// Floor/nearest/truncating binary32 to 32-bit integer with saturation and NaN
/// to zero, using an exact binary64 intermediate.
fn int_expected_mode(bits: u32, signed: bool, mode: u8) -> u32 {
    let value = f64::from(f32::from_bits(bits));
    if value.is_nan() {
        return 0;
    }
    let rounded = match mode {
        1 => value.floor(),
        2 => (value + 0.5).floor(),
        _ => value.trunc(),
    };
    if signed {
        rounded.clamp(-2147483648.0, 2147483647.0) as i32 as u32
    } else {
        rounded.clamp(0.0, 4294967295.0) as u32
    }
}

/// VOP3 unary encoding: VDST 7:0 and OP 25:16 in the first word; the VGPR
/// source and inline-zero unused fields in the second.
fn vop3_unary(op: u32, dst: u32, source: u32) -> [u32; 2] {
    [
        0xd400_0000 | (op << 16) | dst,
        source | (128 << 9) | (128 << 18),
    ]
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
        family: "vop1 float/integer conversion",
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

/// A deterministic binary32 pattern sweep that covers finite values across all
/// exponent ranges, both signs, subnormals, infinities and NaNs.
fn pattern(lane: u32) -> u32 {
    let mixed = lane.wrapping_mul(2_654_435_761).rotate_left(13);
    if lane.is_multiple_of(5) {
        // Values around the useful integer boundaries.
        let offset = (lane % 32) as i32 - 16;
        let base = match (lane / 5) % 4 {
            0 => 0.5_f32,
            1 => 2147483648.0,
            2 => 4294967296.0,
            _ => 1.0,
        };
        (base + offset as f32).to_bits()
    } else {
        mixed
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        if op == 14 {
            // Every signed nibble with different upper-bit patterns.
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| lane.wrapping_mul(0x1111_1111) | (lane & 0xf))
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&raw| {
                    let _ = raw;
                    i4_expected(raw & 0xf)
                })
                .collect();
            cases.push(case(
                name,
                "v_cvt_off_f32_i4 table sweep".into(),
                &[],
                &vop1(op, 2, vgpr(1)),
                input,
                expected,
            ));
            for nibble in [0x8u32, 0xf] {
                cases.push(case(
                    name,
                    format!("v_cvt_off_f32_i4 literal nibble {nibble:#x}"),
                    &[],
                    &vop1_literal(op, 2, nibble),
                    vec![0; 4],
                    vec![i4_expected(nibble); 4],
                ));
            }
            continue;
        }
        let signed = matches!(op, 8 | 12 | 13);
        let mode = match op {
            13 => 1,
            12 => 2,
            _ => 0,
        };
        // Sixteen bounded sweeps of the binary32 pattern space.
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| pattern(block * 4096 + lane))
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&bits| int_expected_mode(bits, signed, mode))
                .collect();
            cases.push(case(
                name,
                format!("{name} pattern sweep {block}"),
                &[],
                &vop1(op, 2, vgpr(1)),
                input,
                expected,
            ));
        }
        for (index, bits) in [
            0x0000_0000u32,
            0x8000_0000,
            0x3f00_0000,
            0xbf00_0000,
            0x3fc0_0000,
            0x4f00_0000,
            0x4f80_0000,
            0xcf00_0000,
            0xcf80_0000,
            0x7f80_0000,
            0xff80_0000,
            0x7fc0_0000,
            0xffc0_0000,
        ]
        .iter()
        .enumerate()
        {
            cases.push(case(
                name,
                format!("{name} literal boundary {index}"),
                &[],
                &vop1_literal(op, 2, *bits),
                vec![0; 4],
                vec![int_expected_mode(*bits, signed, mode); 4],
            ));
        }
    }
    // VOP3 encodings of floor and nearest with ties toward positive infinity.
    for (op3, name, mode) in [
        (397u32, "v_cvt_flr_i32_f32_vop3", 1u8),
        (396, "v_cvt_rpi_i32_f32_vop3", 2),
    ] {
        for block in 0..16u32 {
            let input: Vec<u32> = (0..4096u32)
                .map(|lane| pattern(block * 4096 + lane))
                .collect();
            let expected: Vec<u32> = input
                .iter()
                .map(|&bits| int_expected_mode(bits, true, mode))
                .collect();
            cases.push(case(
                name,
                format!("{name} pattern sweep {block}"),
                &[],
                &vop3_unary(op3, 2, vgpr(1)),
                input,
                expected,
            ));
        }
    }
    // Guide 12.8 explicitly gives RPI as floor(S0.f + 0.5). Literal
    // expectations distinguish ceiling, ties-to-even and binary32 addition.
    let directed = [
        (0x3e80_0000, 0),          // +0.25
        (0x3eff_ffff, 0),          // next below +0.5
        (0x3f00_0000, 1),          // +0.5
        (0x3f00_0001, 1),          // next above +0.5
        (0xbeff_ffff, 0),          // next above -0.5
        (0xbf00_0000, 0),          // -0.5
        (0xbf00_0001, -1),         // next below -0.5
        (0xbfbf_ffff, -1),         // next above -1.5
        (0xbfc0_0000, -1),         // -1.5
        (0xbfc0_0001, -2),         // next below -1.5
        (0x4aff_ffff, 8_388_608),  // last half-integer below 2^23
        (0x4b00_0001, 8_388_609),  // exact odd integer above 2^23
        (0xcb00_0001, -8_388_609), // negative exact odd integer
        (0x4eff_ffff, 2_147_483_520),
        (0x4f00_0000, i32::MAX),
        (0xcf00_0000, i32::MIN),
    ];
    for (name, alu) in [
        ("v_cvt_rpi_i32_f32", vop1(12, 2, vgpr(1))),
        (
            "v_cvt_rpi_i32_f32_vop3",
            vop3_unary(396, 2, vgpr(1)).to_vec(),
        ),
    ] {
        cases.push(case(
            name,
            format!("{name} directed half ties and large integral values"),
            &[],
            &alu,
            directed.iter().map(|&(bits, _)| bits).collect(),
            directed
                .iter()
                .map(|&(_, expected)| expected as u32)
                .collect(),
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
fn float_integer_conversions_match_the_exact_model_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 4 * 16 + 4 * 13 + 3 + 2 * 16 + 2);
    check_cpu_interpreters(&cases);
    eprintln!(
        "vop1_float_int_conversions: {} CPU cases per interpreter",
        cases.len()
    );
}

#[test]
fn compiler_accepts_the_float_integer_conversion_domain() {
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
fn unsupported_float_integer_conversion_encodings_are_refused() {
    let setup = [vmov(3, 0x3f80_0000)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut reject = |label: String, alu: Vec<u32>| {
        assert_rejected(&program(&setup, &alu), offset, &label);
        count += 1;
    };
    // The two binary32-source forms refuse integer inline constants; the 4-bit
    // form accepts them because its source is an integer encoding.
    for selector in [128u32, 160, 192, 208] {
        for op in [7u32, 8] {
            reject(
                format!("inline selector {selector} for opcode {op}"),
                vop1(op, 2, selector),
            );
        }
    }
    for selector in [107u32, 124, 125, 126, 127, 240, 247, 254] {
        for op in [7u32, 8, 14] {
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
    assert_eq!(count, 4 * 2 + 8 * 3 + 11);
    eprintln!("vop1_float_int_conversions: {count} controlled rejections");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn float_integer_conversions_match_the_exact_model_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the exact model");
    eprintln!(
        "vop1_float_int_conversions: {} Metal cases in {programs} programs",
        cases.len()
    );
}
