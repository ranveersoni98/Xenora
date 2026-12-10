// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A encodings of the signed and unsigned 64-bit VOPC integer
//! compares. AMD RDNA 2 ISA guide §§3.6.3, 3.9, 12.9, 12.9.1 and 13.3.4.
//! Each source is a low/high VGPR pair; the scalar lane-mask destination is
//! fully rewritten as EXEC[n] & test[n]. These expectations are derived from
//! the guide, not from the production decoder or generated ISA tables.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 12] = [
    (161, "v_cmp_lt_i64"),
    (162, "v_cmp_eq_i64"),
    (163, "v_cmp_le_i64"),
    (164, "v_cmp_gt_i64"),
    (165, "v_cmp_ne_i64"),
    (166, "v_cmp_ge_i64"),
    (225, "v_cmp_lt_u64"),
    (226, "v_cmp_eq_u64"),
    (227, "v_cmp_le_u64"),
    (228, "v_cmp_gt_u64"),
    (229, "v_cmp_ne_u64"),
    (230, "v_cmp_ge_u64"),
];
const LOWS: [u32; 12] = [
    0,
    1,
    2,
    u32::MAX,
    u32::MAX - 1,
    0x8000_0000,
    0x7fff_ffff,
    0xffff_0000,
    0x0000_ffff,
    0x5555_5555,
    0xaaaa_aaaa,
    0,
];
const HIGHS: [u32; 2] = [0, 0x8000_0000];
const BOUNDS: [u64; 4] = [0, 1, u64::MAX, 0x8000_0000_0000_0000];
const EXEC_MASKS: [u32; 3] = [u32::MAX, 0xaaaa_aaab, 0];
// Restored coverage for issues #1889 (signed) and #1893 (unsigned): 7-lane,
// 32-lane, sparse high/low EXEC bits, and high-dword/bound combinations that
// were lost during consolidation.
const RESTORED_LOWS: [u32; 8] = [
    0,
    1,
    0x7fff_ffff,
    0x8000_0000,
    u32::MAX,
    0xffff_fffe,
    0x0000_0005,
    0x5a5a_a5a5,
];
const RESTORED_BOUNDS: [u64; 6] = [
    0,
    1,
    0x7fff_ffff_ffff_ffff,
    0x8000_0000_0000_0000,
    u64::MAX,
    0xffff_ffff_0000_0000,
];
const RESTORED_MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];
const RESTORED_SHAPES: [(usize, u32, u32); 5] = [
    (7, 106, 0),
    (32, 106, 0x8000_0000),
    (45, 106, u32::MAX),
    (45, 0, 1),
    (45, 105, 0x7fff_ffff),
];
const VCC_LO: u32 = 106;
const EXEC_LO: u32 = 126;
const STALE_VCC: u32 = 0xa5a5_5a5a;

fn input() -> Vec<u32> {
    LOWS.into_iter().cycle().take(45).collect()
}

fn passes(op: u32, a: u64, b: u64) -> bool {
    let relation = op & 7;
    if op < 200 {
        let (a, b) = (a as i64, b as i64);
        match relation {
            1 => a < b,
            2 => a == b,
            3 => a <= b,
            4 => a > b,
            5 => a != b,
            6 => a >= b,
            _ => unreachable!(),
        }
    } else {
        match relation {
            1 => a < b,
            2 => a == b,
            3 => a <= b,
            4 => a > b,
            5 => a != b,
            6 => a >= b,
            _ => unreachable!(),
        }
    }
}

fn mask_for(op: u32, exec: u32, wave: &[u32], operands: impl Fn(usize) -> (u64, u64)) -> u32 {
    wave.iter().enumerate().fold(0, |mask, (lane, _)| {
        let (a, b) = operands(lane);
        mask | (exec & (u32::from(passes(op, a, b)) << lane))
    })
}

fn vgpr(register: u32) -> u32 {
    256 + register
}

fn vop3(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [
        0xd400_0000 | op << 16 | dst,
        vgpr(src0) | vgpr(src1) << 9 | 128 << 18,
    ]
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

fn store(mut code: Vec<u32>) -> Vec<u8> {
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

fn normal_program(op: u32, high: u32, bound: u64, reverse: bool, exec: u32, dst: u32) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(lane_pair(high));
    code.extend(vmov64(6, bound));
    code.extend(smov(VCC_LO, STALE_VCC));
    code.extend(smov(EXEC_LO, exec));
    let (src0, src1) = if reverse { (6, 4) } else { (4, 6) };
    code.extend(vop3(op, dst, src0, src1));
    code.extend([0xbefe_03c1, 0x7e04_0200 | dst]);
    store(code)
}

fn custom_program(setup: Vec<u32>, compare: [u32; 2], dst: u32) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(setup);
    code.extend(compare);
    code.push(0x7e04_0200 | dst);
    store(code)
}

fn normal_cases() -> Vec<Case> {
    let input = input();
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for high in HIGHS {
            for bound in BOUNDS {
                for reverse in [false, true] {
                    for exec in EXEC_MASKS {
                        for dst in [106, 0, 105] {
                            let expected = input
                                .chunks(32)
                                .flat_map(|wave| {
                                    let pair = |lane| u64::from(wave[lane]) | u64::from(high) << 32;
                                    let mask = mask_for(op, exec, wave, |lane| {
                                        if reverse {
                                            (bound, pair(lane))
                                        } else {
                                            (pair(lane), bound)
                                        }
                                    });
                                    std::iter::repeat_n(mask, wave.len())
                                })
                                .collect();
                            cases.push(Case {
                                form: name,
                                family: if dst == 106 { "vcc_lo" } else { "sgpr" },
                                label: format!(
                                    "{name} s{dst}, high={high:#x}, bound={bound:#x}, reverse={reverse}, EXEC={exec:#x}"
                                ),
                                code: normal_program(op, high, bound, reverse, exec, dst),
                                input: input.clone(),
                                expected,
                            });
                        }
                    }
                }
            }
        }
    }
    cases
}

fn structural_cases() -> Vec<Case> {
    let input = input();
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        // The same pair twice and overlapping pairs v[4:5]/v[5:6].
        let mut setup = lane_pair(0x8000_0000);
        setup.extend(vmov(6, 0xffff_ffff));
        let lane_a = |_lane: usize, x: u32| u64::from(x) | 0x8000_0000_u64 << 32;
        // v[5:6] is (low = v5 = 0x80000000, high = v6 = 0xffffffff).
        let overlapping = 0xffff_ffff_8000_0000_u64;
        for (src0, src1, label, swap) in [
            (4, 4, "same pair", 0),
            (4, 5, "overlapping pair", 1),
            (5, 4, "reversed overlapping pair", 2),
        ] {
            let expected = input
                .chunks(32)
                .flat_map(|wave| {
                    let mask = mask_for(op, u32::MAX, wave, |lane| {
                        let a = lane_a(lane, wave[lane]);
                        match swap {
                            0 => (a, a),
                            1 => (a, overlapping),
                            _ => (overlapping, a),
                        }
                    });
                    std::iter::repeat_n(mask, wave.len())
                })
                .collect();
            cases.push(Case {
                form: name,
                family: "vcc_lo",
                label: format!("{name} {label}"),
                code: custom_program(setup.clone(), vop3(op, 106, src0, src1), 106),
                input: input.clone(),
                expected,
            });
        }
        // v[254:255] is the highest valid pair base.
        let top = 0x0000_0001_8000_0000_u64;
        let mut setup = lane_pair(1);
        setup.extend(vmov64(254, top));
        for reverse in [false, true] {
            let (src0, src1) = if reverse { (254, 4) } else { (4, 254) };
            let expected = input
                .chunks(32)
                .flat_map(|wave| {
                    let mask = mask_for(op, u32::MAX, wave, |lane| {
                        let pair = u64::from(wave[lane]) | 1_u64 << 32;
                        if reverse { (top, pair) } else { (pair, top) }
                    });
                    std::iter::repeat_n(mask, wave.len())
                })
                .collect();
            cases.push(Case {
                form: name,
                family: "vcc_lo",
                label: format!("{name} v[254:255], reverse={reverse}"),
                code: custom_program(setup.clone(), vop3(op, 106, src0, src1), 106),
                input: input.clone(),
                expected,
            });
        }
    }
    cases
}

fn restored_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for bound in RESTORED_BOUNDS {
            for reverse in [false, true] {
                for exec in RESTORED_MASKS {
                    for (lanes, dst, high) in RESTORED_SHAPES {
                        let input = RESTORED_LOWS
                            .into_iter()
                            .cycle()
                            .take(lanes)
                            .collect::<Vec<u32>>();
                        let expected = input
                            .chunks(32)
                            .flat_map(|wave| {
                                let pair =
                                    |lane: usize| u64::from(wave[lane]) | u64::from(high) << 32;
                                let mask = mask_for(op, exec, wave, |lane| {
                                    if reverse {
                                        (bound, pair(lane))
                                    } else {
                                        (pair(lane), bound)
                                    }
                                });
                                std::iter::repeat_n(mask, wave.len())
                            })
                            .collect();
                        cases.push(Case {
                            form: name,
                            family: if dst == 106 { "vcc_lo" } else { "sgpr" },
                            label: format!(
                                "{name} s{dst}, bound={bound:#x}, high={high:#x}, reverse={reverse}, EXEC={exec:#x}, {lanes} lanes"
                            ),
                            code: normal_program(op, high, bound, reverse, exec, dst),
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

fn cases() -> Vec<Case> {
    normal_cases()
        .into_iter()
        .chain(structural_cases())
        .chain(restored_cases())
        .collect()
}

#[test]
fn vop3_compare64_matches_the_guide() {
    let cases = cases();
    let normal = 12 * 2 * 4 * 2 * 3 * 3;
    let structural = 12 * 5;
    let restored = 12 * 6 * 2 * 4 * 5;
    assert_eq!(cases.len(), normal + structural + restored);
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
    eprintln!("vop3_compare64: {} cases per CPU interpreter", cases.len());
}

#[test]
fn vop3_compare64_rejects_excluded_operands_and_modifiers() {
    let mut count = 0;
    for (op, name) in FORMS {
        let setup = {
            let mut setup = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
            setup.extend(lane_pair(0));
            setup.extend(vmov64(6, 0));
            setup
        };
        let offset = setup.len() * 4;
        let [head, tail] = vop3(op, 106, 4, 6);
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
        for bit in 8..16 {
            check(&[head | 1 << bit, tail]);
        }
        for bit in 27..32 {
            check(&[head, tail | 1 << bit]);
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
        // A pair base of v255 has no v256 high half.
        check(&[head, (tail & !511) | 511]);
        check(&[head, (tail & !(511 << 9)) | 511 << 9]);
        check(&[head]);
    }
    assert_eq!(count, 12 * (13 + 512 + 510 + 149 + 2 + 1));
    eprintln!("vop3_compare64: {count} rejections per CPU interpreter/compiler");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_compare64_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_compare64: {} Metal cases in {programs} programs",
        cases.len()
    );
}
