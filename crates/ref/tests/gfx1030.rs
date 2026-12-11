// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_ref::{
    CompareSource, DecodedInstruction, Op, ReferenceError, Source, VectorAlu, decode, execute,
};

const ADD: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");
const WAIT_READ: [u8; 4] = [0x70, 0x3f, 0x8c, 0xbf];

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

#[test]
fn decodes_high_vop2_operands_and_integer_immediates() {
    // AMD RDNA 2 ISA §13: VOP2 packs its second input and destination
    // across byte boundaries. Selectors 195 and 208 encode -3 and -16.
    // The original assembly operands were checked with gfx1030 llvm-mc.
    let code = bytes(&[
        0x37ff_fd81, // v_and_b32_e32 v255, v129, v254
        0x7e04_02c3, // v_mov_b32_e32 v2, -3
        0xbe88_03d0, // s_mov_b32 s8, -16
        0xbf06_ff08,
        0x1234_5678, // s_cmp_eq_u32 s8, 0x12345678
    ]);
    assert_eq!(
        decode(&code),
        Ok(vec![
            DecodedInstruction {
                offset: 0,
                byte_len: 4,
                op: Op::Vector(VectorAlu::And, 255, 129, 254),
            },
            DecodedInstruction {
                offset: 4,
                byte_len: 4,
                op: Op::Move(2, Source::Immediate(0xffff_fffd)),
            },
            DecodedInstruction {
                offset: 8,
                byte_len: 4,
                op: Op::ScalarMove(8, Source::Immediate(0xffff_fff0)),
            },
            DecodedInstruction {
                offset: 12,
                byte_len: 8,
                op: Op::CompareEqual(Source::Register(8), Source::Immediate(0x1234_5678)),
            },
        ])
    );
}

#[test]
fn decodes_v_readfirstlane_b32() {
    // PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2. Selector 257 is VGPR1.
    let code = bytes(&[0x7e00_0501, 0xbf81_0000]);
    assert_eq!(
        decode(&code),
        Ok(vec![
            DecodedInstruction {
                offset: 0,
                byte_len: 4,
                op: Op::ReadFirstLane(0, CompareSource::Vector(1)),
            },
            DecodedInstruction {
                offset: 4,
                byte_len: 4,
                op: Op::End,
            }
        ])
    );
}

#[test]
fn enforces_inclusive_input_and_code_limits() {
    let input_limit_error = ReferenceError {
        offset: 0,
        detail: "input word count outside reference limits",
    };
    assert_eq!(execute(ADD, &[]), Err(input_limit_error));
    assert_eq!(execute(ADD, &[1; 4096]), Ok(vec![0x1234_5679; 4096]));
    assert_eq!(
        execute(ADD, &[1; 4097]),
        Err(ReferenceError {
            offset: 0,
            detail: "input word count outside reference limits",
        })
    );

    let padding_words = (1024 - ADD.len()) / WAIT_READ.len();
    let padded = [WAIT_READ.repeat(padding_words), ADD.to_vec()].concat();
    assert_eq!(padded.len(), 1024);
    assert_eq!(execute(&padded, &[1]), Ok(vec![0x1234_5679]));
    let oversized = [WAIT_READ.as_slice(), &padded].concat();
    assert_eq!(
        execute(&oversized, &[1]),
        Err(ReferenceError {
            offset: 0,
            detail: "instruction stream exceeds reference limit",
        })
    );
}

#[test]
fn rejects_valid_instruction_words_after_end_and_reports_their_offset() {
    let end = &ADD[ADD.len() - 4..];
    let code = [ADD, &WAIT_READ, end].concat();
    let error = execute(&code, &[1]).unwrap_err();
    assert_eq!(
        error,
        ReferenceError {
            offset: ADD.len(),
            detail: "trailing code after s_endpgm",
        }
    );
    assert_eq!(
        error.to_string(),
        "reference byte 0x2c: trailing code after s_endpgm"
    );
}

#[test]
fn preserves_the_index_register_and_rejects_overlapping_loads() {
    let mut writes_index = ADD.to_vec();
    writes_index[5] = 0; // Load into v0, the fixture ABI's index register.
    assert_eq!(
        execute(&writes_index, &[1]),
        Err(ReferenceError {
            offset: 0,
            detail: "invalid load destination or overlapping load",
        })
    );

    let mut second_load = ADD[..8].to_vec();
    second_load[5] = 2; // Distinct destination, still before the first load wait.
    let overlaps = [&ADD[..8], &second_load, &ADD[8..]].concat();
    assert_eq!(
        execute(&overlaps, &[1]),
        Err(ReferenceError {
            offset: 8,
            detail: "invalid load destination or overlapping load",
        })
    );
}

#[test]
fn rejects_a_second_output_store_before_and_after_the_wait() {
    let store = &ADD[28..36];
    for offset in [36, 40] {
        let code = [&ADD[..offset], store, &ADD[offset..]].concat();
        assert_eq!(
            execute(&code, &[1]),
            Err(ReferenceError {
                offset,
                detail: "multiple writes to the output",
            })
        );
    }
}

#[test]
fn protects_descriptor_sgprs_but_allows_ordinary_sgprs() {
    let code = |dst_word: u32| [dst_word.to_le_bytes().as_slice(), ADD].concat();
    assert_eq!(
        execute(&code(0xbe87_0381), &[1]), // s_mov_b32 s7, 1
        Err(ReferenceError {
            offset: 0,
            detail: "write to a reserved resource SGPR",
        })
    );
    assert_eq!(
        execute(&code(0xbe89_0381), &[1]), // s_mov_b32 s9, 1
        Ok(vec![0x1234_5679])
    );
}

#[test]
fn rejects_either_out_of_domain_operand_even_if_the_product_is_normal() {
    fn multiply(a: u32, b: u32) -> Result<Vec<u32>, ReferenceError> {
        let code = bytes(&[
            0x7e04_02ff,
            a, // v_mov_b32_e32 v2, <literal>
            0x7e06_02ff,
            b,           // v_mov_b32_e32 v3, <literal>
            0x1002_0702, // v_mul_f32_e32 v1, v2, v3
        ]);
        execute(&[code.as_slice(), &ADD[28..]].concat(), &[0])
    }

    let one = 1.0f32.to_bits();
    let large_normal = 0x7e80_0000; // 2^126.
    let subnormal = 0x0000_0001; // 2^-149, yielding exact 2^-23 with large_normal.
    let negative_one = (-1.0f32).to_bits();
    assert_eq!(multiply(large_normal, one), Ok(vec![large_normal]));
    // A subnormal operand is outside the domain whatever the product would be.
    for (a, b) in [(subnormal, large_normal), (large_normal, subnormal)] {
        assert_eq!(
            multiply(a, b),
            Err(ReferenceError {
                offset: 16,
                detail: "binary32 operand or result outside domain",
            })
        );
    }
    // The guide's rule has no sign restriction (guide 12.7, page 131), so a
    // negative operand is multiplied like any other.
    assert_eq!(multiply(negative_one, one), Ok(vec![negative_one]));
    assert_eq!(multiply(one, negative_one), Ok(vec![negative_one]));
}

#[test]
fn mbcnt_decodes_and_the_guide_lane_chain_executes_in_wave32() {
    // Guide 12.12 (printed page 184) example: lo then hi with SRC0 = -1
    // puts ThreadPosition (0..31 in Wave32) in v2 on every lane. The
    // fixture is add.bin's load/store frame with those two VOP3A words.
    let code = include_bytes!("../../../fixtures/rdna2/mbcnt.bin");
    let decoded = decode(code).unwrap();
    assert!(decoded.iter().any(|insn| matches!(
        insn.op,
        Op::VectorMbcnt {
            dst: 2,
            hi: false,
            src0: CompareSource::Immediate(0xffff_ffff),
            src1: CompareSource::Immediate(0),
        }
    )));
    assert!(decoded.iter().any(|insn| matches!(
        insn.op,
        Op::VectorMbcnt {
            dst: 2,
            hi: true,
            src0: CompareSource::Immediate(0xffff_ffff),
            src1: CompareSource::Vector(2),
        }
    )));
    // 40 inputs run as two Wave32 waves: ThreadPosition resets per wave.
    let expected: Vec<u32> = (0..40).map(|lane| (lane % 32) as u32).collect();
    assert_eq!(execute(code, &vec![0_u32; 40]), Ok(expected));
    // Modifiers are refused by the independent decoder too.
    let mut clamp = code.to_vec();
    clamp[13] |= 0x80; // CLAMP bit (15) of the mbcnt_lo first word at 12.
    assert!(execute(&clamp, &[0]).is_err());
}

#[test]
fn mbcnt_counts_src0_bits_below_the_lane_plus_src1() {
    // buffer_load v1; wait; v_mov v3, 7; v_mbcnt_lo v2, v1, v3; store v2.
    let code = bytes(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e06_0287,
        0xd765_0002,
        0x0202_0701,
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    let input: Vec<u32> = (0..32)
        .map(|lane| 0x9e37_79b9u32 ^ (lane as u32).wrapping_mul(0x0101_0101))
        .collect();
    let expected: Vec<u32> = input
        .iter()
        .enumerate()
        .map(|(lane, mask)| 7 + (*mask & ((1u64 << lane) - 1) as u32).count_ones())
        .collect();
    assert_eq!(execute(&code, &input), Ok(expected));
    // Hand-checked anchors: lane 0 counts nothing, lane 1 counts bit 0.
    let out = execute(&code, &input).unwrap();
    assert_eq!(out[0], 7);
    assert_eq!(out[1], 7 + (input[1] & 1));
}

#[test]
fn mbcnt_hi_is_the_src1_move_in_wave32_and_exec_is_only_a_source_when_selected() {
    // hi with SRC0 = exec_hi: in Wave32 the high thread-mask half is
    // zero (guide 12.12 note), so v2 keeps the SRC1 move value (16).
    let hi_program = bytes(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e04_0290,
        0xd766_0002,
        0x0202_047f,
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    assert_eq!(execute(&hi_program, &[0, 0, 0]), Ok(vec![16, 16, 16]));

    // Partial EXEC (lanes 0 and 2) with SRC0 = exec_lo explicitly: only
    // lanes 0 and 2 write, counting the supplied mask 0b101 below them.
    let exec_program = bytes(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e04_0290,
        0xbefe_0380 | 0b101,
        0xd765_0002,
        0x0202_047e, // v_mbcnt_lo v2, exec_lo, v2
        0xbefe_03c1, // s_mov exec_lo, -1
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    assert_eq!(
        execute(&exec_program, &[0, 0, 0, 0]),
        Ok(vec![16, 16, 17, 16])
    );

    // Same partial EXEC but SRC0 = -1: the count is over -1's bits, not
    // over EXEC. Lane 2 therefore counts 2, proving EXEC is not an
    // implicit operand of mbcnt (guide 12.12 pseudocode).
    let minus_one_program = bytes(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e04_0290,
        0xbefe_0380 | 0b101,
        0xd765_0002,
        0x0201_00c1, // v_mbcnt_lo v2, -1, 0
        0xbefe_03c1, // s_mov exec_lo, -1
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    assert_eq!(
        execute(&minus_one_program, &[0, 0, 0, 0]),
        Ok(vec![0, 16, 2, 16])
    );

    // Empty EXEC suppresses the write entirely (guide 6.2.2): the
    // sentinel in v2 survives on every lane.
    let empty_program = bytes(&[
        0xe030_2000,
        0x8000_0100,
        0xbf8c_3f70,
        0x7e04_0290,
        0xbefe_0380,
        0xd765_0002,
        0x0201_00c1, // v_mbcnt_lo v2, -1, 0 under empty EXEC
        0xbefe_03c1, // s_mov exec_lo, -1
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    assert_eq!(
        execute(&empty_program, &[0, 0, 0, 0]),
        Ok(vec![16, 16, 16, 16])
    );
}

#[test]
fn mubuf_atomic_fixture_interleaves_output_memory() {
    let code = include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin");
    let input = vec![0_u32; 64];
    let mut expected = vec![0_u32; 64];
    for lane in 0..16_u32 {
        let base = (lane * 4) as usize;
        expected[base] = 0;
        expected[base + 1] = 1;
        expected[base + 2] = lane + 1;
    }
    assert_eq!(execute(code, &input), Ok(expected));
}
