// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent Wave32 checks for the first VOP3P batch: the fourteen packed
//! 16-bit integer forms of AMD RDNA 2 ISA guide §12.10 (printed pages
//! 162-164), encoded per §13.3.6 (printed pages 263-265). The expectations are
//! transcribed from the printed pseudocode per 16-bit half, including the
//! per-half shift counts `S0.u[3:0]` and `S0.u[19:16]`, the 16-bit wrapping of
//! every arithmetic result without CLAMP (§6.5), and the MIN/MAX tie orders.
//! Nothing here imports the production decoder, the semantic registry or
//! `xenora-ref`'s packed evaluation.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, compile};

/// VOP3P opcode and mnemonic of every form in this batch.
const FORMS: [(u32, &str); 14] = [
    (0, "v_pk_mad_i16"),
    (1, "v_pk_mul_lo_u16"),
    (2, "v_pk_add_i16"),
    (3, "v_pk_sub_i16"),
    (4, "v_pk_lshlrev_b16"),
    (5, "v_pk_lshrrev_b16"),
    (6, "v_pk_ashrrev_i16"),
    (7, "v_pk_max_i16"),
    (8, "v_pk_min_i16"),
    (9, "v_pk_mad_u16"),
    (10, "v_pk_add_u16"),
    (11, "v_pk_sub_u16"),
    (12, "v_pk_max_u16"),
    (13, "v_pk_min_u16"),
];

/// Lanes mixing zero, all-ones, both sign boundaries, odd counts and the
/// halfword extremes, so both halves of every dword carry independent data.
const EDGE: [u32; 16] = [
    0x0000_0000,
    0xffff_ffff,
    0x0000_ffff,
    0xffff_0000,
    0x8000_7fff,
    0x7fff_8000,
    0x0001_fffe,
    0xfffe_0001,
    0x1234_abcd,
    0xabcd_1234,
    0x0f00_1f10,
    0xf000_e0ef,
    0x000f_0010,
    0x8000_0001,
    0x7fff_ffff,
    0x5555_aaaa,
];

fn vgpr(index: u32) -> u32 {
    256 + index
}

/// VOP3P two-source form: VDST[7:0], the default modifier byte 0x40
/// (OP_SEL_HI2 only), OP[6:0], and the two VGPR selectors with SRC2 fixed at
/// inline integer zero (128), OP_SEL_HI 1 on both sources and NEG clear.
fn packed(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [
        0xcc00_4000 | op << 16 | dst,
        (vgpr(src0)) | (vgpr(src1)) << 9 | 128 << 18 | 3 << 27,
    ]
}

/// VOP3P three-source multiply-add with the same default modifiers.
fn packed_mad(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
    [
        0xcc00_4000 | op << 16 | dst,
        vgpr(src0) | vgpr(src1) << 9 | vgpr(src2) << 18 | 3 << 27,
    ]
}

/// VOP3P two-source form with explicit OP_SEL/OP_SEL_HI and CLAMP fields.
fn packed_select(
    op: u32,
    dst: u32,
    src0: u32,
    src1: u32,
    low: u32,
    high: u32,
    clamp: bool,
) -> [u32; 2] {
    let mut first = 0xcc00_0000 | op << 16 | dst | ((high >> 2) & 1) << 14 | low << 11;
    if clamp {
        first |= 1 << 15;
    }
    [
        first,
        vgpr(src0) | vgpr(src1) << 9 | 128 << 18 | ((high >> 1) & 1) << 28 | (high & 1) << 27,
    ]
}

/// v_mov_b32_e32 vDST, one literal word.
fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

/// Load the lane word into v1, run the optional setup and ALU words, and store
/// v2 to the synthetic output buffer.
fn program(setup: &[[u32; 2]], alu: [u32; 2]) -> Vec<u8> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
    for instruction in setup {
        code.extend_from_slice(instruction);
    }
    code.extend_from_slice(&alu);
    code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
    words(&code)
}

/// The two 16-bit lanes of a dword, low lane first.
fn halves(value: u32) -> [u32; 2] {
    [value & 0xffff, (value >> 16) & 0xffff]
}

fn signed(lane: u32) -> i32 {
    i32::from(lane as i16)
}

/// Guide 12.10 pseudocode, one 16-bit lane at a time.
fn lane_result(op: u32, first: u32, second: u32) -> u32 {
    match op {
        // Opcodes 2 and 10: D = S0 + S1, wrapping at 16 bits.
        2 | 10 => first.wrapping_add(second) & 0xffff,
        // Opcodes 3 and 11: D = S0 - S1, wrapping at 16 bits.
        3 | 11 => first.wrapping_sub(second) & 0xffff,
        // Opcode 1: D.u = S0.u * S1.u, low 16 bits.
        1 => (first * second) & 0xffff,
        // Opcode 7: D = (S0 >= S1) ? S0 : S1.
        7 => {
            if signed(first) >= signed(second) {
                first
            } else {
                second
            }
        }
        // Opcode 8: D = (S0 < S1) ? S0 : S1.
        8 => {
            if signed(first) < signed(second) {
                first
            } else {
                second
            }
        }
        // Opcode 12: D = (S0 >= S1) ? S0 : S1, unsigned.
        12 => {
            if first >= second {
                first
            } else {
                second
            }
        }
        // Opcode 13: D = (S0 < S1) ? S0 : S1, unsigned.
        13 => {
            if first < second {
                first
            } else {
                second
            }
        }
        // Opcode 4: D = S1 << S0's lane count, truncated to the 16-bit lane.
        4 => (second.wrapping_mul(1 << (first & 0xf))) & 0xffff,
        // Opcode 5: D = S1 >> S0's lane count, filling with zeros.
        5 => second >> (first & 0xf),
        // Opcode 6: arithmetic right shift of the signed S1 lane.
        6 => ((signed(second) >> (first & 0xf)) as u32) & 0xffff,
        _ => unreachable!("the test only uses the fourteen packed integer opcodes"),
    }
}

/// The per-lane selected half of a dword.
fn selected(word: u32, high: bool) -> u32 {
    if high {
        (word >> 16) & 0xffff
    } else {
        word & 0xffff
    }
}

/// One selected lane with the wrapping or saturating integer result.
fn lane_selected(op: u32, a: u32, b: u32, clamp: bool) -> u32 {
    let signed = matches!(op, 2 | 3 | 8 | 7 | 6);
    match op {
        2 | 3 | 10 | 11 => {
            if clamp {
                if signed {
                    let value = if op == 2 {
                        i32::from(a as i16) + i32::from(b as i16)
                    } else {
                        i32::from(a as i16) - i32::from(b as i16)
                    };
                    value.clamp(-32768, 32767) as u16 as u32
                } else if op == 10 {
                    (u64::from(a) + u64::from(b)).min(65535) as u32
                } else {
                    (i64::from(a) - i64::from(b)).clamp(0, 65535) as u32
                }
            } else if op == 2 || op == 10 {
                a.wrapping_add(b) & 0xffff
            } else {
                a.wrapping_sub(b) & 0xffff
            }
        }
        _ => lane_result(op, a, b),
    }
}

fn expected_packed(op: u32, first: u32, second: u32) -> u32 {
    expected_packed_selected(op, first, second, 0, 0b111, false)
}

fn expected_packed_selected(
    op: u32,
    first: u32,
    second: u32,
    select_low: u32,
    select_high: u32,
    clamp: bool,
) -> u32 {
    let pick = |word: u32, select: u32, source: u32| selected(word, select & (1 << source) != 0);
    let low = lane_selected(
        op,
        pick(first, select_low, 0),
        pick(second, select_low, 1),
        clamp,
    );
    let high = lane_selected(
        op,
        pick(first, select_high, 0),
        pick(second, select_high, 1),
        clamp,
    );
    low | high << 16
}

/// Guide 12.10 opcodes 0 and 9: per lane `D = S0 * S1 + S2`, wrapping at 16 bits.
fn expected_mad(first: u32, second: u32, third: u32) -> u32 {
    let first = halves(first);
    let second = halves(second);
    let third = halves(third);
    let low = (first[0] * second[0] + third[0]) & 0xffff;
    let high = (first[1] * second[1] + third[1]) & 0xffff;
    low | high << 16
}

fn case(
    form: &'static str,
    family: &'static str,
    label: String,
    setup: &[[u32; 2]],
    alu: [u32; 2],
    input: Vec<u32>,
    expected: Vec<u32>,
) -> Case {
    Case {
        form,
        family,
        label,
        code: program(setup, alu),
        input,
        expected,
    }
}

fn all_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        let is_mad = matches!(op, 0 | 9);
        // SRC0 is the lane word, SRC1 a packed constant.
        let constant = 0x3c01_b2a1;
        let setup = [vmov(3, constant)];
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| {
                if is_mad {
                    expected_mad(lane, constant, constant)
                } else {
                    expected_packed(op, lane, constant)
                }
            })
            .collect();
        cases.push(case(
            name,
            "vop3p integer lane SRC0",
            format!("{name} v1, {constant:#x}"),
            &setup,
            if is_mad {
                packed_mad(op, 2, 1, 3, 3)
            } else {
                packed(op, 2, 1, 3)
            },
            EDGE.to_vec(),
            expected,
        ));

        // SRC0 is a packed constant, SRC1 the lane word: for the shifts this
        // also puts arbitrary lane bits in the per-half count field.
        let constant = 0xfedc_0987;
        let setup = [vmov(3, constant)];
        let expected: Vec<u32> = EDGE
            .iter()
            .map(|&lane| {
                if is_mad {
                    expected_mad(constant, lane, lane)
                } else {
                    expected_packed(op, constant, lane)
                }
            })
            .collect();
        cases.push(case(
            name,
            "vop3p integer lane SRC1",
            format!("{name} {constant:#x}, v1"),
            &setup,
            if is_mad {
                packed_mad(op, 2, 3, 1, 1)
            } else {
                packed(op, 2, 3, 1)
            },
            EDGE.to_vec(),
            expected,
        ));

        // Half selection across the OP_SEL and OP_SEL_HI fields for the
        // forms whose operands are lane words, plus CLAMP where supported.
        let clampable = matches!(op, 2 | 3 | 9 | 10 | 11 | 0);
        for (low, high) in [(0b1, 0b101), (0b10, 0b110), (0b11, 0b111), (0b01, 0b100)] {
            let setup = [vmov(3, 0x3c01_b2a1)];
            let alu = if is_mad {
                packed_mad(op, 2, 1, 3, 3)
            } else {
                packed_select(op, 2, 1, 3, low, high, false)
            };
            let _ = &alu;
            if is_mad {
                continue;
            }
            let expected = EDGE
                .iter()
                .map(|&lane| expected_packed_selected(op, lane, 0x3c01_b2a1, low, high, false))
                .collect();
            cases.push(case(
                name,
                "vop3p integer selection",
                format!("{name} op_sel={low:#b} op_sel_hi={high:#b}"),
                &setup,
                alu,
                EDGE.to_vec(),
                expected,
            ));
        }
        if clampable && !is_mad {
            // Saturation boundaries for the CLAMP field.
            let values = [
                0x7fff_7fff,
                0x8000_8000,
                0xffff_ffff,
                0x0001_ffff,
                0x7fff_ffff,
                0x8000_0001,
            ];
            let input: Vec<u32> = values.iter().copied().cycle().take(32).collect();
            let expected = input
                .iter()
                .map(|&lane| expected_packed_selected(op, lane, 0xffff_0001, 0, 0b111, true))
                .collect();
            cases.push(case(
                name,
                "vop3p integer clamp",
                format!("{name} clamp"),
                &[vmov(3, 0xffff_0001)],
                packed_select(op, 2, 1, 3, 0, 0b111, true),
                input,
                expected,
            ));
        }

        // Two packed constants: exercises both halves without any lane input
        // and, for the shifts, the boundary counts 0 and 15 in each half.
        let first = 0x000f_0000;
        let second = 0x8001_7fff;
        let setup = [vmov(3, first), vmov(4, second)];
        let uniform = if is_mad {
            expected_mad(first, second, first)
        } else {
            expected_packed(op, first, second)
        };
        cases.push(case(
            name,
            "vop3p integer uniform",
            format!("{name} {first:#x}, {second:#x}"),
            &setup,
            if is_mad {
                packed_mad(op, 2, 3, 4, 3)
            } else {
                packed(op, 2, 3, 4)
            },
            vec![0; 16],
            vec![uniform; 16],
        ));

        if is_mad {
            // Three operands where the lane word is the addend.
            let first = 0x1357_9bdf;
            let second = 0xffff_0001;
            let setup = [vmov(3, first), vmov(4, second)];
            let input = EDGE.to_vec();
            let expected = input
                .iter()
                .map(|&lane| expected_mad(first, second, lane))
                .collect();
            cases.push(case(
                name,
                "vop3p mad lane SRC2",
                format!("{name} {first:#x}, {second:#x}, v1"),
                &setup,
                packed_mad(op, 2, 3, 4, 1),
                input,
                expected,
            ));
        }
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
fn packed_integer_forms_match_the_guide_on_both_cpu_interpreters() {
    let cases = all_cases();
    assert_eq!(cases.len(), 14 * 3 + 2 + 12 * 4 + 4);
    check_cpu_interpreters(&cases);
    eprintln!("vop3p_integer: {} CPU cases per interpreter", cases.len());
}

#[test]
fn compiler_accepts_the_packed_integer_domain() {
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

/// Every field and source class outside the narrowed contract must be refused
/// by the decoder, the reference and the independent interpreter, all at the
/// instruction's byte offset (12 bytes for the load and wait before it).
#[test]
fn unsupported_packed_integer_encodings_are_refused() {
    let setup = [vmov(3, 0x3c01_b2a1), vmov(4, 0x8001_7fff)];
    let offset = 12 + setup.len() * 8;
    let mut count = 0;
    let mut reject = |label: String, alu: [u32; 2]| {
        assert_rejected(&program(&setup, alu), offset, &label);
        count += 1;
    };
    let base = packed(2, 2, 1, 3);
    let mad = packed_mad(0, 2, 1, 3, 4);
    // The integer forms refuse the NEG_HI bits 8-10 and the NEG bits 29-31;
    // OP_SEL, OP_SEL_HI and CLAMP are transported for the forms that support
    // them.
    for bit in 8..11 {
        reject(
            format!("first-word NEG_HI bit {bit}"),
            [base[0] ^ 1 << bit, base[1]],
        );
    }
    for bits in [4u32, 8, 16] {
        reject(
            format!("NEG value {bits:#x}"),
            [base[0], (base[1] & !(0x1f << 27)) | bits << 27],
        );
    }
    // CLAMP is refused on the integer forms without a saturating result.
    for opcode in [1u32, 5, 12] {
        reject(
            format!("clamp on opcode {opcode}"),
            [base[0] & !(0x7f << 16) | opcode << 16 | 1 << 15, base[1]],
        );
    }
    // Source selectors outside the VGPR bank: normal SGPRs, vcc_lo, inline
    // integers, float inline constants, VCC/EXEC halves and the literal.
    for (shift, name) in [(0, "SRC0"), (9, "SRC1")] {
        for selector in [0, 8, 106, 107, 128, 160, 208, 240, 247, 251, 255] {
            reject(
                format!("{name} selector {selector}"),
                [base[0], (base[1] & !(0x1ff << shift)) | selector << shift],
            );
        }
    }
    // The two-source forms keep the unused SRC2 field at inline zero or the zero selector.
    for src2 in [1, 106, 127, 129, 255, 256] {
        reject(
            format!("two-source SRC2 selector {src2}"),
            [base[0], (base[1] & !(0x1ff << 18)) | src2 << 18],
        );
    }
    // The multiply-add forms require a third VGPR source.
    for src2 in [0, 105, 106, 128, 255] {
        reject(
            format!("mad SRC2 selector {src2}"),
            [mad[0], (mad[1] & !(0x1ff << 18)) | src2 << 18],
        );
    }
    // Opcodes outside the integer batch: dot products and the MIX forms are
    // not part of it (the FP16 packed forms have their own batch).
    for opcode in [19u32, 20, 25, 33, 34] {
        reject(
            format!("opcode {opcode}"),
            [base[0] & !(0x7f << 16) | opcode << 16, base[1]],
        );
    }
    assert_eq!(count, 3 + 3 + 3 + 22 + 6 + 5 + 5);
    eprintln!("vop3p_integer: {count} controlled rejections");
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn packed_integer_forms_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = all_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3p_integer: {} Metal cases in {programs} programs",
        cases.len()
    );
}
