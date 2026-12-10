// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A encodings of the four unary binary32 rounding forms. AMD
//! RDNA 2 ISA guide sections 3.5, 6.4, 12.8, 12.12 and 13.3.4. The arithmetic
//! expectations below are transcribed from the guide's VOP1 pseudocode and the
//! pinned input-denormal mode; the encoding checks use the public VOP3 field
//! layout. This file does not use the production decoder or production ISA
//! tables to derive expected values.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 4] = [
    (417, "v_trunc_f32"),
    (418, "v_ceil_f32"),
    (419, "v_rndne_f32"),
    (420, "v_floor_f32"),
];
// Both zeros, subnormals at the input-mode boundary, values around every
// rounding tie, ordinary integers, extrema and infinities. NaNs are tested
// separately because the pinned registry contract refuses them.
const VALUES: [u32; 24] = [
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x8000_0001,
    0x007f_ffff,
    0x807f_ffff,
    0x0080_0000,
    0x8080_0000,
    0x3e80_0000,
    0xbe80_0000,
    0x3f00_0000,
    0xbf00_0000,
    0x3f00_0001,
    0xbf00_0001,
    0x3f40_0000,
    0xbf40_0000,
    0x3fc0_0000,
    0xbfc0_0000,
    0x4020_0000,
    0xc020_0000,
    0x4b00_0001,
    0x7f7f_ffff,
    0x7f80_0000,
    0xff80_0000,
];
const MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];

/// Result bits D.f for float source S0, transcribed from guide 12.8 pages
/// 140-141. Binary64 holds every binary32 input exactly, subnormals included
/// (MODE.FP_DENORM input denormals allowed, the pinned mode). The registry
/// refuses NaNs because the guide's NaN path depends on unpinned MODE bits.
fn expected(op: u32, bits: u32) -> u32 {
    let s = f64::from(f32::from_bits(bits));
    assert!(!s.is_nan(), "NaN inputs are outside the rounding contract");
    // V_FLOOR_F32: D = trunc(S0); if S0 < 0 and S0 != D then D += -1.
    let floor = |v: f64| {
        let d = v.trunc();
        if v < 0.0 && v != d { d - 1.0 } else { d }
    };
    let trunc = s.trunc();
    let result = match op {
        // D.f = trunc(S0.f).
        417 => trunc,
        // D.f = trunc(S0.f); if S0.f > 0 and S0.f != D then D += 1.
        418 if s > 0.0 && s != trunc => trunc + 1.0,
        418 => trunc,
        // D.f = roundTiesToEven(S0.f): a zero result keeps the sign of S0,
        // which the literal floor(S0 + 0.5) pseudocode does not express.
        419 if s.is_sign_negative() && s >= -0.5 => -0.0,
        // From 2^23 every binary32 value is already integral.
        419 if s.abs() >= 8_388_608.0 => s,
        // D = floor(S0 + 0.5); if floor(S0) is even and fract(S0) == 0.5,
        // subtract one to choose the even neighbor.
        419 => {
            let fract = s - floor(s);
            let d = floor(s + 0.5);
            if floor(s) % 2.0 == 0.0 && fract == 0.5 {
                d - 1.0
            } else {
                d
            }
        }
        // D.f = floor(S0.f).
        _ => floor(s),
    };
    (result as f32).to_bits()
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
                            family: "vop3 unary rounding",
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
fn vop3_unary_rounding_matches_the_guide() {
    // Guide-derived known answers: exact input denormals, signed zero, ties
    // to even and the non-flushing input mode.
    assert_eq!(expected(417, 0x007f_ffff), 0x0000_0000); // trunc(max subnormal)
    assert_eq!(expected(417, 0x807f_ffff), 0x8000_0000); // negative zero kept
    assert_eq!(expected(418, 0x0000_0001), 0x3f80_0000); // ceil(min subnormal)
    assert_eq!(expected(418, 0x8000_0001), 0x8000_0000); // ceil(-min subnormal)
    assert_eq!(expected(420, 0x0000_0001), 0x0000_0000); // floor(min subnormal)
    assert_eq!(expected(420, 0x8000_0001), 0xbf80_0000); // floor(-min subnormal)
    assert_eq!(expected(419, 0x3f00_0000), 0x0000_0000); // 0.5 ties to even 0
    assert_eq!(expected(419, 0xbf00_0000), 0x8000_0000); // -0.5 ties to -0
    assert_eq!(expected(419, 0x3f00_0001), 0x3f80_0000); // just above 0.5
    assert_eq!(expected(419, 0xbf40_0000), 0xbf80_0000); // -0.75 -> -1
    assert_eq!(expected(419, 0x3fc0_0000), 0x4000_0000); // 1.5 ties to 2
    assert_eq!(expected(419, 0xc020_0000), 0xc000_0000); // -2.5 ties to -2
    assert_eq!(expected(417, 0x7f80_0000), 0x7f80_0000); // infinity unchanged
    assert_eq!(expected(420, 0xff80_0000), 0xff80_0000); // -infinity unchanged

    let cases = cases();
    assert_eq!(cases.len(), 4 * 24 * 5 * 4 * 3);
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
        "vop3_unary_rounding: {} cases per CPU interpreter",
        cases.len()
    );
}

#[test]
fn vop3_unary_rounding_refuses_nan_inputs_at_execution() {
    // Four NaN shapes per form. The compiler accepts the encoding because the
    // refusal is data-dependent; both CPU interpreters stop at the ALU word.
    let nan_values = [0x7fc0_0000, 0xffc0_0000, 0x7f80_0001, 0xff80_0001];
    let mut count = 0;
    for (op, name) in FORMS {
        for nan in nan_values {
            let setup = setup(0, u32::MAX, false);
            let offset = setup.len() * 4;
            let mut code = setup.clone();
            code.extend(vop3(op, 2, 1));
            let code = finish(code, 2);
            let mut input = vec![0x3f80_0000; 5];
            input[3] = nan;
            let label = format!("{name} lane NaN {nan:#x}");
            let err = xenora_ref::execute(&code, &input).expect_err(&label);
            assert_eq!(err.offset, offset, "reference: {label}: {err:?}");
            let err = independent_ref::execute(&code, &input).expect_err(&label);
            assert!(
                err.starts_with(&format!("{offset:#x}:")),
                "independent: {label}: {err}"
            );
            compile(Architecture::Gfx1030, &code)
                .unwrap_or_else(|error| panic!("compiler rejected {label}: {error:?}"));
            count += 1;
        }
    }
    assert_eq!(count, 16);
    eprintln!("vop3_unary_rounding: {count} refused NaN inputs per interpreter");
}

#[test]
fn vop3_unary_rounding_rejects_excluded_operands_and_modifiers() {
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
    assert_eq!(count, 4 * (13 + 256 + 2 * 510 + 1));
    eprintln!("vop3_unary_rounding: {count} rejections per interpreter/compiler");
}

#[test]
fn compiler_matches_the_vop3_unary_rounding_operand_domain() {
    for case in &cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_unary_rounding_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_unary_rounding: {} Metal cases in {programs} programs",
        cases.len()
    );
}
