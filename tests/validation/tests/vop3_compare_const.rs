// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A constant compare encodings. AMD RDNA 2 ISA guide §§3.6.3,
//! 3.9, 12.9, 12.9.1 and 13.3.4. F writes zero and T/TRU writes one for every
//! existing lane enabled by EXEC; the scalar lane-mask destination is still
//! fully rewritten. Source readiness is validated when execution is nonempty
//! even though the data cannot affect the result. These expectations are
//! derived from the guide, not from the production decoder or generated ISA
//! tables.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const F32_FORMS: [(u32, &str); 2] = [(0, "v_cmp_f_f32"), (15, "v_cmp_tru_f32")];
const WIDE_FORMS: [(u32, &str); 4] = [
    (160, "v_cmp_f_i64"),
    (167, "v_cmp_t_i64"),
    (224, "v_cmp_f_u64"),
    (231, "v_cmp_t_u64"),
];
const LOWS: [u32; 12] = [
    0,
    1,
    2,
    u32::MAX,
    0x7f80_0000,
    0xff80_0000,
    0x7fc0_0001,
    0x8000_0000,
    0xffff_0000,
    0x5555_5555,
    0xaaaa_aaaa,
    0,
];
const HIGHS: [u32; 2] = [0, 0x8000_0000];
const WIDE_BOUNDS: [u64; 4] = [0, 1, u64::MAX, 0x8000_0000_0000_0000];
const FLOAT_BOUNDS: [u32; 4] = [0, 0x3f80_0000, 0x7fc0_0001, 0x8000_0000];
const EXEC_MASKS: [u32; 3] = [u32::MAX, 0xaaaa_aaab, 0];
const VCC_LO: u32 = 106;
const EXEC_LO: u32 = 126;
const STALE_VCC: u32 = 0xa5a5_5a5a;

fn input() -> Vec<u32> {
    LOWS.into_iter().cycle().take(45).collect()
}

fn constant_mask(op: u32, exec: u32, lanes: usize) -> u32 {
    if op & 7 == 0 {
        0
    } else {
        let present = if lanes == 32 {
            u32::MAX
        } else {
            (1_u32 << lanes) - 1
        };
        exec & present
    }
}

fn expected_constant(op: u32, exec: u32, input: &[u32]) -> Vec<u32> {
    input
        .chunks(32)
        .flat_map(|wave| {
            let mask = constant_mask(op, exec, wave.len());
            std::iter::repeat_n(mask, wave.len())
        })
        .collect()
}

fn vgpr(register: u32) -> u32 {
    256 + register
}

fn vmov(register: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | register << 17, value]
}

fn vcopy(dst: u32, src: u32) -> u32 {
    0x7e00_0200 | dst << 17 | vgpr(src)
}

fn smov(dst: u32, value: u32) -> [u32; 2] {
    [0xbe80_03ff | dst << 16, value]
}

fn vmov64(register: u32, value: u64) -> Vec<u32> {
    let mut code = vmov(register, value as u32).to_vec();
    code.extend(vmov(register + 1, (value >> 32) as u32));
    code
}

fn lane_pair(high: u32) -> Vec<u32> {
    let mut code = vec![vcopy(4, 1)];
    code.extend(vmov(5, high));
    code
}

fn vop3_f32(op: u32, dst: u32, reverse: bool, abs: u8, neg: u8) -> [u32; 2] {
    let (src0, src1) = if reverse {
        (vgpr(3), vgpr(1))
    } else {
        (vgpr(1), vgpr(3))
    };
    [
        0xd400_0000 | op << 16 | dst | u32::from(abs) << 8,
        src0 | src1 << 9 | 128 << 18 | u32::from(neg) << 29,
    ]
}

fn vop3_pair(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [
        0xd400_0000 | op << 16 | dst,
        vgpr(src0) | vgpr(src1) << 9 | 128 << 18,
    ]
}

fn store(mut code: Vec<u32>) -> Vec<u8> {
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

fn f32_program(
    op: u32,
    bound: u32,
    reverse: bool,
    exec: u32,
    dst: u32,
    abs: u8,
    neg: u8,
) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(vmov(3, bound));
    code.extend(smov(VCC_LO, STALE_VCC));
    code.extend(smov(EXEC_LO, exec));
    code.extend(vop3_f32(op, dst, reverse, abs, neg));
    code.extend([0xbefe_03c1, 0x7e04_0200 | dst]);
    store(code)
}

fn wide_program(op: u32, high: u32, bound: u64, reverse: bool, exec: u32, dst: u32) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(lane_pair(high));
    code.extend(vmov64(6, bound));
    code.extend(smov(VCC_LO, STALE_VCC));
    code.extend(smov(EXEC_LO, exec));
    let (src0, src1) = if reverse { (6, 4) } else { (4, 6) };
    code.extend(vop3_pair(op, dst, src0, src1));
    code.extend([0xbefe_03c1, 0x7e04_0200 | dst]);
    store(code)
}

fn positive_cases() -> Vec<Case> {
    let input = input();
    let mut cases = Vec::new();
    for (op, name) in F32_FORMS {
        for bound in FLOAT_BOUNDS {
            for reverse in [false, true] {
                for exec in EXEC_MASKS {
                    for dst in [106, 0, 105] {
                        // Include the documented float input modifiers. They
                        // cannot change a constant relation, but the encodings
                        // are part of the same binary32 compare subset.
                        let (abs, neg) = if reverse { (1, 2) } else { (0, 0) };
                        cases.push(Case {
                            form: name,
                            family: if dst == 106 { "vcc_lo" } else { "sgpr" },
                            label: format!(
                                "{name} s{dst}, bound={bound:#x}, reverse={reverse}, EXEC={exec:#x}"
                            ),
                            code: f32_program(op, bound, reverse, exec, dst, abs, neg),
                            input: input.clone(),
                            expected: expected_constant(op, exec, &input),
                        });
                    }
                }
            }
        }
    }
    for (op, name) in WIDE_FORMS {
        for high in HIGHS {
            for bound in WIDE_BOUNDS {
                for reverse in [false, true] {
                    for exec in EXEC_MASKS {
                        for dst in [106, 0, 105] {
                            cases.push(Case {
                                form: name,
                                family: if dst == 106 { "vcc_lo" } else { "sgpr" },
                                label: format!(
                                    "{name} s{dst}, high={high:#x}, bound={bound:#x}, reverse={reverse}, EXEC={exec:#x}"
                                ),
                                code: wide_program(op, high, bound, reverse, exec, dst),
                                input: input.clone(),
                                expected: expected_constant(op, exec, &input),
                            });
                        }
                    }
                }
            }
        }
    }
    // The highest valid pair base is accepted even though its high half is v255.
    for (op, name) in WIDE_FORMS {
        let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
        code.extend(lane_pair(1));
        code.extend(vmov64(254, u64::MAX));
        code.extend(vop3_pair(op, 106, 4, 254));
        code.push(0x7e04_026a);
        cases.push(Case {
            form: name,
            family: "vcc_lo",
            label: format!("{name} v[254:255] boundary"),
            code: store(code),
            input: input.clone(),
            expected: expected_constant(op, u32::MAX, &input),
        });
    }
    cases
}

#[test]
fn vop3_constant_compares_match_the_guide() {
    let cases = positive_cases();
    assert_eq!(cases.len(), 2 * 4 * 2 * 3 * 3 + 4 * 2 * 4 * 2 * 3 * 3 + 4);
    for case in &cases {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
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
        "vop3_compare_const: {} cases per CPU interpreter",
        cases.len()
    );
}

#[test]
fn constant_compares_validate_sources_only_under_nonempty_exec() {
    for (op, name, wide) in [
        (0, "v_cmp_f_f32", false),
        (15, "v_cmp_tru_f32", false),
        (160, "v_cmp_f_i64", true),
        (231, "v_cmp_t_u64", true),
    ] {
        for exec in [u32::MAX, 0] {
            let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
            if wide {
                code.extend(vmov64(6, 0));
            } else {
                code.extend(vmov(3, 0));
            }
            code.extend(smov(EXEC_LO, exec));
            let offset = code.len() * 4;
            if wide {
                code.extend(vop3_pair(op, 106, 9, 6));
            } else {
                code.extend(vop3_f32(op, 106, false, 0, 0));
                // Replace the initialized v1 source with uninitialized v9.
                let at = code.len() - 1;
                code[at] = (code[at] & !511) | vgpr(9);
            }
            code.extend([0xbefe_03c1, 0x7e04_026a]);
            let code = store(code);
            let input = [1, 2];
            if exec == 0 {
                assert_eq!(
                    xenora_ref::execute(&code, &input).unwrap(),
                    [0, 0],
                    "{name}"
                );
                assert_eq!(
                    independent_ref::execute(&code, &input).unwrap(),
                    [0, 0],
                    "{name}"
                );
                compile(Architecture::Gfx1030, &code).unwrap();
            } else {
                let error = xenora_ref::execute(&code, &input).expect_err(name);
                assert_eq!(error.offset, offset, "{name}: {error:?}");
                let error = independent_ref::execute(&code, &input).expect_err(name);
                assert!(
                    error.starts_with(&format!("{offset:#x}:")),
                    "{name}: {error}"
                );
                assert!(compile(Architecture::Gfx1030, &code).is_err(), "{name}");
            }
        }
    }
}

#[test]
fn vop3_constant_compares_reject_excluded_operands_and_modifiers() {
    let mut count = 0;
    for (op, name, wide) in [
        (0, "v_cmp_f_f32", false),
        (15, "v_cmp_tru_f32", false),
        (160, "v_cmp_f_i64", true),
        (167, "v_cmp_t_i64", true),
        (224, "v_cmp_f_u64", true),
        (231, "v_cmp_t_u64", true),
    ] {
        let setup = {
            let mut setup = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
            if wide {
                setup.extend(lane_pair(0));
                setup.extend(vmov64(6, 0));
            } else {
                setup.extend(vmov(3, 0));
            }
            setup
        };
        let offset = setup.len() * 4;
        let [head, tail] = if wide {
            vop3_pair(op, 106, 4, 6)
        } else {
            vop3_f32(op, 106, false, 0, 0)
        };
        let mut check = |alu: &[u32]| {
            let mut code = setup.clone();
            code.extend(alu);
            if alu.len() != 1 {
                code.push(0x7e04_026a);
            }
            let code = store(code);
            let input = [1, 2];
            let err = xenora_ref::execute(&code, &input).expect_err(name);
            assert_eq!(err.offset, offset, "{name}: {alu:08x?} {err:?}");
            let err = independent_ref::execute(&code, &input).expect_err(name);
            assert!(
                err.starts_with(&format!("{offset:#x}:")),
                "{name}: {alu:08x?} {err}"
            );
            let at = match compile(Architecture::Gfx1030, &code) {
                Err(CompileError::Decode(error)) => error.offset,
                other => panic!("compiler did not reject {name}: {other:?}"),
            };
            assert_eq!(at, offset, "compiler rejected {name} elsewhere");
            count += 1;
        };
        if wide {
            for bit in 8..16 {
                check(&[head | 1 << bit, tail]);
            }
            for bit in 27..32 {
                check(&[head, tail | 1 << bit]);
            }
        } else {
            // ABS/NEG on the two real inputs are documented for binary32;
            // the unused input, OP_SEL, CLAMP, OMOD and NEG2 stay rejected.
            for bit in 10..16 {
                check(&[head | 1 << bit, tail]);
            }
            for bit in [27, 28, 31] {
                check(&[head, tail | 1 << bit]);
            }
        }
        for selector in 0..256 {
            check(&[head, (tail & !511) | selector]);
            check(&[head, (tail & !(511 << 9)) | selector << 9]);
        }
        for selector in (0..512).filter(|&selector| selector != 128 && selector != 0) {
            check(&[head, (tail & !(511 << 18)) | selector << 18]);
        }
        for dst in 107..=255 {
            check(&[(head & !255) | dst, tail]);
        }
        if wide {
            check(&[head, (tail & !511) | 511]);
            check(&[head, (tail & !(511 << 9)) | 511 << 9]);
        }
        check(&[head]);
    }
    assert_eq!(
        count,
        2 * (9 + 512 + 510 + 149 + 1) + 4 * (13 + 512 + 510 + 149 + 2 + 1)
    );
    eprintln!("vop3_compare_const: {count} rejections per CPU interpreter/compiler");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_constant_compares_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases: Vec<_> = positive_cases()
        .into_iter()
        .filter(|case| case.family == "vcc_lo")
        .collect();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_compare_const: {} Metal cases in {programs} programs",
        cases.len()
    );
}
