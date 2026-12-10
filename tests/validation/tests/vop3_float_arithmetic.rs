// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A encodings of the six VOP2 binary32 arithmetic forms. AMD
//! RDNA 2 ISA guide sections 3.5, 12.7, 12.12 and 13.3.4. The arithmetic
//! expectations below are transcribed from the guide's VOP2 pseudocode in
//! exact arithmetic; the encoding checks use the public VOP3 field layout.
//! This file does not use the production decoder or production ISA tables to
//! derive expected values.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 6] = [
    (259, "v_add_f32"),
    (260, "v_sub_f32"),
    (261, "v_subrev_f32"),
    (264, "v_mul_f32"),
    (271, "v_min_f32"),
    (272, "v_max_f32"),
];

// Normal, zero, infinity, quiet-NaN and rounding-boundary pairs. Cases whose
// inputs or exact results are outside the pinned arithmetic domain are not
// positive cases; representatives are tested as explicit refusals below.
const PAIRS: [(u32, u32); 24] = [
    (0x3f80_0000, 0x4000_0000), // 1, 2
    (0x0000_0000, 0x8000_0000), // +0, -0
    (0x8000_0000, 0x0000_0000), // -0, +0
    (0x8000_0000, 0x8000_0000), // -0, -0
    (0x7f80_0000, 0x3f80_0000), // +inf, 1
    (0x7f80_0000, 0xff80_0000), // +inf, -inf
    (0x7f80_0000, 0x7f80_0000), // +inf, +inf
    (0x8000_0000, 0xff80_0000), // -0, -inf
    (0x7fc0_0000, 0x3f80_0000), // qNaN, 1
    (0x3f80_0000, 0x7fc0_0000), // 1, qNaN
    (0x7fc0_0001, 0xffc0_0002), // qNaN, -qNaN
    (0x7fc0_0000, 0x7f80_0000), // qNaN, +inf
    (0x7fc0_0000, 0x8000_0000), // qNaN, -0
    (0x3f80_0000, 0x3380_0000), // 1, 2^-24 tie
    (0x3f80_0001, 0x3380_0000), // 1+ulp, 2^-24
    (0x3f80_0001, 0x3f80_0001), // (1+ulp)^2 rounds
    (0x7f7f_ffff, 0x7f7f_ffff), // maximum, maximum
    (0x7f7f_ffff, 0x7300_0000), // maximum, half its ulp
    (0x0080_0000, 0x3f00_0000), // min normal, 0.5
    (0xc000_0000, 0xbf80_0000), // -2, -1
    (0xbf80_0000, 0x4000_0000), // -1, 2
    (0x3fc0_0000, 0x3fc0_0000), // 1.5, 1.5
    (0x3dcc_cccd, 0x3e4c_cccd), // 0.1, 0.2
    (0x5f80_0000, 0x5f80_0000), // 2^64, 2^64
];
const MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];

fn is_nan(bits: u32) -> bool {
    bits & 0x7fff_ffff > 0x7f80_0000
}

/// Result bits D.f for S0 = `a` and S1 = `b`, transcribed from guide 12.7
/// pages 131-133. The sum, difference or product of two binary32 values is
/// exact in binary64 and rounds once back to binary32. `None` marks inputs or
/// results outside the pinned domain: subnormal inputs, NaN inputs/results
/// for arithmetic, signalling NaNs for MIN/MAX, and nonzero results below
/// 2^-126 whose output flushing is unpinned.
fn expected(op: u32, a: u32, b: u32) -> Option<u32> {
    let subnormal = |x: u32| x & 0x7f80_0000 == 0 && x & 0x007f_ffff != 0;
    if subnormal(a) || subnormal(b) {
        return None;
    }
    if matches!(op, 271 | 272) {
        let signalling = |x: u32| is_nan(x) && x & 0x0040_0000 == 0;
        if signalling(a) || signalling(b) {
            return None;
        }
        let (x, z) = (f64::from(f32::from_bits(a)), f64::from(f32::from_bits(b)));
        return Some(if is_nan(a) {
            b
        } else if is_nan(b) {
            a
        } else if a == 0x0000_0000 && b == 0x8000_0000 {
            if op == 271 { b } else { a }
        } else if a == 0x8000_0000 && b == 0x0000_0000 {
            if op == 271 { a } else { b }
        } else if op == 271 {
            if x < z { a } else { b }
        } else if x >= z {
            a
        } else {
            b
        });
    }
    if is_nan(a) || is_nan(b) {
        return None;
    }
    let (x, z) = (f64::from(f32::from_bits(a)), f64::from(f32::from_bits(b)));
    let d = match op {
        259 => x + z,
        260 => x - z,
        261 => z - x,
        _ => x * z,
    };
    if d.is_nan() || (d != 0.0 && d.abs() < 2f64.powi(-126)) {
        return None;
    }
    Some((d as f32).to_bits())
}

/// VOP3A: OP 25:16, VDST 7:0, two VGPR sources, inline zero at SRC2.
fn vop3(op: u32, dst: u32, a: u32, b: u32) -> [u32; 2] {
    [
        0xd400_0000 | op << 16 | dst,
        (256 + a) | (256 + b) << 9 | 128 << 18,
    ]
}

fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

fn smov(dst: u32, value: u32) -> [u32; 2] {
    [0xbe80_03ff | dst << 16, value]
}

fn setup(b: u32, exec: u32, scc: bool) -> Vec<u32> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70]; // load v1
    code.extend(vmov(255, b));
    code.extend(vmov(2, 0xabad_1dea));
    code.extend(smov(106, 0x1357_9bdf));
    code.push(if scc { 0xbf06_8080 } else { 0xbf06_8180 });
    code.extend(smov(126, exec));
    code
}

fn finish(mut code: Vec<u32>, dst: u32) -> Vec<u8> {
    // Restore EXEC, read D and VCC_LO, and XOR in v1 when SCC is set.
    code.extend([
        0xbefe_03c1,
        0x7e04_0300 | dst,
        0x7e0c_026a,
        0x3a04_0506,
        0xbf84_0001,
        0x3a04_0501,
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    words(&code)
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for (a, b) in PAIRS {
            // The register matrix uses both operand orders and the overlapping
            // v255/v255 shape. Keep only pairs inside the pinned domain for
            // every shape.
            if expected(op, a, b).is_none()
                || expected(op, b, a).is_none()
                || expected(op, b, b).is_none()
            {
                continue;
            }
            for (dst, src0, src1) in [
                (2, 1, 255),
                (2, 255, 1),
                (1, 1, 255),
                (255, 1, 255),
                (255, 255, 255),
            ] {
                // SRC0/SRC1 reversal changes the non-commutative subtraction
                // forms, so use the operand values after register selection.
                for exec in MASKS {
                    for lanes in [7, 32, 45] {
                        let scc = dst == 255;
                        let mut code = setup(b, exec, scc);
                        code.extend(vop3(op, dst, src0, src1));
                        let input = vec![a; lanes];
                        let expected_words = input
                            .iter()
                            .enumerate()
                            .map(|(lane, &x)| {
                                let read = |reg| if reg == 1 { x } else { b };
                                // Guide 3.3: a disabled lane retains its previous VGPR.
                                let d = if exec & (1 << (lane % 32)) != 0 {
                                    expected(op, read(src0), read(src1)).unwrap()
                                } else {
                                    match dst {
                                        1 => x,
                                        255 => b,
                                        _ => 0xabad_1dea,
                                    }
                                };
                                d ^ 0x1357_9bdf ^ if scc { x } else { 0 }
                            })
                            .collect();
                        cases.push(Case {
                            form: name,
                            family: "vop3 float arithmetic",
                            label: format!(
                                "{name} v{dst}, v{src0}, v{src1} ({a:#x}, {b:#x}), EXEC={exec:#x}, {lanes} lanes"
                            ),
                            code: finish(code, dst),
                            input,
                            expected: expected_words,
                        });
                    }
                }
            }
        }
    }
    cases
}

fn checked_cases() -> Vec<Case> {
    let cases = cases();
    assert!(cases.len() > 4_000, "only {} positive cases", cases.len());
    cases
}

#[test]
fn vop3_float_arithmetic_matches_the_guide() {
    // Guide-derived answers: signed zeros, quiet-NaN selection for MIN/MAX,
    // exact ties, overflow and reverse subtraction.
    assert_eq!(expected(259, 0x0000_0000, 0x8000_0000), Some(0x0000_0000));
    assert_eq!(expected(259, 0x8000_0000, 0x8000_0000), Some(0x8000_0000));
    assert_eq!(expected(260, 0x8000_0000, 0x0000_0000), Some(0x8000_0000));
    assert_eq!(expected(261, 0x0000_0000, 0x8000_0000), Some(0x8000_0000));
    assert_eq!(expected(259, 0x3f80_0000, 0x3380_0000), Some(0x3f80_0000));
    assert_eq!(expected(259, 0x3f80_0001, 0x3380_0000), Some(0x3f80_0002));
    assert_eq!(expected(264, 0x5f80_0000, 0x5f80_0000), Some(0x7f80_0000));
    assert_eq!(expected(271, 0x7fc0_0000, 0x3f80_0000), Some(0x3f80_0000));
    assert_eq!(expected(272, 0x7fc0_0001, 0xffc0_0002), Some(0xffc0_0002));
    assert_eq!(expected(271, 0x0000_0000, 0x8000_0000), Some(0x8000_0000));
    assert_eq!(expected(272, 0x0000_0000, 0x8000_0000), Some(0x0000_0000));

    let cases = checked_cases();
    for case in &cases {
        assert_eq!(
            xenora_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "reference: {}",
            case.label
        );
        assert_eq!(
            independent_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "independent: {}",
            case.label
        );
    }
    eprintln!(
        "vop3_float_arithmetic: {} cases per CPU interpreter",
        cases.len()
    );
}

fn refused_cases() -> Vec<(u32, u32, u32, &'static str)> {
    vec![
        (259, 0x0000_0001, 0x3f80_0000, "subnormal input"),
        (259, 0x7fc0_0000, 0x3f80_0000, "quiet NaN input"),
        (260, 0x7f80_0000, 0x7f80_0000, "infinity minus itself"),
        (260, 0x0080_0001, 0x0080_0000, "nonzero tiny result"),
        (264, 0x0000_0000, 0x7f80_0000, "zero times infinity"),
        (264, 0x1f80_0000, 0x1f80_0000, "tiny product"),
        (271, 0x7f80_0001, 0x3f80_0000, "signalling NaN input"),
        (271, 0x0000_0001, 0x3f80_0000, "subnormal input"),
        (272, 0x3f80_0000, 0xffbf_ffff, "signalling NaN input"),
        (272, 0x3f80_0000, 0x807f_ffff, "subnormal input"),
    ]
}

#[test]
fn vop3_float_arithmetic_refuses_unpinned_inputs_and_results() {
    for (op, a, b, why) in refused_cases() {
        assert_eq!(expected(op, a, b), None, "{op} {why}");
        let setup = setup(b, u32::MAX, false);
        let offset = setup.len() * 4;
        let mut code = setup.clone();
        code.extend(vop3(op, 2, 1, 255));
        let code = finish(code, 2);
        let input = [a; 4];
        let label = format!("op {op}: {why}");
        let err = xenora_ref::execute(&code, &input).expect_err(&label);
        assert_eq!(err.offset, offset, "reference: {label}: {err:?}");
        let err = independent_ref::execute(&code, &input).expect_err(&label);
        assert!(
            err.starts_with(&format!("{offset:#x}:")),
            "independent: {label}: {err}"
        );
        compile(Architecture::Gfx1030, &code)
            .unwrap_or_else(|error| panic!("compiler rejected {label}: {error:?}"));
    }
    eprintln!(
        "vop3_float_arithmetic: {} refused inputs/results per interpreter",
        refused_cases().len()
    );
}

#[test]
fn vop3_float_arithmetic_rejects_excluded_operands_and_modifiers() {
    let mut count = 0;
    for (op, name) in FORMS {
        let setup = setup(0x3f80_0000, u32::MAX, false);
        let offset = setup.len() * 4;
        let [head, tail] = vop3(op, 2, 1, 255);
        let mut check = |alu: &[u32]| {
            let mut code = setup.clone();
            code.extend(alu);
            let code = if alu.len() == 1 {
                words(&code)
            } else {
                finish(code, 2)
            };
            let input = [0x3f80_0000, 0x4000_0000];
            let label = format!("{name}: {alu:08x?}");
            let err = xenora_ref::execute(&code, &input).expect_err(&label);
            assert_eq!(err.offset, offset, "reference: {label}: {err:?}");
            let err = independent_ref::execute(&code, &input).expect_err(&label);
            assert!(
                err.starts_with(&format!("{offset:#x}:")),
                "independent: {label}: {err}"
            );
            let at = match compile(Architecture::Gfx1030, &code) {
                Err(CompileError::Decode(error)) => error.offset,
                // Native-form instructions (e.g. ABS-modified binary32
                // VOP3) are refused by the synthetic compiler's verify
                // stage rather than the decoder; same offset, same refusal.
                Err(CompileError::Verify { offset: at, .. }) => at,
                other => panic!("compiler did not reject {label}: {other:?}"),
            };
            assert_eq!(at, offset, "compiler: {label}");
            count += 1;
        };
        // ABS, OP_SEL and CLAMP in word 0. OMOD and NEG in word 1.
        // Bit 15 (CLAMP) is skipped: it is a no-op on FP ALU ops and is
        // admitted by decoder, reference, and independent reference.
        for bit in 8..16 {
            if bit == 15 {
                continue;
            }
            check(&[head | 1 << bit, tail]);
        }
        for bit in 27..32 {
            check(&[head, tail | 1 << bit]);
        }
        // Every non-VGPR SRC0/SRC1 selector, including literals.
        for selector in 0..256 {
            check(&[head, (tail & !511) | selector]);
            check(&[head, (tail & !(511 << 9)) | selector << 9]);
        }
        // SRC2 is unused and must stay inline zero (128).
        for selector in (0..512).filter(|&s| s != 128 && s != 0) {
            check(&[head, (tail & !(511 << 18)) | selector << 18]);
        }
        check(&[head]);
    }
    assert_eq!(count, 6 * (12 + 512 + 510 + 1));
    eprintln!("vop3_float_arithmetic: {count} rejections per interpreter/compiler");
}

#[test]
fn compiler_matches_the_vop3_float_arithmetic_operand_domain() {
    for case in &checked_cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_float_arithmetic_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = checked_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_float_arithmetic: {} Metal cases in {programs} programs",
        cases.len()
    );
}
