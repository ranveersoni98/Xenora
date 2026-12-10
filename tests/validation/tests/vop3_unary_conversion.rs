// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A encodings of the six unary integer-to-binary32 conversion
//! forms. AMD RDNA 2 ISA guide sections 3.5, 6.4, 12.8, 12.12 and 13.3.4.
//! The arithmetic expectations below are transcribed from the guide's VOP1
//! pseudocode and the pinned round-to-nearest-even mode; the encoding checks
//! use the public VOP3 field layout. This file does not use the production
//! decoder or production ISA tables to derive expected values.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 6] = [
    (389, "v_cvt_f32_i32"),
    (390, "v_cvt_f32_u32"),
    (401, "v_cvt_f32_ubyte0"),
    (402, "v_cvt_f32_ubyte1"),
    (403, "v_cvt_f32_ubyte2"),
    (404, "v_cvt_f32_ubyte3"),
];
// Exact values, values around the 24-bit significand precision limit, ties in
// both directions, the signed extremes and byte-pattern words.
const VALUES: [u32; 24] = [
    0,
    1,
    64,
    255,
    256,
    0x0000_ffff,
    0x00ff_ffff,
    0x0100_0000,
    0x0100_0001,
    0x0100_0002,
    0x0100_0003,
    0x0100_0004,
    0x0100_0005,
    0x0200_0000,
    0x0200_0001,
    0x0200_0002,
    0x0200_0003,
    0x0200_0004,
    0x1234_5678,
    0x7fff_ffff,
    0x8000_0000,
    0x8000_0001,
    0xff00_0000,
    u32::MAX,
];
const MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];

/// Result bits D.f for integer source S0, transcribed from guide 12.8 pages
/// 138-139. Every 32-bit integer widens exactly to binary64; the single
/// rounding to binary32 is nearest even because MODE.FP_ROUND[1:0] is zero
/// (guide 3.5 page 15 and 6.4 page 47). A byte source is always exact.
fn expected(op: u32, s: u32) -> u32 {
    let value = match op {
        // D.f = (float)S0.i.
        389 => f64::from(s as i32),
        // D.f = (float)S0.u.
        390 => f64::from(s),
        // D.f = (float)(S0.u[7:0]), [15:8], [23:16] or [31:24].
        _ => f64::from((s >> (8 * (op - 401))) & 0xff),
    };
    (value as f32).to_bits()
}

/// VOP3A: OP 25:16, VDST 7:0, SRC0 a VGPR, SRC1/SRC2 inline zero.
fn vop3(op: u32, dst: u32, src: u32) -> [u32; 2] {
    [
        0xd400_0000 | op << 16 | dst,
        (256 + src) | 128 << 9 | 128 << 18,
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
        for b in VALUES {
            for (dst, src) in [(2, 1), (1, 1), (255, 1), (2, 255), (255, 255)] {
                for exec in MASKS {
                    for lanes in [7, 32, 45] {
                        let scc = dst == 255;
                        let mut code = setup(b, exec, scc);
                        code.extend(vop3(op, dst, src));
                        let input: Vec<_> = VALUES.into_iter().cycle().take(lanes).collect();
                        let expected = input
                            .iter()
                            .enumerate()
                            .map(|(lane, &x)| {
                                let source = if src == 1 { x } else { b };
                                // Guide 3.3: a disabled lane retains its previous VGPR.
                                let d = if exec & (1 << (lane % 32)) != 0 {
                                    expected(op, source)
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
                            family: "vop3 unary conversion",
                            label: format!(
                                "{name} v{dst}, v{src} ({b:#x}), EXEC={exec:#x}, {lanes} lanes"
                            ),
                            code: finish(code, dst),
                            input,
                            expected,
                        });
                    }
                }
            }
        }
    }
    cases
}

#[test]
fn vop3_unary_conversion_matches_the_guide() {
    // Guide-derived known answers: exact conversion, ties to even in both
    // directions, signed interpretation and byte selection.
    assert_eq!(expected(389, 0x0100_0001), 0x4b80_0000); // 2^24 + 1 ties down
    assert_eq!(expected(389, 0x0100_0003), 0x4b80_0002); // 2^24 + 3 ties up
    assert_eq!(expected(390, 0xffff_ffff), 0x4f80_0000); // u32::MAX -> 2^32
    assert_eq!(expected(389, 0xffff_ffff), 0xbf80_0000); // -1
    assert_eq!(expected(401, 0x1234_5678), 0x42f0_0000); // 120.0
    assert_eq!(expected(402, 0x1234_5678), 0x42ac_0000); // 86.0
    assert_eq!(expected(403, 0x1234_5678), 0x4250_0000); // 52.0
    assert_eq!(expected(404, 0x1234_5678), 0x4190_0000); // 18.0

    let cases = cases();
    assert_eq!(cases.len(), 6 * 24 * 5 * 4 * 3);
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
        "vop3_unary_conversion: {} cases per CPU interpreter",
        cases.len()
    );
}

#[test]
fn vop3_unary_conversion_rejects_excluded_operands_and_modifiers() {
    let mut count = 0;
    for (op, name) in FORMS {
        let setup = setup(7, u32::MAX, false);
        let offset = setup.len() * 4;
        let [head, tail] = vop3(op, 2, 1);
        let mut check = |alu: &[u32]| {
            let mut code = setup.clone();
            code.extend(alu);
            let code = if alu.len() == 1 {
                words(&code)
            } else {
                finish(code, 2)
            };
            let input = [1, 2];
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
                other => panic!("compiler did not reject {label}: {other:?}"),
            };
            assert_eq!(at, offset, "compiler: {label}");
            count += 1;
        };
        // ABS, OP_SEL and CLAMP in word 0. OMOD and NEG in word 1.
        for bit in 8..16 {
            check(&[head | 1 << bit, tail]);
        }
        for bit in 27..32 {
            check(&[head, tail | 1 << bit]);
        }
        // Every non-VGPR SRC0 selector, including the literal selector (there
        // is no literal dword in this narrowed form).
        for selector in 0..256 {
            check(&[head, (tail & !511) | selector]);
        }
        // SRC1 and SRC2 are unused and must stay inline zero (128).
        for selector in (0..512).filter(|&s| s != 128 && s != 0) {
            check(&[head, (tail & !(511 << 9)) | selector << 9]);
            check(&[head, (tail & !(511 << 18)) | selector << 18]);
        }
        check(&[head]);
    }
    assert_eq!(count, 6 * (13 + 256 + 2 * 510 + 1));
    eprintln!("vop3_unary_conversion: {count} rejections per interpreter/compiler");
}

#[test]
fn compiler_matches_the_vop3_unary_conversion_operand_domain() {
    for case in &cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_unary_conversion_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_unary_conversion: {} Metal cases in {programs} programs",
        cases.len()
    );
}

fn exhaustive_ubyte_cases() -> Vec<Case> {
    let input: Vec<u32> = (0..=u8::MAX)
        .map(|b| u32::from_le_bytes([b, b.wrapping_add(73), b ^ 0xa5, b.reverse_bits()]))
        .collect();
    let mut cases = Vec::with_capacity(16);
    for (slot, (op, name)) in FORMS[2..].iter().copied().enumerate() {
        for dst in [2u32, 255] {
            for exec in [u32::MAX, 0x5555_5555u32] {
                let mut code = setup(0, u32::MAX, false);
                code.push(0x7ffe_0301); // v_mov_b32_e32 v255, v1
                code.extend(smov(126, exec));
                code.extend(vop3(op, dst, 255));
                let bytes = finish(code, dst);
                let mut expected = Vec::with_capacity(input.len());
                for (lane, &word) in input.iter().enumerate() {
                    let enabled = exec & (1u32 << (lane % 32)) != 0;
                    let out = if enabled {
                        let byte = word.to_le_bytes()[slot];
                        if byte == 0 {
                            0u32
                        } else {
                            let top = byte.ilog2();
                            ((127 + top) << 23) | ((u32::from(byte) << (23 - top)) & 0x7f_ffff)
                        }
                    } else if dst == 255 {
                        word
                    } else {
                        0xabad_1dea
                    };
                    expected.push(out ^ 0x1357_9bdf);
                }
                cases.push(Case {
                    form: name,
                    family: "vop3 unary conversion",
                    label: format!("{name}/slot{slot}/dst{dst}/exec{exec:#x}"),
                    code: bytes,
                    input: input.clone(),
                    expected,
                });
            }
        }
    }
    cases
}

#[test]
fn exhaustive_vop3_ubyte_v255_matches_on_cpu() {
    let cases = exhaustive_ubyte_cases();
    assert_eq!(cases.len(), 16);
    assert_eq!(
        cases.iter().map(|case| case.input.len()).sum::<usize>(),
        4096
    );
    for case in &cases {
        let xenora = xenora_ref::execute(&case.code, &case.input).unwrap();
        assert_eq!(xenora, case.expected, "{} xenora_ref", case.label);
        let independent = independent_ref::execute(&case.code, &case.input).unwrap();
        assert_eq!(independent, case.expected, "{} independent_ref", case.label);
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn exhaustive_vop3_ubyte_v255_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = exhaustive_ubyte_cases();
    assert_eq!(cases.len(), 16);
    assert_eq!(
        cases.iter().map(|case| case.input.len()).sum::<usize>(),
        4096
    );
    let (failures, programs) = harness::check_metal(&cases);
    // harness deduplicates equivalent MSL and compares every case (12 dispatches from 16 cases)
    failures.assert_none("native Metal disagrees with exact byte conversion");
    eprintln!(
        "exhaustive VOP3 byte conversions: {} cases in {programs} Metal programs",
        cases.len()
    );
}
