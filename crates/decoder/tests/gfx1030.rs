use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use xenora_decoder::{
    Architecture, BufferLoadWidth, BufferStoreWidth, CompareRelation, DecodeError, DecodeErrorKind,
    DecodedInstruction, Dpp16Control, DppKind, DppSource, Instruction, PackedSelect, ScalarAluOp,
    ScalarImmediateOp, ScalarSource, ScalarUnaryOp, TypedBufferFormat, VectorAluOp,
    VectorAluVop3Op, VectorBinaryVop3Op, VectorCompareOp, VectorCompareVop3Op,
    VectorF16TernaryVop3Op, VectorF16Vop3Op, VectorFloatAluVop3Op, VectorIntegerTernaryVop3Op,
    VectorPackedOp, VectorSource, VectorTernaryVop3Op, VectorUnaryOp, VectorUnaryVop3Op, decode,
    decode_at,
};
use xenora_isa::semantics::Signedness;
use xenora_ref::{
    BranchCondition, BufferLoadWidth as RefLoadWidth, BufferStoreWidth as RefStoreWidth,
    CompareSource, CompareWidth, Comparison, Op, PackedAlu, PackedDot, PackedF16, ScalarAlu,
    ScalarImmediate, ScalarUnary, ScratchLoadKind, ScratchStoreKind, Source, TypedBufferConversion,
    VectorAlu, VectorF16, VectorF16Triple, VectorFloat, VectorInteger, VectorIntegerTernary,
    VectorUnary,
};

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");

const BITWISE_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");

const SHIFT_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/shifts.bin");

const OR_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/or.bin");

const FLOAT_FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/float-exact.bin");

#[test]

fn decodes_each_fixture_instruction_with_offset_and_length() {
    let instructions = decode(Architecture::Gfx1030, FIXTURE).unwrap();
    let wanted = [
        (
            0,
            8,
            Instruction::BufferLoad {
                data: 1,
                index: 0,
                resource: 0,
                width: BufferLoadWidth::Dword,
            },
        ),
        (8, 4, Instruction::WaitLoad),
        (
            12,
            8,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x1234_5678),
            },
        ),
        (
            20,
            8,
            Instruction::VectorAluVop3 {
                op: VectorAluVop3Op::AddNcU32,
                dst: 1,
                src0: 1,
                src1: 2,
            },
        ),
        (
            28,
            8,
            Instruction::BufferStore {
                data: 1,
                index: 0,
                resource: 4,
                width: BufferStoreWidth::Dword,
            },
        ),
        (36, 4, Instruction::WaitStore),
        (40, 4, Instruction::EndProgram),
    ]
    .map(|(offset, byte_len, instruction)| DecodedInstruction {
        offset,
        byte_len,
        instruction,
    });
    assert_eq!(instructions, wanted);
}

#[test]
fn decodes_wave32_vop3_compares_from_llvm_words() {
    use VectorCompareVop3Op::*;

    // llvm-mc -triple=amdgcn -mcpu=gfx1030 -mattr=+wavefrontsize32 -show-encoding
    let cases: [(u32, VectorCompareVop3Op, u8); 19] = [
        // v_cmp_lt_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x81,0xd4,0x01,0x05,0x02,0x02]
        (0xd481_0004, CmpLtI32, 4),
        // v_cmp_eq_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x82,0xd4,0x01,0x05,0x02,0x02]
        (0xd482_0004, CmpEqI32, 4),
        // v_cmp_le_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x83,0xd4,0x01,0x05,0x02,0x02]
        (0xd483_0004, CmpLeI32, 4),
        // v_cmp_gt_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x84,0xd4,0x01,0x05,0x02,0x02]
        (0xd484_0004, CmpGtI32, 4),
        // v_cmp_ne_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x85,0xd4,0x01,0x05,0x02,0x02]
        (0xd485_0004, CmpNeI32, 4),
        // v_cmp_ge_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x86,0xd4,0x01,0x05,0x02,0x02]
        (0xd486_0004, CmpGeI32, 4),
        // v_cmp_lt_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc1,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c1_0004, CmpLtU32, 4),
        // v_cmp_eq_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc2,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c2_0004, CmpEqU32, 4),
        // v_cmp_le_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc3,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c3_0004, CmpLeU32, 4),
        // v_cmp_gt_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc4,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c4_0004, CmpGtU32, 4),
        // v_cmp_ne_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc5,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c5_0004, CmpNeU32, 4),
        // v_cmp_ge_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc6,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c6_0004, CmpGeU32, 4),
        // v_cmp_f_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x80,0xd4,0x01,0x05,0x02,0x02]
        (0xd480_0004, CmpFI32, 4),
        // v_cmp_t_i32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0x87,0xd4,0x01,0x05,0x02,0x02]
        (0xd487_0004, CmpTI32, 4),
        // v_cmp_f_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc0,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c0_0004, CmpFU32, 4),
        // v_cmp_t_u32_e64 s4, v1, v2 ; encoding: [0x04,0x00,0xc7,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c7_0004, CmpTU32, 4),
        // v_cmp_eq_u32_e64 s0, v1, v2 ; encoding: [0x00,0x00,0xc2,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c2_0000, CmpEqU32, 0),
        // v_cmp_eq_u32_e64 s105, v1, v2 ; encoding: [0x69,0x00,0xc2,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c2_0069, CmpEqU32, 105),
        // v_cmp_eq_u32_e64 vcc_lo, v1, v2 ; encoding: [0x6a,0x00,0xc2,0xd4,0x01,0x05,0x02,0x02]
        (0xd4c2_006a, CmpEqU32, 106),
    ];
    for (first, op, sdst) in cases {
        let code: Vec<_> = [first, 0x0202_0501]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let decoded = decode(Architecture::Gfx1030, &code).unwrap();
        let dst = if sdst == 106 {
            "vcc_lo".to_owned()
        } else {
            format!("s{sdst}")
        };
        assert_eq!(
            decoded,
            [DecodedInstruction {
                offset: 0,
                byte_len: 8,
                instruction: Instruction::VectorCompareVop3 {
                    op,
                    sdst,
                    src0: 1,
                    src1: 2,
                    abs: 0,
                    neg: 0,
                },
            }],
        );
        assert_eq!(
            decoded[0].instruction.to_string(),
            format!("{} {dst}, v1, v2", op.assembly_name())
        );
    }
}

#[test]
fn decodes_wave32_vop3_binary32_compares_and_input_modifiers() {
    use VectorCompareVop3Op::*;

    // llvm-mc -triple=amdgcn -mcpu=gfx1030 -mattr=+wavefrontsize32 -show-encoding:
    // v_cmp_lt_f32_e64 s4, v1, v2            [04,00,01,d4,01,05,02,02]
    // v_cmp_lt_f32_e64 s4, -v1, v2           [04,00,01,d4,01,05,02,22]
    // v_cmp_lt_f32_e64 s4, |v1|, v2          [04,01,01,d4,01,05,02,02]
    // v_cmp_lt_f32_e64 s4, -|v1|, -v2        [04,01,01,d4,01,05,02,62]
    let base = 0xd401_0004;
    let second = 0x0202_0501;
    for (op, opcode) in [
        (CmpLtF32, 1),
        (CmpEqF32, 2),
        (CmpLeF32, 3),
        (CmpGtF32, 4),
        (CmpLgF32, 5),
        (CmpGeF32, 6),
    ] {
        let first = (base & !(0x3ff << 16)) | (opcode << 16);
        let code: Vec<_> = [first, second]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let decoded = decode(Architecture::Gfx1030, &code).unwrap();
        assert_eq!(
            decoded[0].instruction,
            Instruction::VectorCompareVop3 {
                op,
                sdst: 4,
                src0: 1,
                src1: 2,
                abs: 0,
                neg: 0,
            }
        );
    }

    let cases = [
        (0, 1 << 29, 0, 1, "v_cmp_lt_f32_e64 s4, -v1, v2"),
        (1, 0, 1, 0, "v_cmp_lt_f32_e64 s4, |v1|, v2"),
        (1, 0b11 << 29, 1, 0b11, "v_cmp_lt_f32_e64 s4, -|v1|, -v2"),
    ];
    for (abs_bits, neg_bits, abs, neg, text) in cases {
        let first = base | (abs_bits << 8);
        let second = second | neg_bits;
        let code: Vec<_> = [first, second]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let decoded = decode(Architecture::Gfx1030, &code).unwrap();
        assert_eq!(
            decoded[0].instruction,
            Instruction::VectorCompareVop3 {
                op: CmpLtF32,
                sdst: 4,
                src0: 1,
                src1: 2,
                abs,
                neg,
            }
        );
        assert_eq!(decoded[0].instruction.to_string(), text);
    }
}

/// Guide 12.8 printed page 149: V_SWAP_B32 writes S0 back to its source, so
/// only a VGPR SRC0 is a legal encoding. Every other Table 20 selector is
/// rejected, not decoded as a copy.
#[test]
fn rejects_illegal_vop1_swap_source_encodings() {
    // ENCODING 0_111111, VDST 0, opcode 101, SRC0 in the low nine bits.
    let base = 0x7e00_ca00;
    for selector in [
        0, 106, 107, 108, 124, 125, 126, 127, 129, 200, 240, 248, 255,
    ] {
        let word: u32 = base | selector;
        let code: Vec<_> = word.to_le_bytes().to_vec();
        let error = decode(Architecture::Gfx1030, &code).unwrap_err();
        assert!(
            matches!(
                error.kind,
                DecodeErrorKind::UnsupportedForm {
                    mnemonic: "v_swap_b32",
                    ..
                }
            ),
            "{word:#010x}: {error}"
        );
    }
}

#[test]
fn rejects_unsupported_wave32_vop3_binary32_compare_modifiers() {
    let first = 0xd401_0004;
    let second = 0x0202_0501;
    let rejects = |first, second| {
        let code: Vec<_> = [first, second]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let error = decode(Architecture::Gfx1030, &code).unwrap_err();
        assert!(
            matches!(
                error.kind,
                DecodeErrorKind::UnsupportedForm {
                    mnemonic: "v_cmp_lt_f32_e64",
                    ..
                }
            ),
            "{first:#010x} {second:#010x}: {error}"
        );
    };

    // OP_SEL and CLAMP stay unsupported, as does ABS on the unused SRC2.
    for bit in 10..=15 {
        rejects(first | (1 << bit), second);
    }
    // OMOD and NEG on the unused SRC2 stay unsupported.
    for bit in [27, 28, 31] {
        rejects(first, second | (1 << bit));
    }
    // SRC2 must remain inline zero.
    rejects(first, second ^ (1 << 18));
    // Integer input modifiers are still rejected.
    let integer = 0xd482_0004;
    for bit in [8, 9, 29, 30] {
        let (first_word, second_word) = if bit < 16 {
            (integer | (1 << bit), second)
        } else {
            (integer, second | (1 << bit))
        };
        let code: Vec<_> = [first_word, second_word]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let error = decode(Architecture::Gfx1030, &code).unwrap_err();
        assert!(matches!(
            error.kind,
            DecodeErrorKind::UnsupportedForm {
                mnemonic: "v_cmp_eq_i32_e64",
                ..
            }
        ));
    }
}

#[test]
fn rejects_noncanonical_wave32_vop3_compare_operands() {
    // v_cmp_eq_u32_e64 s4, v1, v2
    let first = 0xd4c2_0004;
    let second = 0x0202_0501;
    let rejects = |first, second| {
        let code: Vec<_> = [first, second]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let error = decode(Architecture::Gfx1030, &code).unwrap_err();
        assert_eq!(error.offset, 0);
        assert!(
            matches!(
                error.kind,
                DecodeErrorKind::UnsupportedForm {
                    mnemonic: "v_cmp_eq_u32_e64",
                    ..
                }
            ),
            "{first:#010x} {second:#010x}: {error}"
        );
    };

    // Includes vcc_hi (107), TTMPs (108-123), null (124), m0 (125) and EXEC (126-127).
    for sdst in 107..=255 {
        rejects((first & !0xff) | sdst, second);
    }
    for bit in 8..=15 {
        // ABS, OP_SEL and CLAMP.
        rejects(first | (1 << bit), second);
    }
    for bit in 27..=31 {
        // OMOD and NEG.
        rejects(first, second | (1 << bit));
    }
    rejects(first, second ^ (1 << 18)); // SRC2 = 129 instead of 128.
    for shift in [0, 9] {
        for selector in [4, 106, 128, 240, 255] {
            // SGPR, VCC_LO, inline integer/float, literal.
            rejects(first, (second & !(0x1ff << shift)) | (selector << shift));
        }
    }
}

#[test]
fn every_non_boundary_prefix_reports_the_incomplete_instruction() {
    let lengths = [8, 4, 8, 8, 8, 4, 4];
    let mut offset = 0;
    for len in lengths {
        for available in 1..len {
            let prefix = &FIXTURE[..offset + usize::from(available)];
            let needed = if available < 4 { 4 } else { len };
            assert_eq!(
                decode(Architecture::Gfx1030, prefix).unwrap_err(),
                DecodeError {
                    offset,
                    kind: DecodeErrorKind::Truncated {
                        needed,
                        available: usize::from(available),
                    },
                }
            );
            assert_eq!(xenora_ref::decode(prefix).unwrap_err().offset, offset);
        }
        offset += usize::from(len);
    }
}

#[test]
fn rejects_other_opcodes_and_noncanonical_operands() {
    let cases: &[(&[u32], &str)] = &[
        (&[0xe030_0000, 0x8000_0100], "buffer_load_dword"),
        (&[0xe070_2000, 0x8101_0100], "buffer_store_dword"),
        (&[0xe070_2000, 0x801b_0100], "buffer_store_dword"),
        (&[0xbbfd_0001], "s_waitcnt_vscnt"),
        (&[0x7e04_026b], "v_mov_b32_e32"), // VCC_HI is outside the source subset.
        (&[0x7d02_046b], "v_cmp_lt_i32_e32"), // VCC_HI source.
        (&[0x7d02_047e], "v_cmp_lt_i32_e32"), // EXEC_LO source.
        (&[0x7d02_04f0], "v_cmp_lt_i32_e32"), // Inline 0.5 source.
        (&[0x7d84_04f9, 0x0606_0601], "v_cmp_eq_u32_e32"), // SDWA.
        // The pinned gfx1030 XML lacks VOPC DPP and llvm-mc rejects this word.
        (&[0x7d84_04fa, 0], "v_cmp_eq_u32_e32"), // DPP16.
        (&[0xd525_8001, 0x0202_0501], "v_add_nc_u32_e64"),
        (&[0xd525_0001, 0x0202_0480], "v_add_nc_u32_e64"),
        (&[0xbf81_0001], "s_endpgm"),
        (&[0xbe90_037c], "s_mov_b32"), // M0 is still refused as a scalar source.
        (&[0xbf06_87fe], "s_cmp_eq_u32"),
        (&[0xbf06_ffff, 0], "s_cmp_eq_u32"),
        (&[0xbf84_fffe], "s_cbranch_scc0"),
        (&[0x3803_fef9, 0x0606_0601], "v_or_b32_e32"),
        (&[0x3402_04f9, 0x0606_0601], "v_lshlrev_b32_e32"),
    ];
    for (words, mnemonic) in cases {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
        assert_eq!(error.offset, 0);
        assert_eq!(xenora_ref::decode(&bytes).unwrap_err().offset, 0);
        assert!(matches!(
            error.kind,
            DecodeErrorKind::UnsupportedForm { mnemonic: actual, .. } if actual == *mnemonic
        ));
    }

    assert_eq!(xenora_ref::decode(&[0xff; 4]).unwrap_err().offset, 0);
    assert_eq!(
        decode(Architecture::Gfx1030, &[0xff; 4]).unwrap_err().kind,
        DecodeErrorKind::UnsupportedOpcode { word: 0xffff_ffff }
    );
}

/// DPP8 and DPP16 on VOP1 and VOP2.
///
/// Every word below was assembled by `llvm-mc -mcpu=gfx1030` from the source
/// line quoted above it, and each expected field is read from AMD's public
/// RDNA 2 ISA guide: Table 90 for the DPP16 control dword, Table 91 for the
/// standard `DPP_CTRL` values and Table 92 for the DPP8 lane selectors.
/// Row-share and row-xmask are identified by LLVM's public modifier syntax
/// and gfx1030 assembler.
#[test]
fn decodes_dpp8_and_dpp16_sources() {
    // v_mov_b32_dpp v0, v1 quad_perm:[1,0,3,2] row_mask:0xf bank_mask:0xf
    // 7E0002FA FF00B101
    let quad_perm = [0x7e00_02fa_u32, 0xff00_b101_u32];
    let bytes: Vec<u8> = quad_perm
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Dpp(DppSource {
                    register: 1,
                    kind: DppKind::Dpp16 {
                        // Table 91: 0xB1 packs the four two-bit selectors
                        // 1, 0, 3, 2 from least-significant pair upwards.
                        control: Dpp16Control::QuadPerm([1, 0, 3, 2]),
                        fetch_inactive: false,
                        bound_control: false,
                        row_mask: 0xf,
                        bank_mask: 0xf,
                    },
                }),
            },
        }]
    );

    // v_add_f32_dpp v0, v1, v2 row_shl:1 row_mask:0xf bank_mask:0xf
    // 060004FA FF010101
    let row_shl = [0x0600_04fa_u32, 0xff01_0101_u32];
    let bytes: Vec<u8> = row_shl.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::VectorAlu {
                op: VectorAluOp::AddF32,
                dst: 0,
                src0: VectorSource::Dpp(DppSource {
                    register: 1,
                    // Table 91: 0x101 is DPP_ROW_SL with cntl[3:0] = 1.
                    kind: DppKind::Dpp16 {
                        control: Dpp16Control::RowShiftLeft(1),
                        fetch_inactive: false,
                        bound_control: false,
                        row_mask: 0xf,
                        bank_mask: 0xf,
                    },
                }),
                src1: 2,
            },
        }]
    );

    // v_mov_b32_dpp v0, v1 dpp8:[1,0,3,2,5,4,7,6]
    // 7E0002E9 DE54C101
    let dpp8 = [0x7e00_02e9_u32, 0xde54_c101_u32];
    let bytes: Vec<u8> = dpp8.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Dpp(DppSource {
                    register: 1,
                    kind: DppKind::Dpp8 {
                        // Table 92: LANE_SEL0 to LANE_SEL7, three bits each
                        // starting at control bit 8.
                        lane_select: [1, 0, 3, 2, 5, 4, 7, 6],
                        fetch_inactive: false,
                    },
                }),
            },
        }]
    );

    // v_mov_b32_dpp v0, v1 dpp8:[1,0,3,2,5,4,7,6] fi:1
    // 7E0002EA DE54C101 - selector 234 carries FI, the control dword does not.
    let dpp8_fi = [0x7e00_02ea_u32, 0xde54_c101_u32];
    let bytes: Vec<u8> = dpp8_fi.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Dpp(DppSource {
                    register: 1,
                    kind: DppKind::Dpp8 {
                        lane_select: [1, 0, 3, 2, 5, 4, 7, 6],
                        fetch_inactive: true,
                    },
                }),
            },
        }]
    );

    // v_mov_b32_dpp v0, v1 row_share:0 row_mask:0xf bank_mask:0xf
    // 7E0002FA FF015001
    let row_share = [0x7e00_02fa_u32, 0xff01_5001_u32];
    let bytes: Vec<u8> = row_share
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Dpp(DppSource {
                    register: 1,
                    kind: DppKind::Dpp16 {
                        // LLVM gfx1030 assembles row_share:0 to 0x150.
                        control: Dpp16Control::RowShare(0),
                        fetch_inactive: false,
                        bound_control: false,
                        row_mask: 0xf,
                        bank_mask: 0xf,
                    },
                }),
            },
        }]
    );

    // v_mov_b32_dpp v0, v1 row_xmask:15 row_mask:0xf bank_mask:0xf
    // 7E0002FA FF016F01
    let row_xmask = [0x7e00_02fa_u32, 0xff01_6f01_u32];
    let bytes: Vec<u8> = row_xmask
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Dpp(DppSource {
                    register: 1,
                    kind: DppKind::Dpp16 {
                        // LLVM gfx1030 assembles row_xmask:15 to 0x16F.
                        control: Dpp16Control::RowXMask(15),
                        fetch_inactive: false,
                        bound_control: false,
                        row_mask: 0xf,
                        bank_mask: 0xf,
                    },
                }),
            },
        }]
    );
}

const DPP_REGISTER_ONLY_FORMS: [(&str, VectorAluOp, u32, u32); 6] = [
    (
        "v_lshrrev_b32",
        VectorAluOp::LshrrevB32,
        0x2c06_0afa,
        0x2c06_0aea,
    ),
    (
        "v_ashrrev_i32",
        VectorAluOp::AshrrevI32,
        0x3006_0afa,
        0x3006_0aea,
    ),
    (
        "v_lshlrev_b32",
        VectorAluOp::LshlrevB32,
        0x3406_0afa,
        0x3406_0aea,
    ),
    ("v_and_b32", VectorAluOp::AndB32, 0x3606_0afa, 0x3606_0aea),
    ("v_or_b32", VectorAluOp::OrB32, 0x3806_0afa, 0x3806_0aea),
    ("v_xor_b32", VectorAluOp::XorB32, 0x3a06_0afa, 0x3a06_0aea),
];

/// The six VOP2 register-only shift and logic forms admit DPP because the
/// extension itself supplies the VGPR. All words below come from llvm-mc
/// for gfx1030, with the expected fields derived from Tables 90–92.
#[test]
fn decodes_dpp_on_register_only_vop2_forms() {
    for (_, op, dpp16, dpp8) in DPP_REGISTER_ONLY_FORMS {
        // v_*_dpp v3, v4, v5 quad_perm:[1,0,3,2] row_mask:0x9
        // bank_mask:0x6 bound_ctrl:1 fi:1
        // v_*_dpp v3, v4, v5 dpp8:[1,0,3,2,5,4,7,6] fi:1
        for (words, kind) in [
            (
                [dpp16, 0x960c_b104],
                DppKind::Dpp16 {
                    control: Dpp16Control::QuadPerm([1, 0, 3, 2]),
                    fetch_inactive: true,
                    bound_control: true,
                    row_mask: 9,
                    bank_mask: 6,
                },
            ),
            (
                [dpp8, 0xde54_c104],
                DppKind::Dpp8 {
                    lane_select: [1, 0, 3, 2, 5, 4, 7, 6],
                    fetch_inactive: true,
                },
            ),
        ] {
            let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            assert_eq!(
                decode(Architecture::Gfx1030, &bytes).unwrap(),
                vec![DecodedInstruction {
                    offset: 0,
                    byte_len: 8,
                    instruction: Instruction::VectorAlu {
                        op,
                        dst: 3,
                        src0: VectorSource::Dpp(DppSource { register: 4, kind }),
                        src1: 5,
                    },
                }]
            );
            assert_eq!(xenora_ref::decode(&bytes).unwrap_err().offset, 0);
        }
        // Phoenix V13 admits mixed inline integer operands.
        let direct_inline = (dpp16 & !0x1ff) | 129;
        assert_eq!(
            decode(Architecture::Gfx1030, &direct_inline.to_le_bytes()).unwrap(),
            vec![DecodedInstruction {
                offset: 0,
                byte_len: 4,
                instruction: Instruction::VectorAlu {
                    op,
                    dst: 3,
                    src0: VectorSource::Immediate(1),
                    src1: 5,
                },
            }]
        );
    }
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn assembles_dpp_register_only_vop2_forms_against_llvm() {
    let mut assembly = String::new();
    let mut expected = Vec::new();
    for (name, _, dpp16, dpp8) in DPP_REGISTER_ONLY_FORMS {
        assembly.push_str(&format!(
            "{name}_dpp v3, v4, v5 quad_perm:[1,0,3,2] row_mask:0x9 bank_mask:0x6 bound_ctrl:1 fi:1\n\
             {name}_dpp v3, v4, v5 dpp8:[1,0,3,2,5,4,7,6] fi:1\n"
        ));
        expected.push([dpp16, 0x960c_b104]);
        expected.push([dpp8, 0xde54_c104]);
    }
    let output = llvm_mc(&[], assembly.as_bytes());
    assert_llvm_success(&output);
    let listing = String::from_utf8(output.stdout).unwrap();
    let encodings: Vec<_> = listing
        .lines()
        .filter_map(|line| line.split_once("; encoding: ["))
        .collect();
    assert_eq!(encodings.len(), expected.len());
    for ((assembly, actual), words) in encodings.into_iter().zip(expected) {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(encoding_bytes(actual), bytes);
        let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].instruction.to_string(), assembly.trim());
    }
}

/// LLVM's public AMDGPU modifier syntax documents these two controls; run its
/// gfx1030 assembler for every row-local selector in each range.
#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn assembles_dpp_row_share_and_xmask_against_llvm() {
    for (modifier, base) in [("row_share", 0x150_u32), ("row_xmask", 0x160_u32)] {
        let mut assembly = String::new();
        for selector in 0..=15 {
            assembly.push_str(&format!(
                "v_mov_b32_dpp v0, v1 {modifier}:{selector} row_mask:0xf bank_mask:0xf\n"
            ));
        }
        let output = llvm_mc(&[], assembly.as_bytes());
        assert_llvm_success(&output);
        let listing = String::from_utf8(output.stdout).unwrap();
        let encodings: Vec<_> = listing
            .lines()
            .filter_map(|line| line.split_once("; encoding: ["))
            .collect();
        assert_eq!(encodings.len(), 16);
        for (selector, (assembly, encoding)) in encodings.into_iter().enumerate() {
            let words = [
                0x7e00_02fa_u32,
                0xff00_0001 | ((base + selector as u32) << 8),
            ];
            let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            assert_eq!(encoding_bytes(encoding), bytes);
            let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
            assert_eq!(decoded.len(), 1);
            assert_eq!(decoded[0].instruction.to_string(), assembly.trim());
        }
    }
}

/// Values AMD's guide reserves rather than defines.
#[test]
fn rejects_reserved_dpp_control_values() {
    let cases: &[(&[u32], &str)] = &[
        // Table 91 marks 0x100 DPP_UNUSED.
        (&[0x7e00_02fa, 0x0001_0001], "reserved DPP16 control value"),
        // Table 91 lists nothing at 0x110, 0x120 or 0x130-0x13F.
        (&[0x7e00_02fa, 0x0001_1001], "reserved DPP16 control value"),
        (&[0x7e00_02fa, 0x0001_2001], "reserved DPP16 control value"),
        (&[0x7e00_02fa, 0x0001_3001], "reserved DPP16 control value"),
        // 0x142 and 0x143 are the row broadcasts of an earlier target, and
        // Table 91 stops at 0x141 before them.
        (&[0x7e00_02fa, 0x0001_4201], "reserved DPP16 control value"),
        (&[0x7e00_02fa, 0x0001_4301], "reserved DPP16 control value"),
        // Table 91 leaves 0x144-0x14F unlisted and ends at 0x16F.
        (&[0x7e00_02fa, 0x0001_4401], "reserved DPP16 control value"),
        (&[0x7e00_02fa, 0x0001_ff01], "reserved DPP16 control value"),
        // Table 90 leaves bit 49 unassigned (control-dword bit 17).
        (&[0x7e00_02fa, 0xff02_b101], "reserved DPP16 control bit"),
        // Table 90 puts SRC0_NEG, SRC0_ABS, SRC1_NEG and SRC1_ABS at control
        // bits 20-23; a VOP1 or VOP2 source has nowhere to carry them.
        (
            &[0x7e00_02fa, 0xff10_b101],
            "DPP16 source modifiers are unsupported",
        ),
        (
            &[0x7e00_02fa, 0xff20_b101],
            "DPP16 source modifiers are unsupported",
        ),
        (
            &[0x7e00_02fa, 0xff40_b101],
            "DPP16 source modifiers are unsupported",
        ),
        (
            &[0x7e00_02fa, 0xff80_b101],
            "DPP16 source modifiers are unsupported",
        ),
        // The pinned XML has no VOPC DPP form; llvm-mc rejects this word.
        (&[0x7d84_04fa, 0], "DPP is not available on a VOPC source"),
    ];
    for (words, message) in cases {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
        assert_eq!(error.offset, 0, "{words:?}");
        assert_eq!(
            xenora_ref::decode(&bytes).unwrap_err().offset,
            0,
            "{words:?}"
        );
        let DecodeErrorKind::UnsupportedForm { detail, .. } = &error.kind else {
            panic!("{words:?} decoded to {:?}", error.kind);
        };
        assert_eq!(detail, message, "{words:?}");
    }
}

#[test]
fn decodes_image_sample_lz_and_rejects_malformed_variants() {
    // image_sample_lz v[4:7], v[2:3], s[0:7], s[8:11] dmask:0xf dim:SQ_RSRC_IMG_2D
    // bytes: [0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00]
    let words = [0xf09c_0f08_u32, 0x0040_0402_u32];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();

    let decoded = decode(Architecture::Gfx1030, &bytes).expect("decode image_sample_lz");
    assert_eq!(decoded.len(), 1);
    assert_eq!(
        decoded[0],
        DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::ImageSampleLz {
                dst: 4,
                coord: 2,
                resource: 0,
                sampler: 8,
                dmask: 0xf,
            },
        }
    );

    // A nonzero DMASK below 0xf selects a single component (guide Table 41).
    let single = [0xf09c_0108_u32, 0x0040_0402_u32];
    let single_bytes: Vec<u8> = single.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &single_bytes).expect("decode image_sample_lz dmask:0x1")[0]
            .instruction,
        Instruction::ImageSampleLz {
            dst: 4,
            coord: 2,
            resource: 0,
            sampler: 8,
            dmask: 0x1,
        }
    );

    // image_sample_l carries an explicit LOD in a third address VGPR.
    let sample_l = [0xf090_0f08_u32, 0x0040_0402_u32];
    let sample_l_bytes: Vec<u8> = sample_l.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &sample_l_bytes).expect("decode image_sample_l")[0]
            .instruction,
        Instruction::ImageSampleL {
            dst: 4,
            coord: 2,
            resource: 0,
            sampler: 8,
            dmask: 0xf,
        }
    );

    // Negative tests:
    // 1. Truncated (less than 8 bytes)
    assert!(matches!(
        decode(Architecture::Gfx1030, &bytes[..4]).unwrap_err().kind,
        DecodeErrorKind::Truncated {
            needed: 8,
            available: 4
        }
    ));

    // 2. Unsupported dim (dim != 1, e.g. dim = 0, bit 3 clear)
    let bad_dim = [0xf09c_0f00_u32, 0x0040_0402_u32];
    let bad_dim_bytes: Vec<u8> = bad_dim.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(matches!(
        decode(Architecture::Gfx1030, &bad_dim_bytes)
            .unwrap_err()
            .kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_sample_lz",
            ..
        }
    ));

    // 3. Unsupported dmask (dmask = 0 selects no component)
    let bad_dmask = [0xf09c_0008_u32, 0x0040_0402_u32];
    let bad_dmask_bytes: Vec<u8> = bad_dmask.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(matches!(
        decode(Architecture::Gfx1030, &bad_dmask_bytes)
            .unwrap_err()
            .kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_sample_lz",
            ..
        }
    ));

    // 4. Modifiers set (e.g. A16 bit 30 set in second word)
    let bad_a16 = [0xf09c_0f08_u32, 0x4040_0402_u32];
    let bad_a16_bytes: Vec<u8> = bad_a16.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(matches!(
        decode(Architecture::Gfx1030, &bad_a16_bytes)
            .unwrap_err()
            .kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_sample_lz",
            ..
        }
    ));

    // 5. Out of range SGPR for resource (resource > 98)
    // 25 << 16 * 4 = 100 > 98
    let bad_res = [0xf09c_0f08_u32, 0x0059_0402_u32];
    let bad_res_bytes: Vec<u8> = bad_res.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(matches!(
        decode(Architecture::Gfx1030, &bad_res_bytes)
            .unwrap_err()
            .kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_sample_lz",
            ..
        }
    ));
}

#[test]
fn decodes_image_gather4_and_rejects_multi_component_dmask() {
    // image_gather4 v[4:7], v[2:3], s[0:7], s[8:11] dmask:0x1 dim:SQ_RSRC_IMG_2D
    // Opcode 64 sets the opcode bit at instruction bit 24, hence the f1 byte.
    let words = [0xf100_0108_u32, 0x0040_0402_u32];
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode(Architecture::Gfx1030, &bytes).expect("decode image_gather4");
    assert_eq!(decoded.len(), 1);
    assert_eq!(
        decoded[0].instruction,
        Instruction::ImageGather4 {
            dst: 4,
            coord: 2,
            resource: 0,
            sampler: 8,
            dmask: 0x1,
        }
    );
    assert_eq!(
        decoded[0].instruction.to_string(),
        "image_gather4 v[4:7], v[2:3], s[0:7], s[8:11] dmask:0x1 dim:SQ_RSRC_IMG_2D"
    );

    for first in [0xf100_0308_u32, 0xf100_0f08_u32] {
        let bytes: Vec<u8> = [first, 0x0040_0402]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
        assert!(matches!(
            error.kind,
            DecodeErrorKind::UnsupportedForm {
                mnemonic: "image_gather4",
                ..
            }
        ));
    }

    // Gather always writes four positions, so v253..v256 is outside the file.
    let bytes: Vec<u8> = [0xf100_0108_u32, 0x0040_fd02]
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
    assert!(matches!(
        error.kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_gather4",
            ..
        }
    ));
}

#[test]
fn decodes_image_get_resinfo_and_rejects_partial_dmask() {
    // image_get_resinfo v[5:8], v1, s[8:15] dmask:0xf dim:SQ_RSRC_IMG_2D unorm
    let words = [0xf038_1f08_u32, 0x0002_0501_u32];
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode(Architecture::Gfx1030, &bytes).expect("decode image_get_resinfo");
    assert_eq!(decoded.len(), 1);
    assert_eq!(
        decoded[0].instruction,
        Instruction::ImageGetResInfo {
            dst: 5,
            coord: 1,
            resource: 8,
            dmask: 0xf,
        }
    );
    assert_eq!(
        decoded[0].instruction.to_string(),
        "image_get_resinfo v[5:8], v1, s[8:15] dmask:0xf dim:SQ_RSRC_IMG_2D unorm"
    );

    let partial = [0xf038_1108_u32, 0x0002_0501_u32];
    let partial_bytes: Vec<u8> = partial.iter().flat_map(|word| word.to_le_bytes()).collect();
    let error = decode(Architecture::Gfx1030, &partial_bytes).unwrap_err();
    assert!(matches!(
        error.kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "image_get_resinfo",
            ..
        }
    ));
}

#[test]
fn rejects_targets_at_eof_or_inside_a_literal() {
    for (words, target) in [
        ([0xbf82_0002u32, 0x7e04_02ff, 0x1234_5678], 12),
        ([0xbf84_0001u32, 0x7e04_02ff, 0x1234_5678], 8),
    ] {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(
            decode(Architecture::Gfx1030, &bytes).unwrap_err(),
            DecodeError {
                offset: 0,
                kind: DecodeErrorKind::InvalidBranchTarget { target },
            }
        );
    }
}

#[test]
fn accepts_zero_displacement_to_the_following_instruction() {
    let bytes = [0, 0, 0x82, 0xbf, 0, 0, 0x81, 0xbf];
    let instructions = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(
        instructions[0].instruction,
        Instruction::Branch { target: 4 }
    );
}

#[test]
fn scalar_sources_keep_literal_width_and_register_class() {
    // s_mov_b32 s10, 0x11223344 and s_cmp_eq_u32 s10, 0x11223344.
    let words = [0xbe8a_03ffu32, 0x1122_3344, 0xbf06_ff0a, 0x1122_3344];
    let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(decoded[0].byte_len, 8);
    assert_eq!(decoded[1].offset, 8);
    assert_eq!(decoded[1].byte_len, 8);
    assert_eq!(
        decoded[1].instruction.to_string(),
        "s_cmp_eq_u32 s10, 0x11223344"
    );
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes[..12]).unwrap_err(),
        DecodeError {
            offset: 8,
            kind: DecodeErrorKind::Truncated {
                needed: 8,
                available: 4
            },
        }
    );
}

fn reference_source(vector: VectorSource) -> Source {
    match vector {
        VectorSource::Register(reg) => Source::Register(reg),
        VectorSource::Immediate(bits) => Source::Immediate(bits),
        VectorSource::Scalar(_) => unreachable!("mapped to Op::MoveScalar"),
        VectorSource::Dpp(_) => panic!("DPP source has no reference Op representation"),
    }
}

fn reference_scalar(scalar: ScalarSource) -> Source {
    match scalar {
        ScalarSource::Register(reg) => Source::Register(reg),
        ScalarSource::Immediate(bits) => Source::Immediate(bits),
    }
}

fn reference_comparison(op: VectorCompareOp) -> Comparison {
    if op.semantics().signedness == Signedness::Float {
        // VOPC binary32 compares (#786): the opcode is the Table 61 offset.
        return Comparison {
            offset: op.semantics().opcode as u8,
            signed: false,
        };
    }
    Comparison {
        offset: match op.relation() {
            CompareRelation::Less => 1,
            CompareRelation::Equal => 2,
            CompareRelation::LessOrEqual => 3,
            CompareRelation::Greater => 4,
            CompareRelation::NotEqual => 5,
            CompareRelation::GreaterOrEqual => 6,
            CompareRelation::False => 0,
            CompareRelation::True => 7,
            relation => panic!("integer compare with float relation {relation:?}"),
        },
        signed: op.signed(),
    }
}

fn reference_vector_integer(op: VectorAluOp) -> VectorInteger {
    match op {
        VectorAluOp::CndmaskB32 => VectorInteger::Select,
        VectorAluOp::AddCoCiU32 => VectorInteger::AddCarry,
        VectorAluOp::SubCoCiU32 => VectorInteger::SubtractBorrow { reversed: false },
        VectorAluOp::SubrevCoCiU32 => VectorInteger::SubtractBorrow { reversed: true },
        VectorAluOp::MulI32I24 => VectorInteger::Multiply24 { signed: true },
        VectorAluOp::MulHiI32I24 => VectorInteger::MultiplyHigh24 { signed: true },
        VectorAluOp::MulU32U24 => VectorInteger::Multiply24 { signed: false },
        VectorAluOp::MulHiU32U24 => VectorInteger::MultiplyHigh24 { signed: false },
        VectorAluOp::MinI32 => VectorInteger::Minimum { signed: true },
        VectorAluOp::MaxI32 => VectorInteger::Maximum { signed: true },
        VectorAluOp::MinU32 => VectorInteger::Minimum { signed: false },
        VectorAluOp::MaxU32 => VectorInteger::Maximum { signed: false },
        VectorAluOp::XnorB32 => VectorInteger::Xnor,
        VectorAluOp::AddNcU32 => VectorInteger::Add,
        VectorAluOp::SubNcU32 => VectorInteger::Subtract,
        VectorAluOp::SubrevNcU32 => VectorInteger::SubtractReverse,
        _ => panic!("{op:?} decodes only with a VGPR SRC0 (operand rule vop2_vgpr2)"),
    }
}

fn reference_typed_conversion(format: TypedBufferFormat) -> TypedBufferConversion {
    use TypedBufferFormat::*;
    match format {
        Uint32 | Sint32 | Float32 | Uint32x2 | Sint32x2 | Float32x2 | Uint32x4 | Sint32x4
        | Float32x4 => TypedBufferConversion::Identity,
        Unorm8x4 => TypedBufferConversion::Unorm8,
        Snorm8x4 => TypedBufferConversion::Snorm8,
        Unorm16x2 | Unorm16x4 => TypedBufferConversion::Unorm16,
        Snorm16x2 | Snorm16x4 => TypedBufferConversion::Snorm16,
    }
}

fn reference_op(instruction: Instruction) -> Op {
    match instruction {
        Instruction::BufferLoad {
            data,
            index,
            resource,
            width,
        } => Op::Load {
            data,
            index,
            resource,
            width: match width {
                BufferLoadWidth::U8 => RefLoadWidth::U8,
                BufferLoadWidth::S8 => RefLoadWidth::S8,
                BufferLoadWidth::U16 => RefLoadWidth::U16,
                BufferLoadWidth::S16 => RefLoadWidth::S16,
                BufferLoadWidth::Dword => RefLoadWidth::Dword,
                BufferLoadWidth::Dwordx2 => RefLoadWidth::Dwordx2,
                BufferLoadWidth::Dwordx4 => RefLoadWidth::Dwordx4,
            },
        },
        Instruction::BufferStore {
            data,
            index,
            resource,
            width,
        } => Op::Store {
            data,
            index,
            resource,
            width: match width {
                BufferStoreWidth::Byte => RefStoreWidth::Byte,
                BufferStoreWidth::Short => RefStoreWidth::Short,
                BufferStoreWidth::Dword => RefStoreWidth::Dword,
                BufferStoreWidth::Dwordx2 => RefStoreWidth::Dwordx2,
                BufferStoreWidth::Dwordx4 => RefStoreWidth::Dwordx4,
            },
        },
        Instruction::TypedBufferLoad {
            data,
            index,
            resource,
            width,
            format,
        } => Op::TypedLoad {
            data,
            index,
            resource,
            components: width.components(),
            memory_words: format.memory_words(),
            conversion: reference_typed_conversion(format),
        },
        Instruction::TypedBufferStore {
            data,
            index,
            resource,
            width,
            format,
        } => Op::TypedStore {
            data,
            index,
            resource,
            components: width.components(),
            memory_words: format.memory_words(),
            conversion: reference_typed_conversion(format),
        },
        Instruction::BufferAtomicAdd {
            data,
            index,
            resource,
            returning,
        } => Op::AtomicAdd {
            data,
            index,
            resource,
            returning,
        },
        Instruction::BufferAtomicCmpSwap {
            data,
            index,
            resource,
            returning,
        } => Op::AtomicCmpSwap {
            data,
            index,
            resource,
            returning,
        },
        Instruction::DataShareWrite {
            addr,
            data0,
            offset,
        } => Op::DataShareWrite {
            addr,
            data0,
            offset,
        },
        Instruction::DataShareSwizzle { dst, data, pattern } => {
            Op::DataShareSwizzle { dst, data, pattern }
        }
        Instruction::DataSharePermute {
            dst,
            addr,
            data0,
            offset,
            scatter,
        } => Op::DataSharePermute {
            dst,
            addr,
            data0,
            offset,
            scatter,
        },
        Instruction::DataShareWriteAddTid { data0, offset } => {
            Op::DataShareWriteAddTid { data0, offset }
        }
        Instruction::DataShareReadAddTid { dst, offset } => Op::DataShareReadAddTid { dst, offset },
        Instruction::DataShareWriteNarrow {
            addr,
            data0,
            offset,
            width,
        } => {
            let width = match width {
                xenora_isa::DataShareWriteWidth::Byte => xenora_ref::DataShareWriteWidth::Byte,
                xenora_isa::DataShareWriteWidth::Halfword => {
                    xenora_ref::DataShareWriteWidth::Halfword
                }
            };
            Op::DataShareWriteNarrow {
                addr,
                data0,
                offset,
                width,
            }
        }
        Instruction::DataShareWriteD16High {
            addr,
            data0,
            offset,
            width,
        } => Op::DataShareWriteD16High {
            addr,
            data0,
            offset,
            width: match width {
                xenora_isa::DataShareWriteWidth::Byte => xenora_ref::DataShareWriteWidth::Byte,
                xenora_isa::DataShareWriteWidth::Halfword => {
                    xenora_ref::DataShareWriteWidth::Halfword
                }
            },
        },
        Instruction::DataShareWriteWide {
            addr,
            data0,
            offset,
            width,
        } => Op::DataShareWriteWide {
            addr,
            data0,
            offset,
            dwords: width.dwords(),
        },
        Instruction::DataShareReadWide {
            dst,
            addr,
            offset,
            width,
        } => Op::DataShareReadWide {
            dst,
            addr,
            offset,
            dwords: width.dwords(),
        },
        Instruction::DataShareWrite2Wide {
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride,
        } => Op::DataShareWrite2Wide {
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride_bytes: stride.qword_byte_offset(1) as u16,
        },
        Instruction::DataShareRead2Wide {
            dst,
            addr,
            offset0,
            offset1,
            stride,
        } => Op::DataShareRead2Wide {
            dst,
            addr,
            offset0,
            offset1,
            stride_bytes: stride.qword_byte_offset(1) as u16,
        },
        Instruction::DataShareWrite2 {
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride,
        } => Op::DataShareWrite2 {
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride_bytes: stride.byte_offset(1),
        },
        Instruction::DataShareAtomicExchange2 {
            dst,
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride,
        } => Op::DataShareAtomicExchange2 {
            dst,
            addr,
            data0,
            data1,
            offset0,
            offset1,
            stride_bytes: stride.byte_offset(1),
        },
        Instruction::DataShareRead { dst, addr, offset } => Op::DataShareRead { dst, addr, offset },
        Instruction::DataShareReadNarrow {
            dst,
            addr,
            offset,
            width,
        } => {
            let width = match width {
                xenora_isa::DataShareReadWidth::I8 => xenora_ref::DataShareReadWidth::I8,
                xenora_isa::DataShareReadWidth::U8 => xenora_ref::DataShareReadWidth::U8,
                xenora_isa::DataShareReadWidth::I16 => xenora_ref::DataShareReadWidth::I16,
                xenora_isa::DataShareReadWidth::U16 => xenora_ref::DataShareReadWidth::U16,
            };
            Op::DataShareReadNarrow {
                dst,
                addr,
                offset,
                width,
            }
        }
        Instruction::DataShareReadD16 {
            dst,
            addr,
            offset,
            width,
            high,
        } => Op::DataShareReadD16 {
            dst,
            addr,
            offset,
            width: match width {
                xenora_isa::DataShareD16ReadWidth::I8 => xenora_ref::DataShareReadWidth::I8,
                xenora_isa::DataShareD16ReadWidth::U8 => xenora_ref::DataShareReadWidth::U8,
                xenora_isa::DataShareD16ReadWidth::U16 => xenora_ref::DataShareReadWidth::U16,
            },
            high,
        },
        Instruction::DataShareRead2 {
            dst,
            addr,
            offset0,
            offset1,
            stride,
        } => Op::DataShareRead2 {
            dst,
            addr,
            offset0,
            offset1,
            stride_bytes: stride.byte_offset(1),
        },
        Instruction::DataShareAtomicAdd {
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicAdd {
            addr,
            data0,
            offset,
        },
        Instruction::DataShareAtomicAddF32 {
            dst,
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicAddF32 {
            dst,
            addr,
            data0,
            offset,
        },
        Instruction::DataShareAtomicBitwise {
            op,
            dst,
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicBitwise {
            op: match op {
                xenora_isa::DataShareBitwiseOp::And => xenora_ref::DataShareBitwiseOp::And,
                xenora_isa::DataShareBitwiseOp::Or => xenora_ref::DataShareBitwiseOp::Or,
                xenora_isa::DataShareBitwiseOp::Xor => xenora_ref::DataShareBitwiseOp::Xor,
            },
            dst,
            addr,
            data0,
            offset,
        },
        Instruction::DataShareAtomicMinMax {
            op,
            dst,
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicMinMax {
            op: match op {
                xenora_isa::DataShareMinMaxOp::MinI32 => xenora_ref::DataShareMinMaxOp::MinI32,
                xenora_isa::DataShareMinMaxOp::MaxI32 => xenora_ref::DataShareMinMaxOp::MaxI32,
                xenora_isa::DataShareMinMaxOp::MinU32 => xenora_ref::DataShareMinMaxOp::MinU32,
                xenora_isa::DataShareMinMaxOp::MaxU32 => xenora_ref::DataShareMinMaxOp::MaxU32,
            },
            dst,
            addr,
            data0,
            offset,
        },
        Instruction::DataShareAtomicArithmetic {
            op,
            dst,
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicArithmetic {
            op: match op {
                xenora_isa::DataShareArithmeticOp::Sub => xenora_ref::DataShareArithmeticOp::Sub,
                xenora_isa::DataShareArithmeticOp::Rsub => xenora_ref::DataShareArithmeticOp::Rsub,
                xenora_isa::DataShareArithmeticOp::Inc => xenora_ref::DataShareArithmeticOp::Inc,
                xenora_isa::DataShareArithmeticOp::Dec => xenora_ref::DataShareArithmeticOp::Dec,
            },
            dst,
            addr,
            data0,
            offset,
        },
        Instruction::DataShareAtomicExchange {
            op,
            dst,
            addr,
            data0,
            data1,
            offset,
        } => Op::DataShareAtomicExchange {
            op: match op {
                xenora_isa::DataShareExchangeOp::MaskedOr => {
                    xenora_ref::DataShareExchangeOp::MaskedOr
                }
                xenora_isa::DataShareExchangeOp::CompareStore => {
                    xenora_ref::DataShareExchangeOp::CompareStore
                }
                xenora_isa::DataShareExchangeOp::CompareStoreF32 => {
                    xenora_ref::DataShareExchangeOp::CompareStoreF32
                }
                xenora_isa::DataShareExchangeOp::Exchange => {
                    xenora_ref::DataShareExchangeOp::Exchange
                }
            },
            dst,
            addr,
            data0,
            data1,
            offset,
        },
        Instruction::DataShareAtomicAddReturn {
            dst,
            addr,
            data0,
            offset,
        } => Op::DataShareAtomicAddReturn {
            dst,
            addr,
            data0,
            offset,
        },
        Instruction::Barrier => Op::Barrier,
        Instruction::WaitLoad => Op::WaitRead,
        Instruction::WaitScalarLoad => Op::WaitScalar,
        Instruction::ScalarBufferLoad {
            dst,
            resource,
            offset,
            soffset,
            dwords,
        } => Op::ScalarLoad {
            data: dst,
            resource,
            offset,
            register: soffset,
            dwords,
        },
        Instruction::ScalarMemoryLoad { .. } => {
            unreachable!("the compute reference has no scalar-address memory model")
        }
        Instruction::WaitStore => Op::WaitWrite,
        Instruction::MoveB32 {
            dst,
            src: VectorSource::Scalar(src),
        } => Op::MoveScalar(dst, src),
        Instruction::MoveB32 { dst, src } => Op::Move(dst, reference_source(src)),
        Instruction::VectorUnary { op, dst, src } => Op::VectorUnary(
            match op {
                VectorUnaryOp::NotB32 => VectorUnary::Not,
                VectorUnaryOp::BfrevB32 => VectorUnary::ReverseBits,
                VectorUnaryOp::FfbhU32 => VectorUnary::FindFirstOneFromMsb,
                VectorUnaryOp::FfblB32 => VectorUnary::FindFirstOneFromLsb,
                VectorUnaryOp::FfbhI32 => VectorUnary::FindSignChange,
                VectorUnaryOp::TruncF32 => VectorUnary::Truncate,
                VectorUnaryOp::CeilF32 => VectorUnary::Ceiling,
                VectorUnaryOp::RndneF32 => VectorUnary::RoundNearestEven,
                VectorUnaryOp::FloorF32 => VectorUnary::Floor,
                VectorUnaryOp::CvtF32I32 => VectorUnary::ConvertI32ToF32,
                VectorUnaryOp::CvtF32U32 => VectorUnary::ConvertU32ToF32,
                VectorUnaryOp::CvtF32Ubyte0 => VectorUnary::ConvertUbyteToF32(0),
                VectorUnaryOp::CvtF32Ubyte1 => VectorUnary::ConvertUbyteToF32(1),
                VectorUnaryOp::CvtF32Ubyte2 => VectorUnary::ConvertUbyteToF32(2),
                VectorUnaryOp::CvtF32Ubyte3 => VectorUnary::ConvertUbyteToF32(3),
                VectorUnaryOp::ConvertF16ToF32 => VectorUnary::ConvertF16ToF32,
                VectorUnaryOp::ConvertF32ToF16 => VectorUnary::ConvertF32ToF16,
                VectorUnaryOp::ConvertU16ToF16 => VectorUnary::ConvertU16ToF16,
                VectorUnaryOp::ConvertI16ToF16 => VectorUnary::ConvertI16ToF16,
                VectorUnaryOp::ConvertF16ToU16 => VectorUnary::ConvertF16ToU16,
                VectorUnaryOp::ConvertF16ToI16 => VectorUnary::ConvertF16ToI16,
                VectorUnaryOp::ConvertF32ToU32 => VectorUnary::ConvertF32ToU32,
                VectorUnaryOp::ConvertF32ToI32 => VectorUnary::ConvertF32ToI32,
                VectorUnaryOp::ConvertRpiF32ToI32 => VectorUnary::ConvertRpiF32ToI32,
                VectorUnaryOp::ConvertFlrF32ToI32 => VectorUnary::ConvertFlrF32ToI32,
                VectorUnaryOp::ConvertI4ToF32 => VectorUnary::ConvertI4ToF32,
                VectorUnaryOp::TruncateF16 => VectorUnary::TruncateF16,
                VectorUnaryOp::FloorF16 => VectorUnary::FloorF16,
                VectorUnaryOp::CeilingF16 => VectorUnary::CeilingF16,
                VectorUnaryOp::RoundNearestEvenF16 => VectorUnary::RoundNearestEvenF16,
                VectorUnaryOp::SatPackU8I16 => VectorUnary::SatPackU8I16,
                VectorUnaryOp::FractF16 => VectorUnary::FractF16,
                VectorUnaryOp::FrexpMantF16 => VectorUnary::FrexpMantF16,
                VectorUnaryOp::FrexpExpI16F16 => VectorUnary::FrexpExpI16F16,
                VectorUnaryOp::FractF32 => VectorUnary::FractF32,
                VectorUnaryOp::FrexpMantF32 => VectorUnary::FrexpMantF32,
                VectorUnaryOp::FrexpExpI32F32 => VectorUnary::FrexpExpI32F32,
            },
            dst,
            match src {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorUnaryVop3 { op, dst, src } => Op::VectorUnary(
            match op {
                VectorUnaryVop3Op::CvtF32I32 => VectorUnary::ConvertI32ToF32,
                VectorUnaryVop3Op::CvtF32U32 => VectorUnary::ConvertU32ToF32,
                VectorUnaryVop3Op::CvtF32Ubyte0 => VectorUnary::ConvertUbyteToF32(0),
                VectorUnaryVop3Op::CvtF32Ubyte1 => VectorUnary::ConvertUbyteToF32(1),
                VectorUnaryVop3Op::CvtF32Ubyte2 => VectorUnary::ConvertUbyteToF32(2),
                VectorUnaryVop3Op::CvtF32Ubyte3 => VectorUnary::ConvertUbyteToF32(3),
                VectorUnaryVop3Op::TruncF32 => VectorUnary::Truncate,
                VectorUnaryVop3Op::CeilF32 => VectorUnary::Ceiling,
                VectorUnaryVop3Op::RndneF32 => VectorUnary::RoundNearestEven,
                VectorUnaryVop3Op::FloorF32 => VectorUnary::Floor,
                VectorUnaryVop3Op::NotB32 => VectorUnary::Not,
                VectorUnaryVop3Op::BfrevB32 => VectorUnary::ReverseBits,
                VectorUnaryVop3Op::FfbhU32 => VectorUnary::FindFirstOneFromMsb,
                VectorUnaryVop3Op::FfblB32 => VectorUnary::FindFirstOneFromLsb,
                VectorUnaryVop3Op::FfbhI32 => VectorUnary::FindSignChange,
                VectorUnaryVop3Op::ConvertF16ToF32 => VectorUnary::ConvertF16ToF32,
                VectorUnaryVop3Op::ConvertF32ToF16 => VectorUnary::ConvertF32ToF16,
                VectorUnaryVop3Op::ConvertU16ToF16 => VectorUnary::ConvertU16ToF16,
                VectorUnaryVop3Op::ConvertI16ToF16 => VectorUnary::ConvertI16ToF16,
                VectorUnaryVop3Op::ConvertF16ToU16 => VectorUnary::ConvertF16ToU16,
                VectorUnaryVop3Op::ConvertF16ToI16 => VectorUnary::ConvertF16ToI16,
                VectorUnaryVop3Op::FrexpMantF16 => VectorUnary::FrexpMantF16,
                VectorUnaryVop3Op::FrexpExpI16F16 => VectorUnary::FrexpExpI16F16,
                VectorUnaryVop3Op::FloorF16 => VectorUnary::FloorF16,
                VectorUnaryVop3Op::CeilingF16 => VectorUnary::CeilingF16,
                VectorUnaryVop3Op::TruncateF16 => VectorUnary::TruncateF16,
                VectorUnaryVop3Op::RoundNearestEvenF16 => VectorUnary::RoundNearestEvenF16,
                VectorUnaryVop3Op::FractF16 => VectorUnary::FractF16,
                VectorUnaryVop3Op::ConvertRpiF32ToI32 => VectorUnary::ConvertRpiF32ToI32,
                VectorUnaryVop3Op::ConvertFlrF32ToI32 => VectorUnary::ConvertFlrF32ToI32,
            },
            dst,
            CompareSource::Vector(src),
        ),
        Instruction::VectorIntegerTernaryVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
        } => Op::VectorIntegerTernary(
            match op {
                VectorIntegerTernaryVop3Op::BfeU32 => VectorIntegerTernary::BfeU32,
                VectorIntegerTernaryVop3Op::BfeI32 => VectorIntegerTernary::BfeI32,
                VectorIntegerTernaryVop3Op::BfiB32 => VectorIntegerTernary::BfiB32,
                VectorIntegerTernaryVop3Op::LshlAddU32 => VectorIntegerTernary::LshlAddU32,
                VectorIntegerTernaryVop3Op::AddLshlU32 => VectorIntegerTernary::AddLshlU32,
                VectorIntegerTernaryVop3Op::Add3U32 => VectorIntegerTernary::Add3U32,
                VectorIntegerTernaryVop3Op::LshlOrB32 => VectorIntegerTernary::LshlOrB32,
                VectorIntegerTernaryVop3Op::AndOrB32 => VectorIntegerTernary::AndOrB32,
                VectorIntegerTernaryVop3Op::Or3B32 => VectorIntegerTernary::Or3B32,
                VectorIntegerTernaryVop3Op::AlignBitB32 => VectorIntegerTernary::AlignBitB32,
                VectorIntegerTernaryVop3Op::AlignByteB32 => VectorIntegerTernary::AlignByteB32,
                VectorIntegerTernaryVop3Op::Min3I32 => VectorIntegerTernary::Min3I32,
                VectorIntegerTernaryVop3Op::Min3U32 => VectorIntegerTernary::Min3U32,
                VectorIntegerTernaryVop3Op::Max3I32 => VectorIntegerTernary::Max3I32,
                VectorIntegerTernaryVop3Op::Max3U32 => VectorIntegerTernary::Max3U32,
                VectorIntegerTernaryVop3Op::Med3I32 => VectorIntegerTernary::Med3I32,
                VectorIntegerTernaryVop3Op::Med3U32 => VectorIntegerTernary::Med3U32,
            },
            dst,
            src0,
            src1,
            src2,
        ),
        Instruction::VectorSwap { dst, src, .. } => Op::Swap(dst, src),
        Instruction::ScalarAlu {
            op,
            dst,
            src0,
            src1,
        } => Op::Scalar(
            match op {
                ScalarAluOp::AddU32 => ScalarAlu::Add,
                ScalarAluOp::SubU32 => ScalarAlu::Subtract,
                ScalarAluOp::AddI32 => ScalarAlu::AddSigned,
                ScalarAluOp::SubI32 => ScalarAlu::SubtractSigned,
                ScalarAluOp::AddcU32 => ScalarAlu::AddWithCarry,
                ScalarAluOp::SubbU32 => ScalarAlu::SubtractWithBorrow,
                ScalarAluOp::AndB32 => ScalarAlu::And,
                ScalarAluOp::OrB32 => ScalarAlu::Or,
                ScalarAluOp::XorB32 => ScalarAlu::Xor,
                ScalarAluOp::Andn2B32 => ScalarAlu::AndNot,
                ScalarAluOp::Orn2B32 => ScalarAlu::OrNot,
                ScalarAluOp::NandB32 => ScalarAlu::Nand,
                ScalarAluOp::NorB32 => ScalarAlu::Nor,
                ScalarAluOp::XnorB32 => ScalarAlu::Xnor,
                ScalarAluOp::LshlB32 => ScalarAlu::ShiftLeft,
                ScalarAluOp::LshrB32 => ScalarAlu::ShiftRight,
                ScalarAluOp::AshrI32 => ScalarAlu::ArithmeticShiftRight,
                ScalarAluOp::MinI32 => ScalarAlu::Minimum { signed: true },
                ScalarAluOp::MinU32 => ScalarAlu::Minimum { signed: false },
                ScalarAluOp::MaxI32 => ScalarAlu::Maximum { signed: true },
                ScalarAluOp::MaxU32 => ScalarAlu::Maximum { signed: false },
                ScalarAluOp::CselectB32 => ScalarAlu::Select,
                ScalarAluOp::BfmB32 => ScalarAlu::BitfieldMask,
                ScalarAluOp::MulI32 => ScalarAlu::Multiply,
                ScalarAluOp::BfeU32 => ScalarAlu::BitfieldExtract { signed: false },
                ScalarAluOp::BfeI32 => ScalarAlu::BitfieldExtract { signed: true },
                ScalarAluOp::AbsdiffI32 => ScalarAlu::AbsoluteDifference,
                ScalarAluOp::Lshl1AddU32 => ScalarAlu::ShiftLeftAdd(1),
                ScalarAluOp::Lshl2AddU32 => ScalarAlu::ShiftLeftAdd(2),
                ScalarAluOp::Lshl3AddU32 => ScalarAlu::ShiftLeftAdd(3),
                ScalarAluOp::Lshl4AddU32 => ScalarAlu::ShiftLeftAdd(4),
                ScalarAluOp::MulHiU32 => ScalarAlu::MultiplyHigh { signed: false },
                ScalarAluOp::MulHiI32 => ScalarAlu::MultiplyHigh { signed: true },
            },
            dst,
            reference_scalar(src0),
            reference_scalar(src1),
        ),
        Instruction::VectorAluVop3 {
            op: VectorAluVop3Op::AddNcU32,
            dst,
            src0,
            src1,
        } => Op::Add(dst, src0, src1),
        Instruction::VectorAluVop3 {
            op:
                op @ (VectorAluVop3Op::AddF32
                | VectorAluVop3Op::SubF32
                | VectorAluVop3Op::SubrevF32
                | VectorAluVop3Op::MulF32
                | VectorAluVop3Op::MinF32
                | VectorAluVop3Op::MaxF32),
            dst,
            src0,
            src1,
        } => Op::VectorFloatVop3(
            match op {
                VectorAluVop3Op::AddF32 => VectorFloat::Add,
                VectorAluVop3Op::SubF32 => VectorFloat::Subtract,
                VectorAluVop3Op::SubrevF32 => VectorFloat::SubtractReverse,
                VectorAluVop3Op::MulF32 => VectorFloat::Multiply,
                VectorAluVop3Op::MinF32 => VectorFloat::Minimum,
                _ => VectorFloat::Maximum,
            },
            dst,
            CompareSource::Vector(src0),
            CompareSource::Vector(src1),
            0,
            0,
        ),
        Instruction::VectorAluVop3 {
            op:
                op @ (VectorAluVop3Op::LshrrevB32
                | VectorAluVop3Op::AshrrevI32
                | VectorAluVop3Op::LshlrevB32
                | VectorAluVop3Op::AndB32
                | VectorAluVop3Op::OrB32
                | VectorAluVop3Op::XorB32),
            dst,
            src0,
            src1,
        } => Op::Vector(
            match op {
                VectorAluVop3Op::LshrrevB32 => VectorAlu::ShiftRight,
                VectorAluVop3Op::AshrrevI32 => VectorAlu::ArithmeticShiftRight,
                VectorAluVop3Op::LshlrevB32 => VectorAlu::ShiftLeft,
                VectorAluVop3Op::AndB32 => VectorAlu::And,
                VectorAluVop3Op::OrB32 => VectorAlu::Or,
                _ => VectorAlu::Xor,
            },
            dst,
            src0,
            src1,
        ),
        Instruction::VectorAluVop3 {
            op,
            dst,
            src0,
            src1,
        } => Op::VectorInteger(
            reference_vector_integer(op.base()),
            dst,
            CompareSource::Vector(src0),
            src1,
        ),
        Instruction::VectorBinaryVop3 {
            op,
            dst,
            src0,
            src1,
        } => Op::VectorInteger(
            match op {
                VectorBinaryVop3Op::MulLoU32 => VectorInteger::Multiply,
                VectorBinaryVop3Op::MulHiU32 => VectorInteger::MultiplyHigh { signed: false },
                VectorBinaryVop3Op::MulHiI32 => VectorInteger::MultiplyHigh { signed: true },
            },
            dst,
            CompareSource::Vector(src0),
            src1,
        ),
        Instruction::ScalarUnary { op, dst, src } => {
            let src = reference_scalar(src);
            let unary = match op {
                ScalarUnaryOp::MovB32 => return Op::ScalarMove(dst, src),
                ScalarUnaryOp::NotB32 => ScalarUnary::Not,
                ScalarUnaryOp::BrevB32 => ScalarUnary::ReverseBits,
                ScalarUnaryOp::Bcnt0I32B32 => ScalarUnary::CountZeros,
                ScalarUnaryOp::Bcnt1I32B32 => ScalarUnary::CountOnes,
                ScalarUnaryOp::Ff0I32B32 => ScalarUnary::FindFirstZero,
                ScalarUnaryOp::Ff1I32B32 => ScalarUnary::FindFirstOne,
                ScalarUnaryOp::FlbitI32B32 => ScalarUnary::FindLastBit,
                ScalarUnaryOp::FlbitI32 => ScalarUnary::FindLastSignBit,
                ScalarUnaryOp::SextI32I8 => ScalarUnary::SignExtendByte,
                ScalarUnaryOp::SextI32I16 => ScalarUnary::SignExtendShort,
                ScalarUnaryOp::AbsI32 => ScalarUnary::Absolute,
                ScalarUnaryOp::AndSaveExecB32 => ScalarUnary::AndSaveExec,
                ScalarUnaryOp::OrSaveExecB32 => ScalarUnary::OrSaveExec,
                ScalarUnaryOp::XorSaveExecB32 => ScalarUnary::XorSaveExec,
                ScalarUnaryOp::Andn2SaveExecB32 => ScalarUnary::Andn2SaveExec,
                ScalarUnaryOp::Orn2SaveExecB32 => ScalarUnary::Orn2SaveExec,
                ScalarUnaryOp::NandSaveExecB32 => ScalarUnary::NandSaveExec,
                ScalarUnaryOp::NorSaveExecB32 => ScalarUnary::NorSaveExec,
                ScalarUnaryOp::XnorSaveExecB32 => ScalarUnary::XnorSaveExec,
                ScalarUnaryOp::Andn1SaveExecB32 => ScalarUnary::Andn1SaveExec,
                ScalarUnaryOp::Orn1SaveExecB32 => ScalarUnary::Orn1SaveExec,
                ScalarUnaryOp::Andn1WrexecB32 => ScalarUnary::Andn1Wrexec,
                ScalarUnaryOp::Andn2WrexecB32 => ScalarUnary::Andn2Wrexec,
            };
            Op::ScalarUnary(unary, dst, src)
        }
        Instruction::ScalarCompare { op, src0, src1 } => {
            if op.width() == 64 {
                let (ScalarSource::Register(b0), ScalarSource::Register(b1)) = (src0, src1) else {
                    unreachable!("64-bit SOPC compares accept only SGPR pairs");
                };
                return Op::ScalarCompare64 {
                    not_equal: op.relation() == CompareRelation::NotEqual,
                    src0: b0,
                    src1: b1,
                };
            }
            let (src0, src1) = (reference_scalar(src0), reference_scalar(src1));
            // The reference keeps CompareEqual for EQ and uses its VOPC relation
            // offsets (LT 1, EQ 2, LE 3, GT 4, NE 5, GE 6) for the rest.
            match op.relation() {
                CompareRelation::Equal => Op::CompareEqual(src0, src1),
                relation => Op::ScalarCompare(
                    Comparison {
                        offset: relation as u8 + 1,
                        signed: op.semantics().signedness == Signedness::Signed,
                    },
                    src0,
                    src1,
                ),
            }
        }
        Instruction::ScalarBitTest { op, src0, src1 } => Op::ScalarBitTest {
            expected_bit: op.expected_bit(),
            wide: op.width() == 64,
            src0,
            src1,
        },
        Instruction::ScalarImmediate { op, dst, simm16 } => Op::ScalarImmediate(
            match op {
                ScalarImmediateOp::MovkI32 => ScalarImmediate::Move,
                ScalarImmediateOp::CmovkI32 => ScalarImmediate::ConditionalMove,
                ScalarImmediateOp::AddkI32 => ScalarImmediate::Add,
                ScalarImmediateOp::MulkI32 => ScalarImmediate::Multiply,
            },
            dst,
            simm16,
        ),
        Instruction::ScalarImmediateCompare { op, src, simm16 } => Op::ScalarImmediate(
            ScalarImmediate::Compare(Comparison {
                // The reference's VOPC relation offsets, as for SOPC above.
                offset: op.relation() as u8 + 1,
                signed: op.semantics().signedness == Signedness::Signed,
            }),
            src,
            simm16,
        ),
        Instruction::BranchSccZero { target } => Op::Branch {
            target,
            condition: BranchCondition::SccZero,
        },
        Instruction::BranchExecZero { target } => Op::Branch {
            target,
            condition: BranchCondition::ExecZero,
        },
        Instruction::BranchExecNonzero { target } => Op::Branch {
            target,
            condition: BranchCondition::ExecNonzero,
        },
        Instruction::BranchVccZero { target } => Op::Branch {
            target,
            condition: BranchCondition::VccZero,
        },
        Instruction::Branch { target } => Op::Branch {
            target,
            condition: BranchCondition::Always,
        },
        // The six logical and shift forms migrated from hand-written code
        // (#215 M27) keep the reference's VGPR-only VectorAlu ops.
        Instruction::VectorAlu {
            op:
                op @ (VectorAluOp::AndB32
                | VectorAluOp::OrB32
                | VectorAluOp::XorB32
                | VectorAluOp::LshlrevB32
                | VectorAluOp::LshrrevB32
                | VectorAluOp::AshrrevI32),
            dst,
            src0: VectorSource::Register(src0),
            src1,
        } => Op::Vector(
            match op {
                VectorAluOp::AndB32 => VectorAlu::And,
                VectorAluOp::OrB32 => VectorAlu::Or,
                VectorAluOp::XorB32 => VectorAlu::Xor,
                VectorAluOp::LshlrevB32 => VectorAlu::ShiftLeft,
                VectorAluOp::LshrrevB32 => VectorAlu::ShiftRight,
                _ => VectorAlu::ArithmeticShiftRight,
            },
            dst,
            src0,
            src1,
        ),
        Instruction::ImageLoad {
            dst,
            coord,
            resource,
            dmask,
        } => Op::ImageLoad {
            dst,
            coord,
            resource,
            dmask,
            explicit_mip: false,
        },
        Instruction::ImageLoadMip {
            dst,
            coord,
            resource,
            dmask,
        } => Op::ImageLoad {
            dst,
            coord,
            resource,
            dmask,
            explicit_mip: true,
        },
        Instruction::ImageStore {
            data,
            coord,
            resource,
            dmask,
        } => Op::ImageStore {
            data,
            coord,
            resource,
            dmask,
            explicit_mip: false,
        },
        Instruction::ImageStoreMip {
            data,
            coord,
            resource,
            dmask,
        } => Op::ImageStore {
            data,
            coord,
            resource,
            dmask,
            explicit_mip: true,
        },
        Instruction::ImageGetResInfo {
            dst,
            coord,
            resource,
            dmask,
        } => Op::ImageGetResInfo {
            dst,
            coord,
            resource,
            dmask,
        },
        Instruction::ImageSampleLz {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        } => Op::ImageSample {
            dst,
            coord,
            resource,
            sampler,
            dmask,
            explicit_lod: false,
            biased: false,
        },
        Instruction::ImageSampleL {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        } => Op::ImageSample {
            dst,
            coord,
            resource,
            sampler,
            dmask,
            explicit_lod: true,
            biased: false,
        },
        Instruction::ImageSampleB {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        } => Op::ImageSample {
            dst,
            coord,
            resource,
            sampler,
            dmask,
            explicit_lod: true,
            biased: true,
        },
        Instruction::ImageSampleD {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        } => Op::ImageSampleD {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        },
        Instruction::ImageGather4 {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        } => Op::ImageGather4 {
            dst,
            coord,
            resource,
            sampler,
            dmask,
        },
        Instruction::Export { .. }
        | Instruction::Interpolate { .. }
        | Instruction::ExportNull
        | Instruction::GraphicsCompareX { .. }
        | Instruction::ImageSampleGraphics { .. }
        | Instruction::ImageGetResInfoGraphics { .. } => {
            panic!("compute reference matrix received a graphics instruction")
        }

        Instruction::VectorCompare { op, src0, src1 } => {
            let comparison = reference_comparison(op);
            let src0 = match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            };
            match op.semantics().width {
                16 => Op::WideCompare(comparison, CompareWidth::Half, src0, src1),
                32 if op.semantics().signedness == Signedness::Float => {
                    Op::WideCompare(comparison, CompareWidth::Binary32, src0, src1)
                }
                32 => Op::Compare(comparison, src0, src1),
                64 => Op::WideCompare(comparison, CompareWidth::Double, src0, src1),
                width => panic!("unexpected VOPC operand width {width}"),
            }
        }
        Instruction::VectorCompareVop3 {
            op,
            sdst,
            src0,
            src1,
            abs,
            neg,
        } => Op::CompareVop3 {
            dst: sdst,
            comparison: reference_comparison(op.base()),
            width: if op.base().semantics().signedness == Signedness::Float {
                CompareWidth::Binary32
            } else if op.base().semantics().width == 16 {
                CompareWidth::Half
            } else {
                CompareWidth::Word
            },
            src0: CompareSource::Vector(src0),
            src1,
            abs,
            neg,
        },
        Instruction::VectorCompareVop3Pair {
            op,
            sdst,
            src0,
            src1,
        } => Op::CompareVop3 {
            dst: sdst,
            comparison: reference_comparison(op.base()),
            width: CompareWidth::Double,
            src0: CompareSource::Vector(src0),
            src1,
            abs: 0,
            neg: 0,
        },
        Instruction::VectorAlu {
            op:
                op @ (VectorAluOp::AddF32
                | VectorAluOp::SubF32
                | VectorAluOp::SubrevF32
                | VectorAluOp::MulF32
                | VectorAluOp::MinF32
                | VectorAluOp::MaxF32),
            dst,
            src0,
            src1,
        } => Op::VectorFloat(
            match op {
                VectorAluOp::AddF32 => VectorFloat::Add,
                VectorAluOp::SubF32 => VectorFloat::Subtract,
                VectorAluOp::SubrevF32 => VectorFloat::SubtractReverse,
                VectorAluOp::MulF32 => VectorFloat::Multiply,
                VectorAluOp::MinF32 => VectorFloat::Minimum,
                _ => VectorFloat::Maximum,
            },
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            src1,
        ),
        Instruction::VectorCndmaskVop3 {
            op,
            dst,
            src0,
            src1,
        } => Op::VectorInteger(
            reference_vector_integer(op.base()),
            dst,
            CompareSource::Vector(src0),
            src1,
        ),
        Instruction::VectorCarryVop3 {
            op,
            dst,
            src0,
            src1,
            ..
        } => Op::VectorInteger(
            reference_vector_integer(op.base()),
            dst,
            CompareSource::Vector(src0),
            src1,
        ),
        Instruction::VectorAlu {
            op: VectorAluOp::CvtPkrtzF16F32,
            dst,
            src0,
            src1,
        } => Op::VectorFloat(
            VectorFloat::PackedConvert,
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            src1,
        ),
        Instruction::VectorAlu {
            op:
                op @ (VectorAluOp::AddF16
                | VectorAluOp::SubF16
                | VectorAluOp::SubrevF16
                | VectorAluOp::MulF16
                | VectorAluOp::MinF16
                | VectorAluOp::MaxF16
                | VectorAluOp::FmacF16),
            dst,
            src0,
            src1,
        } => Op::VectorF16(
            reference_vector_f16(op),
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            src1,
        ),
        Instruction::VectorAlu {
            op,
            dst,
            src0,
            src1,
        } => Op::VectorInteger(
            reference_vector_integer(op),
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            src1,
        ),
        Instruction::VectorF16AluVop3 {
            op: VectorF16Vop3Op::SubrevF16,
            dst,
            src0,
            src1,
        } => Op::VectorF16Vop3(
            VectorF16::SubtractReverse,
            dst,
            match src1 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorLdexpF16Vop3 {
            dst, src0, src1, ..
        } => Op::VectorLdexpF16Vop3(
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src1 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorPackF16Vop3 {
            dst, src0, src1, ..
        } => Op::VectorPackF16Vop3(
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src1 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorF16TernaryVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
        } => Op::VectorF16TernaryVop3(
            match op {
                VectorF16TernaryVop3Op::FmaF16 => VectorF16Triple::Fma,
                VectorF16TernaryVop3Op::Min3F16 => VectorF16Triple::Min3,
                VectorF16TernaryVop3Op::Max3F16 => VectorF16Triple::Max3,
                VectorF16TernaryVop3Op::Med3F16 => VectorF16Triple::Med3,
            },
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src1 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src2 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorF16AluVop3 {
            op,
            dst,
            src0,
            src1,
        } => Op::VectorF16Vop3(
            reference_vector_f16_vop3(op),
            dst,
            match src0 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
            match src1 {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            },
        ),
        Instruction::VectorFloatAluVop3 {
            op,
            dst,
            src0,
            src1,
            abs,
            neg,
        } => {
            assert!(matches!(op, VectorFloatAluVop3Op::MulLegacyF32));
            let source = |source| match source {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            };
            Op::VectorFloatVop3(
                VectorFloat::MultiplyLegacy,
                dst,
                source(src0),
                source(src1),
                abs,
                neg,
            )
        }
        Instruction::VectorTernaryVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
            abs,
            neg,
        } => {
            assert!(matches!(op, VectorTernaryVop3Op::Med3F32));
            let source = |source| match source {
                VectorSource::Register(reg) => CompareSource::Vector(reg),
                VectorSource::Scalar(reg) => CompareSource::Scalar(reg),
                VectorSource::Immediate(bits) => CompareSource::Immediate(bits),
                VectorSource::Dpp(_) => {
                    panic!("DPP source has no reference Op representation")
                }
            };
            Op::VectorTernaryVop3(dst, source(src0), source(src1), source(src2), abs, neg)
        }
        Instruction::VectorPackedVop3 {
            op,
            dst,
            src0,
            src1,
            select,
        } => {
            assert!(!op.lowering().is_multiply_add());
            Op::Packed(
                reference_packed(op),
                dst,
                src0,
                src1,
                reference_select(select),
            )
        }
        Instruction::VectorPackedMadVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
            select,
        } => {
            assert!(op.lowering().is_multiply_add());
            Op::PackedMad(
                reference_packed(op),
                dst,
                src0,
                src1,
                src2,
                reference_select(select),
            )
        }
        Instruction::VectorPackedDotVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
            ..
        } => {
            assert!(op.lowering().is_dot());
            Op::PackedDot(reference_packed_dot(op), dst, src0, src1, src2)
        }
        Instruction::VectorPackedFloatVop3 {
            op,
            dst,
            src0,
            src1,
            low_neg,
            high_neg,
            select,
        } => Op::PackedF16(
            reference_packed_f16(op),
            dst,
            src0,
            src1,
            low_neg,
            high_neg,
            reference_select(select),
        ),
        Instruction::VectorPackedFloatTernaryVop3 {
            op,
            dst,
            src0,
            src1,
            src2,
            low_neg,
            high_neg,
            select,
        } => {
            assert!(op.lowering().is_f16_fma());
            Op::PackedF16Fma(
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                reference_select(select),
            )
        }
        Instruction::FlatLoadDword { data, addr } | Instruction::GlobalLoadDword { data, addr } => {
            Op::FlatLoad {
                data,
                addr,
                dwords: 1,
            }
        }
        Instruction::FlatLoadDwordx4 { data, addr }
        | Instruction::GlobalLoadDwordx4 { data, addr } => Op::FlatLoad {
            data,
            addr,
            dwords: 4,
        },
        Instruction::FlatStoreDword { data, addr }
        | Instruction::GlobalStoreDword { data, addr } => Op::FlatStore {
            data,
            addr,
            dwords: 1,
        },
        Instruction::FlatStoreDwordx4 { data, addr }
        | Instruction::GlobalStoreDwordx4 { data, addr } => Op::FlatStore {
            data,
            addr,
            dwords: 4,
        },
        Instruction::ScratchLoadUbyte { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::U8,
            imm,
        },
        Instruction::ScratchLoadSbyte { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::S8,
            imm,
        },
        Instruction::ScratchLoadUshort { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::U16,
            imm,
        },
        Instruction::ScratchLoadSshort { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::S16,
            imm,
        },
        Instruction::ScratchLoadDword { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::Dword,
            imm,
        },
        Instruction::ScratchLoadDwordx2 { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::Dwordx2,
            imm,
        },
        Instruction::ScratchLoadDwordx3 { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::Dwordx3,
            imm,
        },
        Instruction::ScratchLoadDwordx4 { data, addr, imm } => Op::ScratchLoad {
            data,
            addr,
            kind: ScratchLoadKind::Dwordx4,
            imm,
        },
        Instruction::ScratchStoreByte { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Byte,
            imm,
        },
        Instruction::ScratchStoreShort { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Short,
            imm,
        },
        Instruction::ScratchStoreDword { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Dword,
            imm,
        },
        Instruction::ScratchStoreDwordx2 { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Dwordx2,
            imm,
        },
        Instruction::ScratchStoreDwordx3 { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Dwordx3,
            imm,
        },
        Instruction::ScratchStoreDwordx4 { data, addr, imm } => Op::ScratchStore {
            data,
            addr,
            kind: ScratchStoreKind::Dwordx4,
            imm,
        },
        Instruction::EndProgram => Op::End,
        unsupported => panic!("Reference interpreter mapping missing: {unsupported:?}"),
    }
}

/// The reference interpreter's selection type for a decoded VOP3P form.
fn reference_select(select: PackedSelect) -> xenora_ref::PackedSelect {
    xenora_ref::PackedSelect {
        low: select.low,
        high: select.high,
        clamp: select.clamp,
    }
}

/// The reference interpreter's binary16 operation for a decoded VOP3P form.
fn reference_packed_f16(op: VectorPackedOp) -> PackedF16 {
    use xenora_isa::semantics::VectorPacked;
    match op.lowering() {
        VectorPacked::AddF16 => PackedF16::Add,
        VectorPacked::MulF16 => PackedF16::Mul,
        VectorPacked::MinF16 => PackedF16::Min,
        VectorPacked::MaxF16 => PackedF16::Max,
        other => panic!("{other:?} is not a binary16 form"),
    }
}

/// The reference interpreter's dot product for a decoded VOP3P form.
fn reference_packed_dot(op: VectorPackedOp) -> PackedDot {
    use xenora_isa::semantics::VectorPacked;
    match op.lowering() {
        VectorPacked::Dot2I16 => PackedDot::Dot2I16,
        VectorPacked::Dot2U16 => PackedDot::Dot2U16,
        VectorPacked::Dot4I8 => PackedDot::Dot4I8,
        VectorPacked::Dot4U8 => PackedDot::Dot4U8,
        VectorPacked::Dot8I4 => PackedDot::Dot8I4,
        VectorPacked::Dot8U4 => PackedDot::Dot8U4,
        other => panic!("{other:?} is not a dot product"),
    }
}

/// The reference interpreter's packed operation for a decoded VOP3P form.
fn reference_packed(op: VectorPackedOp) -> PackedAlu {
    use xenora_isa::semantics::VectorPacked;
    match op.lowering() {
        VectorPacked::AddU16 => PackedAlu::AddU16,
        VectorPacked::AddI16 => PackedAlu::AddI16,
        VectorPacked::SubU16 => PackedAlu::SubU16,
        VectorPacked::SubI16 => PackedAlu::SubI16,
        VectorPacked::MultiplyLowU16 => PackedAlu::MultiplyLowU16,
        VectorPacked::MultiplyAddI16 => PackedAlu::MultiplyAddI16,
        VectorPacked::MultiplyAddU16 => PackedAlu::MultiplyAddU16,
        VectorPacked::MinU16 => PackedAlu::MinU16,
        VectorPacked::MinI16 => PackedAlu::MinI16,
        VectorPacked::MaxU16 => PackedAlu::MaxU16,
        VectorPacked::MaxI16 => PackedAlu::MaxI16,
        VectorPacked::ShiftLeftB16 => PackedAlu::ShiftLeftB16,
        VectorPacked::ShiftRightB16 => PackedAlu::ShiftRightB16,
        VectorPacked::ArithmeticShiftRightI16 => PackedAlu::ArithmeticShiftRightI16,
        other => panic!("{other:?} is not a two-source packed operation"),
    }
}

/// RDNA 2 ISA guide 7.1, 7.5 and Table 73. Words from llvm-mc, then changed by
/// hand where LLVM refuses the operand.
#[test]
fn scalar_buffer_load_operands_are_checked_when_decoding() {
    let decode_words = |first: u32, second: u32| {
        let bytes = [first.to_le_bytes(), second.to_le_bytes()].concat();
        decode(Architecture::Gfx1030, &bytes).map(|decoded| decoded[0].to_string())
    };
    const NULL: u32 = 125 << 25;
    for (first, second, text) in [
        (
            0xf420_0200,
            NULL | 0x14,
            "s_buffer_load_dword s8, s[0:3], 0x14",
        ),
        (0xf420_0000, NULL, "s_buffer_load_dword s0, s[0:3], null"),
        (
            0xf420_1a72,
            NULL,
            "s_buffer_load_dword s105, s[100:103], null",
        ),
        (
            0xf424_1a00,
            105 << 25,
            "s_buffer_load_dwordx2 s[104:105], s[0:3], s105",
        ),
        (
            0xf428_1900,
            12 << 25 | 0xf_ffff,
            "s_buffer_load_dwordx4 s[100:103], s[0:3], s12 offset:0xfffff",
        ),
    ] {
        let decoded = decode_words(first, second).unwrap();
        assert!(decoded.ends_with(text), "{decoded}");
    }
    for (first, second) in [
        (0xf420_0201, NULL),           // an odd SBASE
        (0xf420_0234, NULL),           // s[104:107]
        (0xf420_1a80, NULL),           // vcc_lo
        (0xf420_1f00, NULL),           // m0
        (0xf424_0240, NULL),           // s[9:10]
        (0xf428_0280, NULL),           // s[10:13]
        (0xf428_1a00, NULL),           // s[104:107]
        (0xf420_0200, 106 << 25),      // an offset in vcc_lo
        (0xf420_0200, 124 << 25),      // an offset in m0
        (0xf420_0200, 127 << 25),      // an offset in exec_hi
        (0xf420_0200, NULL | 1 << 20), // a negative offset
        (0xf421_0200, NULL),           // GLC
        (0xf420_4200, NULL),           // DLC
    ] {
        let error = decode_words(first, second).unwrap_err();
        assert!(
            matches!(error.kind, DecodeErrorKind::UnsupportedForm { .. }),
            "{first:08x} {second:08x}: {error:?}"
        );
    }
}

/// RDNA 2 ISA guide 7.1 and Table 73: `s_load` uses a 64-bit scalar address
/// pair, unlike the four-register buffer descriptor of `s_buffer_load`.
#[test]
fn scalar_memory_load_operands_are_checked_when_decoding() {
    let decode_words = |first: u32, second: u32| {
        let bytes = [first.to_le_bytes(), second.to_le_bytes()].concat();
        decode(Architecture::Gfx1030, &bytes).map(|decoded| decoded[0].to_string())
    };
    const NULL: u32 = 125 << 25;
    for (first, second, text) in [
        (0xf400_0201, NULL | 0x14, "s_load_dword s8, s[2:3], 0x14"),
        (
            0xf404_1a34,
            NULL,
            "s_load_dwordx2 s[104:105], s[104:105], null",
        ),
        (
            0xf408_0200,
            12 << 25 | 0x30,
            "s_load_dwordx4 s[8:11], s[0:1], s12 offset:0x30",
        ),
    ] {
        let decoded = decode_words(first, second).unwrap();
        assert!(decoded.ends_with(text), "{decoded}");
    }
    for (first, second) in [
        (0xf400_0235, NULL),           // past s105
        (0xf400_1a80, NULL),           // vcc_lo destination
        (0xf404_0241, NULL),           // odd x2 destination
        (0xf408_1a00, NULL),           // x4 destination past s105
        (0xf400_0200, 106 << 25),      // an offset in vcc_lo
        (0xf400_0200, NULL | 1 << 20), // a negative offset
    ] {
        assert!(decode_words(first, second).is_err());
    }
}

#[test]
fn displays_single_component_image_destination_like_llvm() {
    // llvm-mc prints a one-component VDATA as `v5`, not `v[5:5]`; a multi-
    // component mask keeps the range form.
    for (fixture, expected) in [
        (
            &include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask1.bin")[..],
            "image_sample_lz v5, v[2:3], s[8:15], s[16:19] dmask:0x1 dim:SQ_RSRC_IMG_2D",
        ),
        (
            &include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmaskf.bin")[..],
            "image_sample_lz v[5:8], v[2:3], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D",
        ),
        (
            &include_bytes!("../../../fixtures/rdna2/image-sample-l-lod0.bin")[..],
            "image_sample_l v[5:8], v[2:4], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D",
        ),
        (
            &include_bytes!("../../../fixtures/rdna2/image-sample-d.bin")[..],
            "image_sample_d v[8:11], v[1:6], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D",
        ),
        (
            &include_bytes!("../../../fixtures/rdna2/image-gather4.bin")[..],
            "image_gather4 v[5:8], v[2:3], s[8:15], s[16:19] dmask:0x1 dim:SQ_RSRC_IMG_2D",
        ),
    ] {
        let decoded = decode(Architecture::Gfx1030, fixture).unwrap();
        let image = decoded
            .iter()
            .find(|instruction| instruction.instruction.mnemonic().starts_with("image_"))
            .expect("image sample instruction");
        assert_eq!(image.instruction.to_string(), expected);
    }
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn compares_fixture_instructions_against_llvm() {
    let high_registers: &[u8] = &[
        0xfe, 0x03, 0xfe, 0x7f, 0xff, 0, 0x25, 0xd5, 0x80, 0xff, 0x03, 0x02, 0, 0, 0x81, 0xbf,
    ];
    let matrix = assemble_matrix();
    let mut forms = std::collections::BTreeSet::new();
    let mut count = 0;
    for fixture in [
        FIXTURE,
        BITWISE_FIXTURE,
        FLOAT_FIXTURE,
        OR_FIXTURE,
        SHIFT_FIXTURE,
        include_bytes!("../../../fixtures/rdna2/ashr.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-alu.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-logic.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-compare.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-unary.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-saveexec.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-arith.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-immediate.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-integer.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-vcc.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-compare.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-compare-ft.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-unary.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-round.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-f32.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-convert.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-compare-16.bin"),
        include_bytes!("../../../fixtures/rdna2/vector-compare-f32.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-carry.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-integer.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-compare.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-mul32.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-compare64.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-compare-const.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-load.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-subdword-store.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-load-x2.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-load-x4.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-store-x2.bin"),
        include_bytes!("../../../fixtures/rdna2/mubuf-store-x4.bin"),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-x.bin"),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xy.bin"),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xyzw.bin"),
        include_bytes!("../../../fixtures/rdna2/scratch-private.bin"),
        include_bytes!("../../../fixtures/rdna2/scratch-private-x3.bin"),
        include_bytes!("../../../fixtures/rdna2/scratch-private-subword.bin"),
        include_bytes!("../../../fixtures/rdna2/scratch-private-imm.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-compare-f32.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-float-arithmetic.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-unary-conversion.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-unary-integer.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-unary-rounding.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-int-ternary.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3p-integer.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3p-dot.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3p-f16.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3p-select.bin"),
        include_bytes!("../../../fixtures/rdna2/vop1-f16-conversions.bin"),
        include_bytes!("../../../fixtures/rdna2/vop1-int-conversions.bin"),
        include_bytes!("../../../fixtures/rdna2/vop1-half-rounding.bin"),
        include_bytes!("../../../fixtures/rdna2/vop1-f32-fract-frexp.bin"),
        include_bytes!("../../../fixtures/rdna2/vop2-f16.bin"),
        include_bytes!("../../../fixtures/rdna2/vop2-pkrtz.bin"),
        include_bytes!("../../../fixtures/rdna2/vop3-f16.bin"),
        include_bytes!("../../../fixtures/rdna2/scalar-memory.bin"),
        include_bytes!("../../../fixtures/rdna2/sopp-execnz.bin"),
        include_bytes!("../../../fixtures/rdna2/runtime-branch.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask1.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask8.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask5.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmaskf.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod0.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod1.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-b.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-d.bin"),
        include_bytes!("../../../fixtures/rdna2/image-gather4.bin"),
        include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b32.bin"),
        include_bytes!("../../../fixtures/rdna2/sopc-bit-tests-b64.bin"),
        include_bytes!("../../../fixtures/rdna2/sopc-wide-compare.bin"),
        high_registers,
        &matrix,
    ] {
        count += compare_against_llvm(fixture, &mut forms);
    }
    // Independently disassembling the 73 checked-in fixtures, high-register
    // probe and 758-row assembled matrix with LLVM gfx1030 yields these
    // totals. Each mnemonic is checked against LLVM before it enters forms.
    assert_eq!(count, 2580, "instructions compared");
    assert_eq!(forms.len(), 419, "forms compared: {forms:?}");
    eprintln!(
        "{count} three-way instruction comparisons across {} forms",
        forms.len()
    );
}

/// Graphics-only fixtures cannot use the production compute reference as a
/// third decoder, but LLVM still independently checks their exact encodings,
/// lengths, mnemonics and operand text.
fn compare_graphics_fixture_against_llvm(fixture: &[u8]) {
    let output = llvm_disassemble(fixture);
    assert_llvm_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let llvm: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_once("; encoding: ["))
        .collect();
    let xenora = decode(Architecture::Gfx1030, fixture).unwrap();
    assert_eq!(llvm.len(), xenora.len());
    let mut offset = 0;
    for ((assembly, encoding), decoded) in llvm.into_iter().zip(xenora) {
        let bytes = encoding_bytes(encoding);
        assert_eq!(decoded.offset, offset);
        assert_eq!(usize::from(decoded.byte_len), bytes.len());
        assert_eq!(bytes, fixture[offset..offset + bytes.len()]);
        offset += bytes.len();
        assert_eq!(
            decoded.instruction.mnemonic(),
            assembly.split_whitespace().next().expect("LLVM mnemonic")
        );
        assert_eq!(
            decoded.instruction.to_string(),
            normalize_llvm_assembly(assembly.trim(), offset)
        );
    }
}

#[test]
#[ignore = "requires LLVM"]
fn multivarying_graphics_fixtures_match_llvm() {
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/x9-multivarying-vs.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/x9-multivarying-ps.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/x9-mrt-ps.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/x9-depth-ps.bin").as_slice(),
    ] {
        compare_graphics_fixture_against_llvm(fixture);
    }
}

#[test]
fn signed_sopp_back_edge_targets_an_instruction_boundary() {
    let code = [0xbf82_ffff_u32, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    let decoded = decode(Architecture::Gfx1030, &code).unwrap();
    assert_eq!(decoded[0].branch_target(), Some(0));
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn sopp_execnz_fixture_matches_llvm() {
    let fixture = include_bytes!("../../../fixtures/rdna2/sopp-execnz.bin");
    let mut forms = std::collections::BTreeSet::new();
    assert_eq!(compare_against_llvm(fixture, &mut forms), 10);
    assert!(forms.contains("s_cbranch_execnz"));
    let backward = [0xbf82_ffff_u32, 0xbf81_0000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    assert_eq!(compare_against_llvm(&backward, &mut forms), 2);
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn typed_mimg_fixtures_match_llvm() {
    let fixtures: [&[u8]; 8] = [
        include_bytes!("../../../fixtures/rdna2/image-load.bin"),
        include_bytes!("../../../fixtures/rdna2/image-load-mip.bin"),
        include_bytes!("../../../fixtures/rdna2/image-store.bin"),
        include_bytes!("../../../fixtures/rdna2/image-store-mip.bin"),
        include_bytes!("../../../fixtures/rdna2/image-store-dmask5.bin"),
        include_bytes!("../../../fixtures/rdna2/image-get-resinfo.bin"),
        include_bytes!("../../../fixtures/rdna2/image-sample-d.bin"),
        include_bytes!("../../../fixtures/rdna2/image-gather4.bin"),
    ];
    let mut forms = std::collections::BTreeSet::new();
    let mut count = 0;
    for fixture in fixtures {
        count += compare_against_llvm(fixture, &mut forms);
    }
    for form in [
        "image_load",
        "image_load_mip",
        "image_store",
        "image_store_mip",
        "image_get_resinfo",
        "image_sample_d",
        "image_gather4",
    ] {
        assert!(forms.contains(form), "missing {form}: {forms:?}");
    }
    eprintln!("{count} three-way typed MIMG fixture instruction comparisons");
}

#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
#[test]
fn flat_global_forms_match_llvm() {
    let bytes = include_bytes!("../../../fixtures/rdna2/flat-global-forms.bin");
    let mut forms = std::collections::BTreeSet::new();
    assert_eq!(compare_against_llvm(bytes, &mut forms), 9);
    assert_eq!(forms.len(), 9);
}

#[test]
fn mubuf_aligned_register_ranges_include_v255() {
    for (opcode, data) in [(0xe034_2000_u32, 254_u32), (0xe038_2000, 252)] {
        let bytes: Vec<u8> = [opcode, 0x8000_0000 | (data << 8)]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert!(decode(Architecture::Gfx1030, &bytes).is_ok());
    }
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn mubuf_multiword_and_atomic_fixtures_match_llvm() {
    let mut forms = std::collections::BTreeSet::new();
    let mut count = 0;
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/mubuf-load-x2.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mubuf-load-x4.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mubuf-store-x2.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mubuf-store-x4.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mubuf-atomic.bin").as_slice(),
    ] {
        count += compare_against_llvm(fixture, &mut forms);
    }
    for form in [
        "buffer_load_dwordx2",
        "buffer_load_dwordx4",
        "buffer_store_dwordx2",
        "buffer_store_dwordx4",
        "buffer_atomic_add",
        "buffer_atomic_cmpswap",
    ] {
        assert!(forms.contains(form), "missing {form}");
    }
    eprintln!("{count} three-way MUBUF fixture instruction comparisons");
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn mtbuf32_fixtures_match_llvm() {
    let mut forms = std::collections::BTreeSet::new();
    let mut count = 0;
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-x.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xy.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-copy-xyzw.bin").as_slice(),
    ] {
        count += compare_against_llvm(fixture, &mut forms);
    }
    for form in [
        "tbuffer_load_format_x",
        "tbuffer_load_format_xy",
        "tbuffer_load_format_xyzw",
        "tbuffer_store_format_x",
        "tbuffer_store_format_xy",
        "tbuffer_store_format_xyzw",
    ] {
        assert!(forms.contains(form), "missing {form}");
    }
    assert_eq!(count, 15);
    eprintln!("{count} three-way MTBUF fixture instruction comparisons");
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn mtbuf_normalized_and_bounds_fixtures_match_llvm() {
    let mut forms = std::collections::BTreeSet::new();
    let mut count = 0;
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x2-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x2-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x2-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x2-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-8x4-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-8x4-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-8x4-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-8x4-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x4-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x4-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x4-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x4-store.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x2-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x2-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-8x4-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-8x4-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-unorm-16x4-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf-snorm-16x4-indexed-load.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-indexed-load-xy.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-bound-store-xy.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-wide-store-xy.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-indexed-load-xyzw.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-bound-store-xyzw.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/mtbuf32-wide-store-xyzw.bin").as_slice(),
    ] {
        count += compare_against_llvm(fixture, &mut forms);
    }
    for form in [
        "tbuffer_load_format_xy",
        "tbuffer_load_format_xyzw",
        "tbuffer_store_format_xy",
        "tbuffer_store_format_xyzw",
    ] {
        assert!(forms.contains(form), "missing {form}");
    }
    assert_eq!(count, 182);
    eprintln!("{count} three-way normalized MTBUF and record bounds comparisons");
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn data_share_fixtures_match_llvm() {
    let fixtures: [(&[u8], usize); 73] = [
        (
            include_bytes!("../../../fixtures/rdna2/ds-add-f32-reduction.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-add-f32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-add-rtn-f32-alias.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-cmpst-f32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-cmpst-rtn-f32-alias.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-hi-alias.bin"),
            14,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u8-d16-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u8-d16-hi-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-i8-d16-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-i8-d16-hi-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u16-d16-hi-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write-b8-d16-hi-copy.bin"),
            14,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write-b16-d16-hi-copy.bin"),
            14,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-swizzle-bitmask.bin"),
            10,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-swizzle-quad.bin"),
            10,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-swizzle-fft.bin"),
            10,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-swizzle-rotate.bin"),
            10,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-permute-masked.bin"),
            14,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-bpermute-masked.bin"),
            14,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-addtid-b32-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write-addtid-b32-copy.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read2-b64-copy.bin"),
            30,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read2st64-b64-copy.bin"),
            30,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write2-b64-copy.bin"),
            31,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write2st64-b64-copy.bin"),
            31,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wide-b64-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wide-b96-copy.bin"),
            24,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wide-b128-copy.bin"),
            29,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read2st64-b32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read2st64-b32-alias.bin"),
            17,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write2st64-b32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write2st64-b32-alias.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wrxchg2-rtn-b32-copy.bin"),
            33,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wrxchg2st64-rtn-b32-copy.bin"),
            33,
        ),
        (include_bytes!("../../../fixtures/rdna2/data-share.bin"), 15),
        (
            include_bytes!("../../../fixtures/rdna2/data-share-pair.bin"),
            16,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/data-share-atomic.bin"),
            12,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-i8-copy.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u8-copy.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-i16-copy.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u16-copy.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-i16-odd-base.bin"),
            13,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-read-u8-base.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write-b8-packed.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-write-b16-packed.bin"),
            15,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-and-b32-reduction.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-or-b32-reduction.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-xor-b32-reduction.bin"),
            11,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-and-rtn-b32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-or-rtn-b32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-xor-rtn-b32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-min-i32-reduction.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-max-i32-reduction.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-min-u32-reduction.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-max-u32-reduction.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-min-rtn-i32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-max-rtn-i32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-min-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-max-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-rsub-u32-reduction.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-sub-u32-reduction.bin"),
            17,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-inc-u32-reduction.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-dec-u32-reduction.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-dec-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-sub-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-inc-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-rsub-rtn-u32-copy.bin"),
            18,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-mskor-b32-reduction.bin"),
            20,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-cmpst-b32-reduction.bin"),
            22,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-cmpst-rtn-b32-copy.bin"),
            21,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-mskor-rtn-b32-copy.bin"),
            19,
        ),
        (
            include_bytes!("../../../fixtures/rdna2/ds-wrxchg-rtn-b32-copy.bin"),
            18,
        ),
    ];
    let mut forms = std::collections::BTreeSet::new();
    for (fixture, count) in fixtures {
        assert_eq!(compare_against_llvm(fixture, &mut forms), count);
    }
    for form in [
        "ds_write_b32",
        "ds_read_addtid_b32",
        "ds_permute_b32",
        "ds_bpermute_b32",
        "ds_swizzle_b32",
        "ds_read_u8_d16",
        "ds_read_u8_d16_hi",
        "ds_read_i8_d16",
        "ds_read_i8_d16_hi",
        "ds_read_u16_d16",
        "ds_read_u16_d16_hi",
        "ds_write_b8_d16_hi",
        "ds_write_b16_d16_hi",
        "ds_write_addtid_b32",
        "ds_write_b8",
        "ds_write_b16",
        "ds_write2_b32",
        "ds_read_b32",
        "ds_read_i8",
        "ds_read_u8",
        "ds_read_i16",
        "ds_read_u16",
        "ds_read2_b32",
        "ds_add_u32",
        "ds_add_rtn_u32",
        "ds_and_b32",
        "ds_or_b32",
        "ds_xor_b32",
        "ds_and_rtn_b32",
        "ds_or_rtn_b32",
        "ds_xor_rtn_b32",
        "ds_min_i32",
        "ds_max_i32",
        "ds_min_u32",
        "ds_max_u32",
        "ds_min_rtn_i32",
        "ds_max_rtn_i32",
        "ds_min_rtn_u32",
        "ds_max_rtn_u32",
        "ds_sub_u32",
        "ds_rsub_u32",
        "ds_inc_u32",
        "ds_dec_u32",
        "ds_sub_rtn_u32",
        "ds_rsub_rtn_u32",
        "ds_inc_rtn_u32",
        "ds_dec_rtn_u32",
        "ds_mskor_b32",
        "ds_cmpst_b32",
        "ds_mskor_rtn_b32",
        "ds_cmpst_rtn_b32",
        "ds_cmpst_f32",
        "ds_cmpst_rtn_f32",
        "ds_add_f32",
        "ds_add_rtn_f32",
        "ds_wrxchg_rtn_b32",
        "ds_read2st64_b32",
        "ds_write2st64_b32",
        "ds_wrxchg2_rtn_b32",
        "ds_wrxchg2st64_rtn_b32",
        "ds_read_b64",
        "ds_read_b96",
        "ds_read_b128",
        "ds_write_b64",
        "ds_write_b96",
        "ds_write_b128",
        "ds_read2_b64",
        "ds_read2st64_b64",
        "ds_write2_b64",
        "ds_write2st64_b64",
        "s_barrier",
    ] {
        assert!(forms.contains(form), "missing {form}");
    }
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn vop3_f16_fixture_matches_llvm() {
    let fixture = include_bytes!("../../../fixtures/rdna2/vop3-f16.bin");
    let mut forms = std::collections::BTreeSet::new();
    assert_eq!(compare_against_llvm(fixture, &mut forms), 34);
    assert_eq!(forms.len(), 20);
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn vop3_unary_expansion_matches_llvm() {
    let mut forms = std::collections::BTreeSet::new();
    for fixture in [
        include_bytes!("../../../fixtures/rdna2/vop3-half-unary-coverage.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/vop3-half-conversion.bin").as_slice(),
        include_bytes!("../../../fixtures/rdna2/vop1-floor-rpi.bin").as_slice(),
    ] {
        compare_against_llvm(fixture, &mut forms);
    }
    for expected in [
        "v_cvt_f16_f32_e64",
        "v_cvt_f32_f16_e64",
        "v_cvt_f16_u16_e64",
        "v_cvt_f16_i16_e64",
        "v_cvt_u16_f16_e64",
        "v_cvt_i16_f16_e64",
        "v_frexp_mant_f16_e64",
        "v_frexp_exp_i16_f16_e64",
        "v_floor_f16_e64",
        "v_ceil_f16_e64",
        "v_trunc_f16_e64",
        "v_rndne_f16_e64",
        "v_fract_f16_e64",
        "v_cvt_flr_i32_f32_e32",
        "v_cvt_rpi_i32_f32_e32",
        "v_cvt_flr_i32_f32_e64",
        "v_cvt_rpi_i32_f32_e64",
    ] {
        assert!(
            forms.contains(expected),
            "missing LLVM comparison for {expected}"
        );
    }
}

fn assemble_matrix() -> Vec<u8> {
    use std::fmt::Write as _;
    // Cover register banks and extrema, immediate classes in both scalar
    // compare positions, zero displacement and branches over literal words.
    let mut assembly = String::from(
        "
        buffer_load_dword v255, v128, s[100:103], 0 idxen
        buffer_store_dword v128, v255, s[96:99], 0 idxen
        s_buffer_load_dword s0, s[100:103], 0x0
        s_buffer_load_dword s105, s[0:3], 0xfffff
        s_buffer_load_dword s1, s[4:7], s105
        s_buffer_load_dword s1, s[0:3], s0 offset:0x13
        s_buffer_load_dwordx2 s[104:105], s[96:99], 0x1
        s_buffer_load_dwordx2 s[2:3], s[0:3], s104 offset:0xfffff
        s_buffer_load_dwordx4 s[100:103], s[0:3], 0x40
        s_buffer_load_dwordx4 s[8:11], s[100:103], s7
        s_waitcnt lgkmcnt(0)
        v_and_b32_e32 v255, v128, v254
        v_xor_b32_e32 v128, v255, v127
        v_or_b32_e32 v255, v255, v255
        v_or_b32_e32 v0, v0, v0
        v_lshlrev_b32_e32 v255, v128, v0
        v_lshrrev_b32_e32 v0, v255, v128
        v_ashrrev_i32_e32 v255, v0, v1
        v_add_f32_e32 v255, v254, v128
        v_mul_f32_e32 v128, v127, v255
        s_mov_b32 s105, s104
        s_mov_b32 s0, 0xdeadbeef
        s_cmp_eq_u32 s105, s0
        s_cmp_eq_u32 s105, 0xdeadbeef
        s_cmp_eq_u32 0xdeadbeef, s105
        s_cmp_eq_u32 -16, 64
        s_cmp_eq_u32 -16, s105
        s_cmp_eq_u32 s105, -16
        s_cmp_eq_u32 -16, 0xdeadbeef
        s_cmp_eq_u32 0xdeadbeef, -16
        s_cbranch_scc0 0
        s_mov_b32 exec_lo, 0
        s_mov_b32 exec_hi, -1
        s_mov_b32 vcc_lo, 0
        s_mov_b32 vcc_hi, -1
        s_cbranch_execz 0
        s_cbranch_vccz 0
        s_branch 2
        v_mov_b32_e32 v128, 0x12345678
        v_mov_b32_e32 v255, lit(0x1)
        s_mov_b32 s105, lit(0x1)
        s_cmp_eq_u32 s105, lit(0x1)
        s_add_u32 s105, s104, 0xdeadbeef
        s_add_u32 s8, -16, 64
        s_sub_u32 s105, s1, s2
        s_sub_u32 s9, 0xdeadbeef, -16
        s_addc_u32 s104, 0xdeadbeef, s105
        s_subb_u32 s0, s0, s0
        s_add_i32 s101, 0x7fffffff, s100
        s_sub_i32 s100, -16, 0x80000000
        s_and_b32 s1, -1, s2
        s_or_b32 s103, s3, 0x80000000
        s_xor_b32 s102, s104, -16
        s_xor_b32 s7, s7, lit(0x1)
        s_movk_i32 s105, 0xffff
        s_movk_i32 s8, 0
        s_cmovk_i32 s105, 0x8000
        s_addk_i32 s9, 0x7fff
        s_addk_i32 s105, 0xffff
        s_mulk_i32 s8, 0x8001
        v_mov_b32_e32 v255, s105
        v_mov_b32_e32 v0, s0
        v_mov_b32_e32 v128, vcc_lo
    ",
    );
    // Every supported VOPC form with each source class: VGPR, SGPR, vcc_lo,
    // inline integers at both ends, inline zero and a literal.
    for relation in ["f", "lt", "eq", "le", "gt", "ne", "ge", "t"] {
        for kind in ["i32", "u32"] {
            for src0 in [
                "v255",
                "v0",
                "s0",
                "s105",
                "vcc_lo",
                "-16",
                "64",
                "0",
                "0x80000000",
            ] {
                writeln!(assembly, "v_cmp_{relation}_{kind}_e32 vcc_lo, {src0}, v128").unwrap();
            }
            writeln!(assembly, "v_cmp_{relation}_{kind}_e32 vcc_lo, v1, v255").unwrap();
        }
    }
    // Every binary32 rounding form with each accepted SRC0 class: VGPRs at both
    // ends, SGPRs at both ends, vcc_lo and a literal (no integer inline).
    for name in ["trunc", "ceil", "rndne", "floor"] {
        for src0 in ["v255", "v0", "s0", "s105", "vcc_lo", "0x80000001"] {
            writeln!(assembly, "v_{name}_f32_e32 v128, {src0}").unwrap();
        }
    }
    // Every VOP2 binary32 form with each accepted SRC0 class (no integer
    // inline) and VSRC1 at both ends.
    for name in ["add", "sub", "subrev", "mul", "min", "max"] {
        for src0 in ["v255", "v0", "s0", "s105", "vcc_lo", "0x80000001"] {
            for vsrc1 in ["v0", "v255"] {
                writeln!(assembly, "v_{name}_f32_e32 v128, {src0}, {vsrc1}").unwrap();
            }
        }
    }
    // Every integer to binary32 conversion with each accepted SRC0 class:
    // VGPRs and SGPRs at both ends, vcc_lo, both inline integer ends and a literal.
    for name in ["i32", "u32", "ubyte0", "ubyte1", "ubyte2", "ubyte3"] {
        for src0 in [
            "v255",
            "v0",
            "s0",
            "s105",
            "vcc_lo",
            "0",
            "64",
            "-16",
            "0x80000001",
        ] {
            writeln!(assembly, "v_cvt_f32_{name}_e32 v128, {src0}").unwrap();
        }
    }
    // Every SOPK compare on the lowest and highest readable SGPR.
    for relation in ["eq", "lg", "gt", "ge", "lt", "le"] {
        for kind in ["i32", "u32"] {
            for register in ["s0", "s7", "s8", "s105"] {
                writeln!(assembly, "s_cmpk_{relation}_{kind} {register}, 0x8000").unwrap();
            }
            writeln!(assembly, "s_cmpk_{relation}_{kind} s9, 0").unwrap();
        }
    }
    for value in -16..=64 {
        writeln!(assembly, "v_mov_b32_e32 v255, {value}").unwrap();
        writeln!(assembly, "s_mov_b32 s105, {value}").unwrap();
        writeln!(assembly, "s_cmp_eq_u32 {value}, {value}").unwrap();
        writeln!(assembly, "s_add_u32 s10, {value}, s11").unwrap();
    }
    assembly.push_str("s_endpgm\n");
    let output = llvm_mc(&[], assembly.as_bytes());
    assert_llvm_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let encodings: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_once("; encoding: ["))
        .map(|(_, encoding)| encoding_bytes(encoding))
        .collect();
    assert_eq!(
        encodings.len(),
        assembly
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        "LLVM must encode every matrix row"
    );
    encodings.into_iter().flatten().collect()
}

fn encoding_bytes(encoding: &str) -> Vec<u8> {
    encoding
        .trim_end_matches(']')
        .split(',')
        .map(|byte| u8::from_str_radix(byte.trim().trim_start_matches("0x"), 16).unwrap())
        .collect()
}

fn llvm_mc(mode: &[&str], input: &[u8]) -> std::process::Output {
    let executable = std::env::var_os("LLVM_BIN").map_or_else(
        || PathBuf::from("llvm-mc"),
        |directory| PathBuf::from(directory).join("llvm-mc"),
    );
    let mut child = Command::new(executable)
        .args(mode)
        .args([
            "-show-encoding",
            "-triple=amdgcn-amd-amdhsa",
            "-mcpu=gfx1030",
            "-mattr=+wavefrontsize32",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch llvm-mc (provide its directory in LLVM_BIN or put it on PATH)");
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn assert_llvm_success(output: &std::process::Output) {
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "llvm-mc failed or emitted diagnostics: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn compare_against_llvm(
    fixture: &[u8],
    forms: &mut std::collections::BTreeSet<&'static str>,
) -> usize {
    let output = llvm_disassemble(fixture);
    assert_llvm_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let llvm: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_once("; encoding: ["))
        .collect();
    let xenora = decode(Architecture::Gfx1030, fixture).unwrap();
    assert_eq!(llvm.len(), xenora.len());

    let reference = xenora_ref::decode(fixture).unwrap();
    let count = llvm.len();
    assert_eq!(count, reference.len());
    let mut llvm_offset = 0;
    for (((assembly, encoding), decoded), reference) in llvm.into_iter().zip(xenora).zip(reference)
    {
        let llvm_bytes = encoding_bytes(encoding);
        let llvm_end = llvm_offset + llvm_bytes.len();
        assert_eq!(decoded.offset, llvm_offset);
        assert_eq!(reference.offset, llvm_offset);
        assert_eq!(usize::from(decoded.byte_len), llvm_bytes.len());
        assert_eq!(reference.byte_len, llvm_bytes.len());
        assert_eq!(llvm_bytes, fixture[llvm_offset..llvm_end]);
        let llvm_mnemonic = assembly.split_whitespace().next().expect("LLVM mnemonic");
        assert_eq!(decoded.instruction.mnemonic(), llvm_mnemonic);
        let rendered = decoded.instruction.to_string();
        let assembly = normalize_llvm_assembly(assembly.trim(), llvm_end);
        if matches!(decoded.instruction, Instruction::DataShareSwizzle { .. }) {
            // LLVM prints symbolic modes, which may omit unused immediate bits.
            // Compare register operands and reassemble the raw numeric display.
            assert_eq!(
                rendered.split(" offset:").next(),
                assembly.split(" offset:").next(),
                "LLVM swizzle operands at {llvm_offset:#x}"
            );
            let reassembled = llvm_mc(&[], format!("{rendered}\n").as_bytes());
            assert_llvm_success(&reassembled);
            let text = String::from_utf8(reassembled.stdout).unwrap();
            let (_, encoding) = text
                .lines()
                .find_map(|line| line.split_once("; encoding: ["))
                .unwrap();
            assert_eq!(
                encoding_bytes(encoding),
                llvm_bytes,
                "swizzle encoding at {llvm_offset:#x}"
            );
        } else {
            assert_eq!(rendered, assembly, "LLVM at {llvm_offset:#x}");
        }
        assert_eq!(
            reference.op,
            reference_op(decoded.instruction),
            "reference at {llvm_offset:#x}"
        );
        forms.insert(decoded.instruction.mnemonic());
        llvm_offset = llvm_end;
    }
    assert_eq!(llvm_offset, fixture.len());
    count
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn numeric_swizzle_display_preserves_the_full_immediate() {
    let mut forms = std::collections::BTreeSet::new();
    for pattern in [0_u32, 0x7fff, 0x9fe4, 0xb01b, 0xd020, 0xe001, 0xffff] {
        let bytes: Vec<_> = [0xd8d4_0000 | pattern, 0x0800_0005]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(compare_against_llvm(&bytes, &mut forms), 1);
    }
    assert!(forms.contains("ds_swizzle_b32"));
}

fn llvm_disassemble(fixture: &[u8]) -> std::process::Output {
    let input = fixture
        .iter()
        .map(|byte| format!("0x{byte:02x} "))
        .collect::<String>();
    llvm_mc(&["-disassemble"], input.as_bytes())
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn graphics_vop3_unary_fixture_matches_llvm() {
    let fixture = include_bytes!("../../../fixtures/rdna2/x9-vop3-unary-ps.bin");
    let output = llvm_disassemble(fixture);
    assert_llvm_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let llvm: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_once("; encoding: ["))
        .collect();
    let decoded = decode(Architecture::Gfx1030, fixture).unwrap();
    assert_eq!(llvm.len(), 8);
    assert_eq!(decoded.len(), llvm.len());
    let mut offset = 0;
    for ((assembly, encoding), instruction) in llvm.into_iter().zip(decoded) {
        let bytes = encoding_bytes(encoding);
        let end = offset + bytes.len();
        assert_eq!(instruction.offset, offset);
        assert_eq!(usize::from(instruction.byte_len), bytes.len());
        assert_eq!(bytes, fixture[offset..end]);
        assert_eq!(
            instruction.instruction.to_string(),
            normalize_llvm_assembly(assembly.trim(), end)
        );
        offset = end;
    }
    assert_eq!(offset, fixture.len());
}

#[test]
#[ignore = "requires LLVM with the gfx1030 AMDGPU target"]
fn distinguishes_llvm_invalid_encodings_from_xenora_subset_rejections() {
    let malformed: &[&[u32]] = &[
        &[0xffff_ffff],
        &[0xe030_2000],
        &[0xd525_0001],
        &[0xd51a_0001],
        &[0xd516_0001],
    ];
    let outside_subset: &[&[u32]] = &[
        &[0x7e04_026b],                                        // VOP1 VCC_HI source
        &[0x7da2_0501],                                        // v_cmpx_eq_u32_e32
        &[0xd482_006a, 0x0002_0501],                           // v_cmp_eq_i32_e64 with SRC2 = 0
        &[0x8788_0908],                                        // s_and_b64
        &[0x8008_ffff, 0x1234_5678],                           // SOP2 with two literal sources
        &[0x806c_0908],                                        // SOP2 TTMP destination
        &[0x807e_0908],                                        // SOP2 EXEC_LO destination
        &[0x806a_0908],                                        // SOP2 VCC_LO destination
        &[0x3803_fe80],                                        // OR with an inline SRC0
        &[0x3803_fe08],                                        // OR with an SGPR SRC0
        &[0x3803_feff, 0xdead_beef],                           // OR with a literal SRC0
        &[0x3803_fef9, 0x0606_0601],                           // OR SDWA
        &[0x3402_0480],                                        // Shift with inline SRC0
        &[0x2dff_fe08],                                        // Shift with SGPR SRC0
        &[0x3402_04ff, 0xdead_beef],                           // Shift with literal SRC0
        &[0x3402_04f9, 0x0606_0601],                           // Shift SDWA
        &[0x3602_0680],                                        // VOP2 inline source
        &[0xbf8c_3f71],                                        // Different wait counter
        &[0xbf82_0001, 0xbf81_0000],                           // Branch to EOF
        &[0xbf84_0001, 0x7e04_02ff, 0x1234_5678, 0xbf81_0000], // Branch into literal
    ];
    for (words, llvm_accepts) in malformed
        .iter()
        .map(|words| (words, false))
        .chain(outside_subset.iter().map(|words| (words, true)))
    {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(decode(Architecture::Gfx1030, &bytes).unwrap_err().offset, 0);
        assert_eq!(xenora_ref::decode(&bytes).unwrap_err().offset, 0);
        let output = llvm_disassemble(&bytes);
        if llvm_accepts {
            assert_llvm_success(&output);
            assert!(!output.stdout.is_empty());
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("invalid instruction encoding")
            );
            assert!(output.stdout.is_empty());
        }
    }
    eprintln!(
        "{} malformed and {} out-of-subset LLVM probes",
        malformed.len(),
        outside_subset.len()
    );
}

fn literal_bits(text: &str) -> Option<u32> {
    let digits = text
        .strip_prefix("lit(")?
        .strip_suffix(')')?
        .strip_prefix("0x")?;
    u32::from_str_radix(digits, 16).ok()
}

fn normalize_llvm_assembly(assembly: &str, next_offset: usize) -> String {
    let (mnemonic, operands) = assembly.split_once(' ').unwrap_or((assembly, ""));
    match mnemonic {
        "s_waitcnt_vscnt" if operands == "null, 0x0" => format!("{mnemonic} null, 0"),
        "s_branch" | "s_cbranch_scc0" | "s_cbranch_execz" | "s_cbranch_execnz"
        | "s_cbranch_vccz" => {
            // LLVM displays the immediate as its unsigned 16-bit encoding.
            // The guide defines a signed dword displacement from the next word.
            let displacement = operands
                .parse::<u16>()
                .map(|bits| bits as i16)
                .or_else(|_| operands.parse::<i16>())
                .unwrap();
            let target = usize::try_from(next_offset as i64 + i64::from(displacement) * 4).unwrap();
            format!("{mnemonic} -> 0x{target:04x}")
        }
        // VOPC, registry VOP2 and the VOP1 integer to binary32 conversions
        // print SRC0 as bits.
        mnemonic
            if mnemonic.starts_with("v_cmp_")
                || mnemonic.starts_with("v_cvt_f32_")
                || VectorAluOp::ALL
                    .iter()
                    .any(|op| op.assembly_name() == mnemonic) =>
        {
            let mut parts: Vec<String> = operands.split(", ").map(str::to_owned).collect();
            let src = if parts.len() == 5 { 2 } else { 1 };
            parts[src] = match literal_bits(&parts[src]) {
                Some(bits) => format!("0x{bits:x}"),
                None => parts[src].parse::<i32>().map_or_else(
                    |_| parts[src].clone(),
                    |value| format!("0x{:x}", value as u32),
                ),
            };
            format!("{mnemonic} {}", parts.join(", "))
        }
        "v_mov_b32_e32" => {
            let (destination, source) = operands.split_once(", ").unwrap();
            let normalized = match source {
                "1.0" => "0x3f800000".to_owned(),
                literal if literal_bits(literal).is_some() => {
                    format!("0x{:x}", literal_bits(literal).unwrap())
                }
                _ => source.parse::<i32>().map_or_else(
                    |_| source.to_owned(),
                    |value| format!("0x{:x}", value as u32),
                ),
            };
            format!("{mnemonic} {destination}, {normalized}")
        }
        "s_mov_b32" | "s_cmp_eq_u32" => {
            let (left, right) = operands.split_once(", ").unwrap();
            let scalar = |operand: &str| match literal_bits(operand) {
                Some(bits) => match bits as i32 {
                    inline @ -16..=64 => inline.to_string(),
                    _ => format!("0x{bits:x}"),
                },
                None => operand.to_owned(),
            };
            format!("{mnemonic} {}, {}", scalar(left), scalar(right))
        }
        "s_add_u32" | "s_sub_u32" | "s_add_i32" | "s_sub_i32" | "s_addc_u32" | "s_subb_u32"
        | "s_and_b32" | "s_or_b32" | "s_xor_b32" => {
            let scalar = |operand: &str| match literal_bits(operand) {
                Some(bits) => match bits as i32 {
                    inline @ -16..=64 => inline.to_string(),
                    _ => format!("0x{bits:x}"),
                },
                None => operand.to_owned(),
            };
            let operands: Vec<_> = operands.split(", ").map(scalar).collect();
            format!("{mnemonic} {}", operands.join(", "))
        }
        _ => assembly.to_owned(),
    }
}

#[test]
fn displays_decoded_instructions_and_decode_errors() {
    let decoded = DecodedInstruction {
        offset: 0x1a,
        byte_len: 4,
        instruction: Instruction::EndProgram,
    };
    assert_eq!(decoded.to_string(), "001a: s_endpgm");
    for (error, expected) in [
        (
            DecodeError {
                offset: 0x10,
                kind: DecodeErrorKind::Truncated {
                    needed: 8,
                    available: 4,
                },
            },
            "gfx1030 decode at byte 0x10: instruction requires 8 bytes, found 4",
        ),
        (
            DecodeError {
                offset: 0,
                kind: DecodeErrorKind::UnsupportedOpcode { word: 0xdead_beef },
            },
            "gfx1030 decode at byte 0x0: unsupported opcode in 0xdeadbeef",
        ),
        (
            DecodeError {
                offset: 0,
                kind: DecodeErrorKind::UnsupportedForm {
                    mnemonic: "s_mov_b32",
                    detail: "expected a normal SGPR, M0, or EXEC/VCC destination",
                },
            },
            "gfx1030 decode at byte 0x0: unsupported s_mov_b32 form: expected a normal SGPR, M0, or EXEC/VCC destination",
        ),
        (
            DecodeError {
                offset: 0,
                kind: DecodeErrorKind::InvalidBranchTarget { target: 0x20 },
            },
            "gfx1030 decode at byte 0x0: branch target 0x20 is outside instruction boundaries",
        ),
    ] {
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn decodes_inline_negative_and_register_sources() {
    // s_mov_b32 s10, 5; s_mov_b32 s11, -3; v_mov_b32_e32 v2, 5;
    // v_mov_b32_e32 v2, -3; v_mov_b32_e32 v2, v1.
    let words = [
        0xbe8a_0385u32,
        0xbe8b_03c3,
        0x7e04_0285,
        0x7e04_02c3,
        0x7e04_0301,
    ];
    let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(
        decoded[0].instruction,
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 10,
            src: ScalarSource::Immediate(5)
        }
    );
    assert_eq!(
        decoded[1].instruction,
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 11,
            src: ScalarSource::Immediate(0xffff_fffd)
        }
    );
    assert_eq!(
        decoded[2].instruction,
        Instruction::MoveB32 {
            dst: 2,
            src: VectorSource::Immediate(5)
        }
    );
    assert_eq!(
        decoded[3].instruction,
        Instruction::MoveB32 {
            dst: 2,
            src: VectorSource::Immediate(0xffff_fffd)
        }
    );
    assert_eq!(
        decoded[4].instruction,
        Instruction::MoveB32 {
            dst: 2,
            src: VectorSource::Register(1)
        }
    );
}

#[test]
fn decodes_s_mov_b32_m0_from_llvm_words() {
    // s_mov_b32 m0, 0x5a5a0080. ADDTID uses only the low 16 bits.
    let words = [0xbefc_03ff_u32, 0x5a5a_0080];
    let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].byte_len, 8);
    assert_eq!(
        decoded[0].instruction.to_string(),
        "s_mov_b32 m0, 0x5a5a0080"
    );
    assert_eq!(
        decoded[0].instruction,
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 124,
            src: ScalarSource::Immediate(0x5a5a_0080),
        }
    );
    assert!(matches!(
        xenora_ref::decode(&bytes).unwrap()[0].op,
        Op::ScalarMove(124, _)
    ));
}

#[test]
fn accepts_scalar_destination_105_and_vgpr_zero_add_sources() {
    // s_mov_b32 s105, 0 is the highest normal SGPR destination.
    let valid = 0xbee9_0380u32.to_le_bytes();
    assert_eq!(
        decode(Architecture::Gfx1030, &valid).unwrap()[0].instruction,
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst: 105,
            src: ScalarSource::Immediate(0)
        }
    );
    // s_mov_b32 ttmp0, 0 selects a privileged destination.
    let invalid = 0xbeec_0380u32.to_le_bytes();
    assert_eq!(
        decode(Architecture::Gfx1030, &invalid).unwrap_err().kind,
        DecodeErrorKind::UnsupportedForm {
            mnemonic: "s_mov_b32",
            detail: "expected a normal SGPR, M0, or EXEC/VCC destination",
        }
    );

    // v_add_nc_u32_e64 v1, v0, v0 uses selector 256 (V0) for both sources.
    let words = [0xd525_0001u32, 0x0202_0100];
    let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap()[0].instruction,
        Instruction::VectorAluVop3 {
            op: VectorAluVop3Op::AddNcU32,
            dst: 1,
            src0: 0,
            src1: 0
        }
    );
}

#[test]
fn decode_at_resolves_branch_targets_from_the_stream_offset() {
    let decoded = decode_at(Architecture::Gfx1030, BITWISE_FIXTURE, 0x1c).unwrap();
    assert_eq!(decoded.offset, 0x1c);
    assert_eq!(decoded.byte_len, 4);
    assert_eq!(decoded.branch_target(), Some(0x3c));
    // Alone, the same branch still reports its stream target; only the whole
    // stream can say whether that target is an instruction boundary.
    let isolated = decode_at(Architecture::Gfx1030, &BITWISE_FIXTURE[..0x20], 0x1c).unwrap();
    assert_eq!(isolated.branch_target(), Some(0x3c));
    assert_eq!(
        decode_at(
            Architecture::Gfx1030,
            BITWISE_FIXTURE,
            BITWISE_FIXTURE.len()
        ),
        Err(DecodeError {
            offset: BITWISE_FIXTURE.len(),
            kind: DecodeErrorKind::Truncated {
                needed: 4,
                available: 0
            },
        })
    );
}

// llvm-mc -triple=amdgcn -mcpu=gfx1030 -show-encoding

const VOP3_INTEGER_SOURCE_WORD: u32 = 0x0202_ff00;

#[test]
fn decodes_registry_vop3_integer_encodings() {
    for (op, first) in VOP3_INTEGER_ENCODINGS {
        let bytes = [first.to_le_bytes(), VOP3_INTEGER_SOURCE_WORD.to_le_bytes()].concat();
        let decoded = decode(Architecture::Gfx1030, &bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].byte_len, 8);
        assert_eq!(
            decoded[0].instruction,
            Instruction::VectorAluVop3 {
                op,
                dst: 255,
                src0: 0,
                src1: 127,
            }
        );
    }
}

#[test]
fn decodes_vop3_integer_fixture() {
    use VectorAluVop3Op::*;

    let code = include_bytes!("../../../fixtures/rdna2/vop3-integer.bin");
    let decoded = decode(Architecture::Gfx1030, code).unwrap();
    let expected = [
        (MulI32I24, 2, 1, 1),
        (MulHiI32I24, 3, 2, 1),
        (MulU32U24, 4, 2, 1),
        (MulHiU32U24, 255, 4, 1),
        (MinI32, 6, 1, 2),
        (MaxI32, 7, 1, 4),
        (MinU32, 8, 3, 1),
        (MaxU32, 9, 255, 2),
        (XnorB32, 10, 1, 255),
        (SubNcU32, 11, 6, 10),
        (SubrevNcU32, 1, 1, 9),
        (LshrrevB32, 14, 1, 2),
        (AshrrevI32, 15, 1, 3),
        (LshlrevB32, 16, 1, 4),
        (AndB32, 17, 6, 10),
        (OrB32, 18, 7, 11),
        (XorB32, 19, 8, 9),
    ];
    let actual: Vec<_> = decoded
        .iter()
        .filter_map(|decoded| match decoded.instruction {
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } => Some((decoded.offset, decoded.byte_len, op, dst, src0, src1)),
            _ => None,
        })
        .collect();
    let expected: Vec<_> = expected
        .into_iter()
        .enumerate()
        .map(|(index, (op, dst, src0, src1))| (12 + 8 * index, 8, op, dst, src0, src1))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn rejects_registry_vop3_integer_modifiers_and_other_sources() {
    for (op, first) in VOP3_INTEGER_ENCODINGS {
        let second = VOP3_INTEGER_SOURCE_WORD;
        let reject = |first: u32, second: u32| {
            let bytes = [first.to_le_bytes(), second.to_le_bytes()].concat();
            let error = decode(Architecture::Gfx1030, &bytes)
                .expect_err(&format!("{op:?} accepted {first:#010x} {second:#010x}"));
            assert_eq!(error.offset, 0);
            assert!(matches!(
                error.kind,
                DecodeErrorKind::UnsupportedForm { mnemonic, .. }
                    if mnemonic == op.assembly_name()
            ));
        };

        // First word: ABS[10:8], OP_SEL[14:11], CLAMP[15].
        for bit in 8..=15 {
            reject(first | (1 << bit), second);
        }
        // Second word: OMOD[28:27], NEG[31:29].
        for bit in 27..=31 {
            reject(first, second | (1 << bit));
        }

        reject(first, second & !0x1ff); // SRC0 = s0
        reject(first, (second & !(0x1ff << 9)) | (128 << 9)); // SRC1 = inline zero
        reject(first, second | (1 << 18)); // SRC2 = inline one
    }
}

#[test]
fn decodes_sopk_immediates_and_rejects_non_sgpr_operands() {
    use xenora_decoder::ScalarImmediateCompareOp;
    let decode_word = |word: u32| decode(Architecture::Gfx1030, &word.to_le_bytes());
    // Words assembled by LLVM for gfx1030 (llvm-mc --show-encoding).
    // s_movk_i32 s8, 0x8000
    let decoded = decode_word(0xb008_8000).unwrap();
    assert_eq!(decoded[0].byte_len, 4);
    assert_eq!(
        decoded[0].instruction,
        Instruction::ScalarImmediate {
            op: ScalarImmediateOp::MovkI32,
            dst: 8,
            simm16: 0x8000
        }
    );
    // s_cmovk_i32 s105, 0xffff keeps the full 16 bits: the sign extension is
    // the translator's job, not the decoder's.
    assert_eq!(
        decode_word(0xb169_ffff).unwrap()[0].instruction,
        Instruction::ScalarImmediate {
            op: ScalarImmediateOp::CmovkI32,
            dst: 105,
            simm16: 0xffff
        }
    );
    // s_cmpk_gt_u32 s0, 0x1234 and s_cmpk_le_i32 s7, 0xffff read SDST s0-s7.
    assert_eq!(
        decode_word(0xb580_1234).unwrap()[0].instruction,
        Instruction::ScalarImmediateCompare {
            op: ScalarImmediateCompareOp::CmpkGtU32,
            src: 0,
            simm16: 0x1234
        }
    );
    assert_eq!(
        decode_word(0xb407_ffff).unwrap()[0].instruction,
        Instruction::ScalarImmediateCompare {
            op: ScalarImmediateCompareOp::CmpkLeI32,
            src: 7,
            simm16: 0xffff
        }
    );
    // s_addk_i32 s9, 0x7fff and s_mulk_i32 s105, 0
    assert_eq!(
        decode_word(0xb789_7fff).unwrap()[0].instruction,
        Instruction::ScalarImmediate {
            op: ScalarImmediateOp::AddkI32,
            dst: 9,
            simm16: 0x7fff
        }
    );
    assert_eq!(
        decode_word(0xb869_0000).unwrap()[0].instruction,
        Instruction::ScalarImmediate {
            op: ScalarImmediateOp::MulkI32,
            dst: 105,
            simm16: 0
        }
    );
    // vcc_lo, exec_lo, null and ttmp0 as SDST, and s_cmpk_eq_i32 m0: refused.
    for (word, mnemonic, detail) in [
        (
            0xb06a_0001,
            "s_movk_i32",
            "expected a normal SGPR destination",
        ),
        (
            0xb07e_0001,
            "s_movk_i32",
            "expected a normal SGPR destination",
        ),
        (
            0xb07d_0001,
            "s_movk_i32",
            "expected a normal SGPR destination",
        ),
        (
            0xb06c_0001,
            "s_movk_i32",
            "expected a normal SGPR destination",
        ),
        (
            0xb1fc_0001,
            "s_cmpk_eq_i32",
            "expected a normal SGPR operand",
        ),
    ] {
        assert_eq!(
            decode_word(word).unwrap_err().kind,
            DecodeErrorKind::UnsupportedForm { mnemonic, detail },
            "{word:#010x}"
        );
    }
    // Other SOPK opcodes (opcode 1 s_version, 17 s_getreg_b32) stay unsupported.
    for word in [0xb080_0000u32, 0xb888_0000] {
        assert!(decode_word(word).is_err(), "{word:#010x}");
    }
    // The fixed store fence is still the one decoded SOPK word outside the registry.
    assert_eq!(
        decode_word(0xbbfd_0000).unwrap()[0].instruction,
        Instruction::WaitStore
    );
}

fn reference_vector_f16_vop3(op: VectorF16Vop3Op) -> VectorF16 {
    match op {
        VectorF16Vop3Op::AddF16 => VectorF16::Add,
        VectorF16Vop3Op::SubF16 => VectorF16::Subtract,
        VectorF16Vop3Op::SubrevF16 => VectorF16::SubtractReverse,
        VectorF16Vop3Op::MulF16 => VectorF16::Multiply,
        VectorF16Vop3Op::FmacF16 => VectorF16::MultiplyAdd,
        VectorF16Vop3Op::MinF16 => VectorF16::Minimum,
        VectorF16Vop3Op::MaxF16 => VectorF16::Maximum,
    }
}

fn reference_vector_f16(op: VectorAluOp) -> VectorF16 {
    match op {
        VectorAluOp::AddF16 => VectorF16::Add,
        VectorAluOp::SubF16 => VectorF16::Subtract,
        VectorAluOp::SubrevF16 => VectorF16::SubtractReverse,
        VectorAluOp::MulF16 => VectorF16::Multiply,
        VectorAluOp::MinF16 => VectorF16::Minimum,
        VectorAluOp::MaxF16 => VectorF16::Maximum,
        VectorAluOp::FmacF16 => VectorF16::MultiplyAdd,
        _ => panic!("{op:?} is not a VOP2 binary16 form"),
    }
}

const VOP3_INTEGER_ENCODINGS: [(VectorAluVop3Op, u32); 17] = [
    // v_mul_i32_i24_e64 v255, v0, v127        ; encoding: [0xff,0x00,0x09,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MulI32I24, 0xd50900ff),
    // v_mul_hi_i32_i24_e64 v255, v0, v127     ; encoding: [0xff,0x00,0x0a,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MulHiI32I24, 0xd50a00ff),
    // v_mul_u32_u24_e64 v255, v0, v127        ; encoding: [0xff,0x00,0x0b,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MulU32U24, 0xd50b00ff),
    // v_mul_hi_u32_u24_e64 v255, v0, v127     ; encoding: [0xff,0x00,0x0c,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MulHiU32U24, 0xd50c00ff),
    // v_min_i32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x11,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MinI32, 0xd51100ff),
    // v_max_i32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x12,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MaxI32, 0xd51200ff),
    // v_min_u32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x13,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MinU32, 0xd51300ff),
    // v_max_u32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x14,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::MaxU32, 0xd51400ff),
    // v_xnor_b32_e64 v255, v0, v127           ; encoding: [0xff,0x00,0x1e,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::XnorB32, 0xd51e00ff),
    // v_sub_nc_u32_e64 v255, v0, v127         ; encoding: [0xff,0x00,0x26,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::SubNcU32, 0xd52600ff),
    // v_subrev_nc_u32_e64 v255, v0, v127      ; encoding: [0xff,0x00,0x27,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::SubrevNcU32, 0xd52700ff),
    // v_lshrrev_b32_e64 v255, v0, v127        ; encoding: [0xff,0x00,0x16,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::LshrrevB32, 0xd51600ff),
    // v_ashrrev_i32_e64 v255, v0, v127        ; encoding: [0xff,0x00,0x18,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::AshrrevI32, 0xd51800ff),
    // v_lshlrev_b32_e64 v255, v0, v127        ; encoding: [0xff,0x00,0x1a,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::LshlrevB32, 0xd51a00ff),
    // v_and_b32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x1b,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::AndB32, 0xd51b00ff),
    // v_or_b32_e64 v255, v0, v127             ; encoding: [0xff,0x00,0x1c,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::OrB32, 0xd51c00ff),
    // v_xor_b32_e64 v255, v0, v127            ; encoding: [0xff,0x00,0x1d,0xd5,0x00,0xff,0x02,0x02]
    (VectorAluVop3Op::XorB32, 0xd51d00ff),
];

#[test]
fn phoenix_v36_expanded_decoder_regression() {
    assert_eq!(
        decode(Architecture::Gfx1030, &0xbf8c3f71u32.to_le_bytes()).unwrap()[0].instruction,
        Instruction::NativeWaitCounts {
            vm: 1,
            exp: 7,
            lgkm: 63,
        }
    );

    let cases: &[(&[u32], VectorAluOp, VectorSource)] = &[
        (
            &[0x36020680],
            VectorAluOp::AndB32,
            VectorSource::Immediate(0),
        ),
        (
            &[0x3803fe80],
            VectorAluOp::OrB32,
            VectorSource::Immediate(0),
        ),
        (&[0x3803fe08], VectorAluOp::OrB32, VectorSource::Scalar(8)),
        (
            &[0x3803feff, 0xdeadbeef],
            VectorAluOp::OrB32,
            VectorSource::Immediate(0xdeadbeef),
        ),
        (
            &[0x34020480],
            VectorAluOp::LshlrevB32,
            VectorSource::Immediate(0),
        ),
        (
            &[0x2dfffe08],
            VectorAluOp::LshrrevB32,
            VectorSource::Scalar(8),
        ),
        (
            &[0x340204ff, 0xdeadbeef],
            VectorAluOp::LshlrevB32,
            VectorSource::Immediate(0xdeadbeef),
        ),
        (
            &[0x100206f2],
            VectorAluOp::MulF32,
            VectorSource::Immediate(0x3f800000),
        ),
    ];

    for &(words, op, src0) in cases {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();

        assert_eq!(
            decode(Architecture::Gfx1030, &bytes).unwrap(),
            vec![DecodedInstruction {
                offset: 0,
                byte_len: (words.len() * 4) as u8,
                instruction: Instruction::VectorAlu {
                    op,
                    dst: ((words[0] >> 17) & 255) as u8,
                    src0,
                    src1: ((words[0] >> 9) & 255) as u8,
                },
            }],
            "instruction words: {words:x?}"
        );
    }
}
