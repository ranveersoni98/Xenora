// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3/VOP3SDST explicit-mask select and carry oracle from AMD RDNA 2
//! ISA guide sections 3.3, 3.9, 12.7 and 13.3.4. Expectations are derived
//! from the guide, not from the production decoder.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 4] = [
    (257, "v_cndmask_b32"),
    (296, "v_add_co_ci_u32"),
    (297, "v_sub_co_ci_u32"),
    (298, "v_subrev_co_ci_u32"),
];
const EXEC_PATTERNS: [u32; 3] = [u32::MAX, 0xaaaa_aaab, 0];
const BOUNDS: [u32; 4] = [0, 1, u32::MAX, 0x8000_0000];
const INITIAL_DST: u32 = 0x1234_5678;
const SCALAR_VCC: u32 = 0x8000_0005;
const VCC_LO: u32 = 106;
const EXEC_LO: u32 = 126;

fn input() -> Vec<u32> {
    [
        0,
        1,
        2,
        u32::MAX,
        u32::MAX - 1,
        0x8000_0000,
        0x7fff_ffff,
        31,
        0xffff_ffff,
        0x5555_5555,
        0xaaaa_aaaa,
        0,
    ]
    .into_iter()
    .cycle()
    .take(45)
    .collect()
}

fn vop3(op: u32, dst: u32) -> [u32; 2] {
    let first = if op == 257 {
        0xd400_0000 | op << 16 | dst
    } else {
        0xd400_0000 | op << 16 | VCC_LO << 8 | dst
    };
    [first, 511 | 257 << 9 | VCC_LO << 18]
}

fn vmov_literal(reg: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | reg << 17, value]
}

fn smov(dst: u32, value: u32) -> [u32; 2] {
    [0xbe80_03ff | dst << 16, value]
}

fn store(mut code: Vec<u32>, output: u32) -> Vec<u8> {
    code.extend([
        0xe070_2000,
        0x8001_0000 | output << 8,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    words(&code)
}

/// Guide 12.7 exact arithmetic. SUBREV reverses the numeric operands but not
/// the incoming borrow bit. The low word wraps modulo 2^32.
fn expected(op: u32, a: u32, b: u32, bit: u32) -> (u32, bool) {
    let (a, b, bit) = (i128::from(a), i128::from(b), i128::from(bit));
    let exact = match op {
        257 => return (if bit == 0 { a } else { b } as u32, false),
        296 => a + b + bit,
        297 => a - b - bit,
        298 => b - a - bit,
        _ => unreachable!(),
    };
    let modulus = 1_i128 << 32;
    (
        exact.rem_euclid(modulus) as u32,
        !(0..modulus).contains(&exact),
    )
}

fn program(
    op: u32,
    bound: u32,
    exec: u32,
    compare_mask: bool,
    output: u32,
    overlap: u32,
) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(vmov_literal(255, bound));
    code.extend(vmov_literal(4, INITIAL_DST));
    if compare_mask {
        // v_cmp_eq_u32_e32 vcc_lo, 0, v1: a lane-derived input mask.
        code.push(0x7d84_0280);
    } else {
        code.extend(smov(VCC_LO, SCALAR_VCC));
    }
    if overlap == 1 {
        code.extend(vmov_literal(1, INITIAL_DST));
    }
    code.extend(smov(EXEC_LO, exec));
    let dst = match overlap {
        1 => 1,
        2 => 255,
        _ => 4,
    };
    code.extend(vop3(op, dst));
    code.push(0xbefe_03c1); // restore full EXEC before further vector writes
    if output == 5 {
        code.push(0x7e0a_026a); // v5 = vcc_lo
    }
    store(code, output)
}

fn wave_expectations(
    input: &[u32],
    op: u32,
    bound: u32,
    exec: u32,
    compare_mask: bool,
    overlap: u32,
) -> (Vec<u32>, Vec<u32>) {
    let mut values = Vec::new();
    let mut masks = Vec::new();
    for wave in input.chunks(32) {
        let incoming = if compare_mask {
            wave.iter()
                .enumerate()
                .fold(0, |mask, (lane, &x)| mask | (u32::from(x == 0) << lane))
        } else {
            SCALAR_VCC
        };
        let mut outgoing = if op == 257 { incoming } else { 0 };
        for (lane, &x) in wave.iter().enumerate() {
            if exec & (1 << lane) == 0 {
                values.push(if overlap == 2 { bound } else { INITIAL_DST });
            } else {
                let bit = (incoming >> lane) & 1;
                // For overlap=1 the destination is also the input register v1,
                // so the source is the initialized value rather than the loaded x.
                let b = if overlap == 1 { INITIAL_DST } else { x };
                let (value, flag) = expected(op, bound, b, bit);
                values.push(value);
                outgoing |= u32::from(flag) << lane;
            }
        }
        masks.extend(std::iter::repeat_n(outgoing, wave.len()));
    }
    (values, masks)
}

fn carry_chain_case(input: &[u32]) -> Case {
    let exec = 0xaaaa_aaab;
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    code.extend(vmov_literal(255, u32::MAX));
    code.extend(vmov_literal(4, INITIAL_DST));
    code.extend(vmov_literal(5, INITIAL_DST));
    code.extend(smov(VCC_LO, 0));
    code.extend(smov(EXEC_LO, exec));
    // AMD guide §12.7: the low add writes carry-out to VCC.
    code.extend(vop3(296, 4));
    code.extend(vmov_literal(255, 0));
    code.extend(vmov_literal(1, 0));
    code.extend(vop3(296, 5)); // high word = 0 + 0 + carry-in
    code.push(0xbefe_03c1); // full EXEC for the store

    let expected = input
        .iter()
        .enumerate()
        .map(|(lane, &low)| {
            if exec & (1 << (lane % 32)) == 0 {
                INITIAL_DST
            } else {
                u32::from(low != 0) // u32::MAX + low overflows exactly when low is nonzero
            }
        })
        .collect();
    Case {
        form: "v_add_co_ci_u32",
        family: "vop3sdst carry chain",
        label: "carry from low to high word under partial EXEC".into(),
        code: store(code, 5),
        input: input.to_vec(),
        expected,
    }
}

fn cases() -> Vec<Case> {
    let input = input();
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for exec in EXEC_PATTERNS {
            for bound in BOUNDS {
                for compare_mask in [false, true] {
                    for overlap in [0, 1, 2] {
                        let (values, masks) =
                            wave_expectations(&input, op, bound, exec, compare_mask, overlap);
                        let data_output = match overlap {
                            1 => 1,
                            2 => 255,
                            _ => 4,
                        };
                        for (output, expected, kind) in
                            [(data_output, values.clone(), "data"), (5, masks, "vcc")]
                        {
                            cases.push(Case {
                                form: name,
                                family: if op == 257 { "vop3 select" } else { "vop3sdst carry" },
                                label: format!(
                                    "{name} bound={bound:#x}, EXEC={exec:#x}, compare={compare_mask}, overlap={overlap}, {kind}"
                                ),
                                code: program(op, bound, exec, compare_mask, output, overlap),
                                input: input.clone(),
                                expected,
                            });
                        }
                    }
                }
            }
        }
    }
    cases.push(carry_chain_case(&input));
    cases
}

#[test]
fn vop3_carry_matches_the_guide_on_both_interpreters() {
    let cases = cases();
    assert_eq!(cases.len(), 4 * 3 * 4 * 2 * 3 * 2 + 1);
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
    eprintln!("vop3_carry: {} cases per CPU interpreter", cases.len());
}

#[test]
fn vop3_carry_rejects_excluded_operands_and_modifiers() {
    let mut count = 0;
    for (op, name) in FORMS {
        let setup = [0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
        let offset = setup.len() * 4;
        let [head, tail] = vop3(op, 4);
        let mut check = |words_: &[u32]| {
            let mut code = setup.to_vec();
            code.extend(words_);
            let code = words(&code);
            let input = [1, 2];
            assert_eq!(
                xenora_ref::execute(&code, &input).unwrap_err().offset,
                offset,
                "{name}: {words_:08x?}"
            );
            assert!(
                independent_ref::execute(&code, &input)
                    .unwrap_err()
                    .starts_with(&format!("{offset:#x}:")),
                "{name}: {words_:08x?}"
            );
            let at = match compile(Architecture::Gfx1030, &code) {
                Err(CompileError::Decode(error)) => error.offset,
                other => panic!("compiler did not reject {name}: {other:?}"),
            };
            assert_eq!(at, offset, "compiler rejected {name} elsewhere");
            count += 1;
        };
        // CLAMP/OP_SEL/ABS or, for VOP3SDST, CLAMP in the first word.
        if op == 257 {
            for bit in 8..16 {
                check(&[head | 1 << bit, tail]);
            }
        } else {
            check(&[head | 1 << 15, tail]);
        }
        // OMOD and NEG in the second word.
        for bit in 27..32 {
            check(&[head, tail | 1 << bit]);
        }
        // Numeric sources are VGPRs only.
        for selector in [0, 105, 106, 128, 192, 208, 255] {
            check(&[head, (tail & !511) | selector]);
            check(&[head, (tail & !(511 << 9)) | selector << 9]);
        }
        // SRC2 must be exactly vcc_lo.
        for selector in [0, 105, 128, 255, 256, 511] {
            check(&[head, (tail & !(511 << 18)) | selector << 18]);
        }
        if op != 257 {
            // Carry-out SDST must be exactly vcc_lo.
            for sdst in [0, 105, 107, 126] {
                check(&[(head & !(0x7f << 8)) | sdst << 8, tail]);
            }
        }
        // A truncated VOP3 pair is not a shorter encoding.
        check(&[head]);
    }
    assert_eq!(count, 34 + 3 * 31);
    eprintln!("vop3_carry: {count} rejections per CPU interpreter/compiler");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn vop3_carry_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_carry: {} Metal cases in {programs} programs",
        cases.len()
    );
}
