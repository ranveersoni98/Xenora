// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A encodings of five unary integer bit-manipulation forms.
//! AMD RDNA 2 ISA guide sections 12.8, 12.12 and 13.3.4. The arithmetic
//! expectations below are transcribed from the guide's VOP1 pseudocode; the
//! encoding checks use the public VOP3 field layout. This file does not use
//! the production decoder or production ISA tables to derive expected values.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 5] = [
    (439, "v_not_b32"),
    (440, "v_bfrev_b32"),
    (441, "v_ffbh_u32"),
    (442, "v_ffbl_b32"),
    (443, "v_ffbh_i32"),
];
const VALUES: [u32; 18] = [
    0,
    1,
    2,
    0x007f_ffff,
    0x0080_0000,
    0x0080_0001,
    0x00ff_ffff,
    0x0100_0000,
    0x1234_5678,
    0x5555_5555,
    0x7fff_ffff,
    0x8000_0000,
    0x8000_0001,
    0xaaaa_aaaa,
    0xff00_0001,
    0xff80_0000,
    0xffff_fffe,
    u32::MAX,
];
const MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];

fn bit(s: u32, i: u32) -> u32 {
    (s >> i) & 1
}

/// Result D for source S0, transcribed from guide 12.8.
fn expected(op: u32, s: u32) -> u32 {
    match op {
        // D.u = ~S0.u.
        439 => !s,
        // D.u[31:0] = S0.u[0:31].
        440 => {
            let mut d = 0;
            for i in 0..32 {
                d |= bit(s, i) << (31 - i);
            }
            d
        }
        // Count zeros before the first one from the MSB; -1 when there is none.
        441 => {
            for i in 0..32 {
                if bit(s, 31 - i) == 1 {
                    return i;
                }
            }
            u32::MAX
        }
        // Position of the first one from the LSB; -1 when there is none.
        442 => {
            for i in 0..32 {
                if bit(s, i) == 1 {
                    return i;
                }
            }
            u32::MAX
        }
        // Count sign bits before the first sign change from the MSB; -1 when
        // all 32 bits are equal.
        _ => {
            for i in 1..32 {
                if bit(s, 31 - i) != bit(s, 31) {
                    return i;
                }
            }
            u32::MAX
        }
    }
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
                            family: "vop3 unary integer",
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
fn vop3_unary_integer_matches_the_guide() {
    let cases = cases();
    assert_eq!(cases.len(), 5 * 18 * 5 * 4 * 3);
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
        "vop3_unary_integer: {} cases per CPU interpreter",
        cases.len()
    );
}

#[test]
fn vop3_unary_integer_rejects_excluded_operands_and_modifiers() {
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
    assert_eq!(count, 5 * (13 + 256 + 2 * 510 + 1));
    eprintln!("vop3_unary_integer: {count} rejections per interpreter/compiler");
}

#[test]
fn compiler_matches_the_vop3_unary_integer_operand_domain() {
    for case in &cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_unary_integer_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_unary_integer: {} Metal cases in {programs} programs",
        cases.len()
    );
}
