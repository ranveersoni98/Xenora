// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 full-width VOP3 multiplication. AMD RDNA 2 ISA guide §12.12,
//! pages 174–175. The expected product words are independent literal anchors.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 3] = [
    (361, "v_mul_lo_u32"),
    (362, "v_mul_hi_u32"),
    (364, "v_mul_hi_i32"),
];
const EXEC_MASKS: [u32; 3] = [u32::MAX, 0x8000_0001, 0];
const LANE_COUNT: usize = 35;
const OLD_DEST: u32 = 0xabad_1dea;
const PRODUCT_OFFSET: usize = 9 * 4;

// Dynamic runtime-input cases: §12.12 VOP3 full-width multiply, 32-bit lanes.
// 3 forms × 4 salts × 3 EXEC masks × 3 destinations = 108 cases, 7884 lanes.
const DYNAMIC_SALTS: [u32; 4] = [0, 0xffff_ffff, 0x8000_0000, 0x9e37_79b9];
const DYNAMIC_EXEC_MASKS: [u32; 3] = [u32::MAX, 0x8000_0001, 0xa5a5_a5a5];
const DYNAMIC_DSTS: [u32; 3] = [1, 255, 4];
const DYNAMIC_LANE_COUNT: usize = 73;
// 9 distinct edge inputs covering sign boundaries/count extremes and low-half
// carry-producing values, followed by 32 one-hot and 32 one-cold values.
const DYNAMIC_EDGES: [u32; 9] = [
    0x0000_0000,
    0x0000_0001,
    0xffff_ffff,
    0x8000_0000,
    0x7fff_ffff,
    0x8000_0001,
    0x0000_ffff,
    0xffff_0001,
    0x7fff_8000,
];
// Independently assembled v_xor_b32_e32 v255, v1, v255.
const DYNAMIC_XOR_V255_V1_V255: u32 = 0x3bff_ff01;
// Insert after the initial v255 literal and before v4/EXEC in program().
const DYNAMIC_XOR_OFFSET: usize = 20;

fn dynamic_input() -> Vec<u32> {
    let mut input = Vec::with_capacity(DYNAMIC_LANE_COUNT);
    input.extend_from_slice(&DYNAMIC_EDGES);
    for bit in 0..32u32 {
        input.push(1u32 << bit);
    }
    for bit in 0..32u32 {
        input.push(!(1u32 << bit));
    }
    debug_assert_eq!(input.len(), DYNAMIC_LANE_COUNT);
    input
}

fn dynamic_program(opcode: u32, dst: u32, salt: u32, exec: u32) -> Vec<u8> {
    let mut code = program(opcode, dst, salt, exec);
    let xor = DYNAMIC_XOR_V255_V1_V255.to_le_bytes();
    code.splice(DYNAMIC_XOR_OFFSET..DYNAMIC_XOR_OFFSET, xor);
    code
}

fn dynamic_expected_word(lhs: u32, rhs: u32, column: usize) -> u32 {
    let up = (lhs as u128) * (rhs as u128);
    let modulus = 1u128 << 32;
    let ulo = (up % modulus) as u32;
    let uhi = (up / modulus) as u32;
    let sp = (lhs as i32 as i128) * (rhs as i32 as i128);
    let shi = (sp >> 32) as u32;
    match column {
        0 => ulo,
        1 => uhi,
        2 => shi,
        _ => unreachable!("full-width multiply column"),
    }
}

// (left, right, [unsigned low, unsigned high, signed high])
const ANCHORS: [(u32, u32, [u32; 3]); 7] = [
    (
        0xffff_ffff,
        0xffff_ffff,
        [0x0000_0001, 0xffff_fffe, 0x0000_0000],
    ),
    (
        0x8000_0000,
        0x0000_0002,
        [0x0000_0000, 0x0000_0001, 0xffff_ffff],
    ),
    (
        0x8000_0000,
        0x8000_0000,
        [0x0000_0000, 0x4000_0000, 0x4000_0000],
    ),
    (
        0x0100_0000,
        0x0100_0000,
        [0x0000_0000, 0x0001_0000, 0x0001_0000],
    ),
    (
        0x7fff_ffff,
        0x8000_0000,
        [0x8000_0000, 0x3fff_ffff, 0xc000_0000],
    ),
    (
        0x8000_0001,
        0xffff_ffff,
        [0x7fff_ffff, 0x8000_0000, 0x0000_0000],
    ),
    (
        0x0100_0001,
        0x0100_0001,
        [0x0200_0001, 0x0001_0000, 0x0001_0000],
    ),
];

fn program(opcode: u32, dst: u32, multiplier: u32, exec: u32) -> Vec<u8> {
    let code = [
        0xe030_2000,
        0x8000_0100, // buffer_load_dword v1
        0xbf8c_3f70, // wait for the load
        0x7ffe_02ff,
        multiplier, // v255 = multiplier
        0x7e08_02ff,
        OLD_DEST, // v4 is initialized for inactive lanes
        0xbefe_03ff,
        exec,
        0xd400_0000 | opcode << 16 | dst,
        0x0203_ff01, // SRC0 = v1, SRC1 = v255, unused SRC2 = inline 0
        0xbefe_03c1, // restore full EXEC before the store
        0xe070_2000,
        0x8001_0000 | dst << 8,
        0xbbfd_0000,
        0xbf81_0000,
    ];
    words(&code)
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (column, (opcode, form)) in FORMS.into_iter().enumerate() {
        for (lhs, rhs, products) in ANCHORS {
            for exec in EXEC_MASKS {
                for (dst, old) in [(1, lhs), (4, OLD_DEST)] {
                    let expected = (0..LANE_COUNT)
                        .map(|lane| {
                            if exec & (1 << (lane % 32)) != 0 {
                                products[column]
                            } else {
                                old
                            }
                        })
                        .collect();
                    cases.push(Case {
                        form,
                        family: "VOP3 full-width multiplication",
                        label: format!(
                            "{form}: {lhs:#010x} × {rhs:#010x}, EXEC={exec:#010x}, v{dst}"
                        ),
                        code: program(opcode, dst, rhs, exec),
                        input: vec![lhs; LANE_COUNT],
                        expected,
                    });
                }
            }
        }
    }

    let dynamic_input = dynamic_input();
    let dynamic_count_start = cases.len();
    for (column, (opcode, form)) in FORMS.into_iter().enumerate() {
        for salt in DYNAMIC_SALTS {
            for exec in DYNAMIC_EXEC_MASKS {
                for dst in DYNAMIC_DSTS {
                    let expected = dynamic_input
                        .iter()
                        .enumerate()
                        .map(|(lane, &lhs)| {
                            let rhs = lhs ^ salt;
                            if exec & (1u32 << (lane % 32)) != 0 {
                                dynamic_expected_word(lhs, rhs, column)
                            } else if dst == 1 {
                                lhs
                            } else if dst == 255 {
                                rhs
                            } else {
                                debug_assert_eq!(dst, 4);
                                OLD_DEST
                            }
                        })
                        .collect();
                    cases.push(Case {
                        form,
                        family: "VOP3 full-width multiplication dynamic runtime",
                        label: format!(
                            "{form} dynamic: salt={salt:#010x}, EXEC={exec:#010x}, v{dst}"
                        ),
                        code: dynamic_program(opcode, dst, salt, exec),
                        input: dynamic_input.clone(),
                        expected,
                    });
                }
            }
        }
    }
    debug_assert_eq!(cases.len() - dynamic_count_start, 108);
    debug_assert_eq!(dynamic_input.len(), DYNAMIC_LANE_COUNT);

    cases
}

#[test]
fn full_width_products_match_the_guide_on_both_cpu_interpreters() {
    let cases = cases();
    let anchor_count = FORMS.len() * ANCHORS.len() * EXEC_MASKS.len() * 2;
    let dynamic_count =
        FORMS.len() * DYNAMIC_SALTS.len() * DYNAMIC_EXEC_MASKS.len() * DYNAMIC_DSTS.len();
    assert_eq!(dynamic_count, 108);
    assert_eq!(cases.len(), anchor_count + dynamic_count);
    harness::check_reference(&cases).assert_none("compiler and reference full-width products");
    for case in &cases {
        let actual = independent_ref::execute(&case.code, &case.input)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.label));
        assert_eq!(actual, case.expected, "{}", case.label);
    }
    eprintln!(
        "{} full-width product cases per CPU interpreter ({} anchor, {} dynamic, {} dynamic lanes)",
        cases.len(),
        anchor_count,
        dynamic_count,
        dynamic_count * DYNAMIC_LANE_COUNT
    );
}

#[test]
fn full_width_products_reject_unsupported_encodings_at_the_instruction() {
    let mut count = 0;
    for (opcode, form) in FORMS {
        let valid = program(opcode, 4, u32::MAX, u32::MAX);
        let first = 0xd400_0000 | opcode << 16 | 4;
        let second = 0x0203_ff01;
        let mut rejected = vec![
            ("missing second word".to_owned(), vec![first]),
            (
                "nonzero SRC2 padding".to_owned(),
                vec![first, second | 1 << 18],
            ),
        ];
        // ABS, OP_SEL and CLAMP occupy the first instruction word.
        for bit in 8..16 {
            rejected.push((
                format!("first-word modifier bit {bit}"),
                vec![first | 1 << bit, second],
            ));
        }
        // OMOD and NEG occupy the second instruction word.
        for bit in 27..32 {
            rejected.push((
                format!("second-word modifier bit {bit}"),
                vec![first, second | 1 << bit],
            ));
        }
        for (src, shift) in [(0, 0), (1, 9)] {
            for selector in [0, 106, 129, 255] {
                let mut words = vec![first, (second & !(511 << shift)) | selector << shift];
                if selector == 255 {
                    words.push(0x8765_4321);
                }
                rejected.push((format!("SRC{src} selector {selector}"), words));
            }
        }
        for (label, instruction) in rejected {
            let mut code = valid[..PRODUCT_OFFSET].to_vec();
            code.extend(words(&instruction));
            if instruction.len() != 1 {
                code.extend_from_slice(&valid[PRODUCT_OFFSET + 8..]);
            }
            match compile(Architecture::Gfx1030, &code) {
                Err(CompileError::Decode(error)) => {
                    assert_eq!(error.offset, PRODUCT_OFFSET, "{form}: {label}");
                }
                actual => panic!("{form}: {label}: expected a decode error, got {actual:?}"),
            }
            let error = xenora_ref::execute(&code, &[1]).expect_err(&label);
            assert_eq!(error.offset, PRODUCT_OFFSET, "{form}: {label}");
            assert!(
                independent_ref::execute(&code, &[1]).is_err(),
                "{form}: {label} was accepted by the independent interpreter"
            );
            count += 1;
        }
    }
    eprintln!("{count} full-width product encoding rejections");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn full_width_products_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal full-width products");
    eprintln!(
        "{} full-width product cases in {programs} Metal programs",
        cases.len()
    );
}

fn bit_pair_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (column, (opcode, form)) in FORMS.iter().enumerate() {
        for &dst in &[1, 255] {
            for &exec in &[u32::MAX, 0xa5a5_a5a5] {
                let mut code = program(*opcode, dst, 1, exec);
                // Unpack two 5-bit indexes from v1 and form one-hot operands in v1 and v255.
                code.splice(
                    20..20,
                    words(&[
                        0x7e0e_029f,
                        0x3606_0307,
                        0x7e0c_0285,
                        0x2c02_0306,
                        0x7e04_0281,
                        0x35fe_0503,
                        0x3402_0501,
                    ]),
                );
                let mut inputs = Vec::with_capacity(1029);
                let mut expected = Vec::with_capacity(1029);
                for lane in 0..1029 {
                    let lhs_bit = (lane / 32).min(31);
                    let rhs_bit = lane % 32;
                    let lhs = 1u32 << lhs_bit;
                    let rhs = 1u32 << rhs_bit;
                    inputs.push(((lhs_bit << 5) | rhs_bit) as u32);
                    let sum = lhs_bit + rhs_bit;
                    let product = match column {
                        0 => {
                            if sum < 32 {
                                1u32 << sum
                            } else {
                                0
                            }
                        }
                        1 => {
                            if sum >= 32 {
                                1u32 << (sum - 32)
                            } else {
                                0
                            }
                        }
                        2 => {
                            let negative_product = (lhs_bit == 31) ^ (rhs_bit == 31);
                            (if negative_product {
                                (-(1i64 << sum)) >> 32
                            } else {
                                (1i64 << sum) >> 32
                            }) as u32
                        }
                        _ => unreachable!("multiply column"),
                    };
                    let active = exec & (1u32 << (lane % 32)) != 0;
                    let lane_expected = if active {
                        product
                    } else {
                        if dst == 1 { lhs } else { rhs }
                    };
                    expected.push(lane_expected);
                }
                let label = format!("{form}: dst={dst}, exec={exec:#010x}");
                cases.push(Case {
                    form,
                    family: "VOP3 full-width multiplication",
                    label,
                    code,
                    input: inputs,
                    expected,
                });
            }
        }
    }
    cases
}

#[test]
fn every_vop3_multiply_bit_pair_matches_on_cpu() {
    let cases = bit_pair_cases();
    assert_eq!(cases.len(), 12);
    assert_eq!(
        cases.iter().map(|case| case.input.len()).sum::<usize>(),
        12348
    );
    harness::check_reference(&cases).assert_none("compiler and reference multiply bit pairs");
    for case in &cases {
        assert_eq!(
            independent_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "{}",
            case.label
        );
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn every_vop3_multiply_bit_pair_matches_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = bit_pair_cases();
    assert_eq!(cases.len(), 12);
    assert_eq!(
        cases.iter().map(|case| case.input.len()).sum::<usize>(),
        12348
    );
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal multiply bit pairs");
    eprintln!("native Metal multiply bit pair programs: {}", programs);
}
