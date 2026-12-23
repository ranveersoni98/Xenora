// Encoding-family dispatch for the gfx1030 decoder.
//
// RDNA 2 has no x86-style prefix bytes: the primary opcode is the top six bits
// of the first word (bits 31-26), so one table lookup selects the encoding
// family and each family runs only the checks that can match its words. The
// order of checks inside a family is the historical order of the linear chain,
// which is preserved as the reference decoder in `lib_parts/reference.rs`.

/// One entry per primary opcode: `first >> 26`.
fn decode_gfx1030(bytes: &[u8], offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    let first = word(bytes, 4)?;
    match first >> 26 {
        0x0f | 0x15 => decode_vop2_special(first, bytes),
        0x1f => decode_vop1_vopc(first, bytes, offset),
        0x21 => decode_sop2_high(first, bytes, offset),
        0x22 => decode_sop2_pair(first, bytes),
        0x2c | 0x2d => decode_sopk(first, bytes, offset),
        0x2e => decode_wait_vscnt(first, bytes),
        0x2f => decode_sop(first, bytes, offset),
        0x32 => decode_vintrp(first, bytes, offset),
        0x33 => decode_vop3p(first, bytes, offset),
        0x35 => decode_vop3(first, bytes, offset),
        0x36 => decode_ds(first, bytes, offset),
        0x37 => decode_flat(first, bytes, offset),
        0x38 => decode_mubuf(first, bytes),
        0x3a => decode_mtbuf(first, bytes, offset),
        0x3c => decode_mimg(first, bytes, offset),
        0x3d => decode_smem(first, bytes, offset),
        0x3e => decode_exp(first, bytes, offset),
        family if family < 0x20 => decode_vop2_family(first, bytes),
        family if family < 0x30 => decode_sop2_alu_family(first, bytes),
        _ => Err(DecodeErrorKind::UnsupportedOpcode { word: first }),
    }
}

fn decode_vop2_family(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(decoded) = decode_vop2(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_sop2_alu_family(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_vop2_special(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(native) = phoenix_v15_decode(first, bytes)? { return Ok(native); }
    if let Some(decoded) = decode_vop2(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_sop2_pair(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {


    // PHOENIX_V53_EXEC_RESTORE: GFX10 SOP2 register-pair bitwise forms.
    if let Some(op) = match first & 0xff80_0000 {
        0x8780_0000 => Some(0),
        0x8880_0000 => Some(1),
        0x8980_0000 => Some(2),
        0x8a80_0000 => Some(3),
        _ => None,
    } {
        let dst = ((first >> 16) & 127) as u8;
        let src0 = first as u8;
        let src1 = (first >> 8) as u8;
        let pair = |r: u8| r.is_multiple_of(2) && matches!(r, 0..=104 | 106 | 126);
        if !pair(dst) || !pair(src0) || !pair(src1) {
            return Err(unsupported(
                "s_logic_b64",
                "aligned normal, EXEC or VCC register pairs required",
            ));
        }
        return Ok((
            Instruction::NativeMaskLogic {
                dst,
                src0,
                src1,
                op,
            },
            4,
        ));
    }


    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_wait_vscnt(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    // S_WAITCNT_VSCNT is a SOPK-shaped word. The SOPK tables below and the
    // SOP2 fallback all key off bits 23-31, which this opcode mask fixes, and
    // every one of them misses for it (pinned by the
    // `s_waitcnt_vscnt_is_not_a_scalar_form` test below). Matching it first
    // avoids three registry lookups for the most common 0x2e word.
    if S_WAITCNT_VSCNT.matches(first) {
        return scalar_form(
            first,
            S_WAITCNT_VSCNT.byte_len(),
            0xbbfd_0000,
            Instruction::WaitStore,
            "expected null, 0",
        );
    }

    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateOp::from_word(first)
    }) {
        // SOPK: SIMM16 in bits 0-15, SDST in bits 16-22; the word has no literal.
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(unsupported(
                op.mnemonic(),
                "expected a normal SGPR destination",
            ));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediate { op, dst, simm16 }, 4));
    }

    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateCompareOp::from_word(first)
    }) {
        let src = ((first >> 16) & 0x7f) as u8;
        if src > 105 {
            return Err(unsupported(op.mnemonic(), "expected a normal SGPR operand"));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediateCompare { op, src, simm16 }, 4));
    }


    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }


    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

/// Pins the reordering in [`decode_wait_vscnt`]: for every word matching
/// `S_WAITCNT_VSCNT`, the SOPK and SOP2 lookups it now skips return `None`.
/// All three lookups read only bits 23-31 (the opcode mask fixes them), so the
/// single representative word covers the whole opcode range.
#[cfg(test)]
#[test]
fn s_waitcnt_vscnt_is_not_a_scalar_form() {
    let word = 0xbb80_0000;
    assert!(S_WAITCNT_VSCNT.matches(word));
    assert!(ScalarImmediateOp::from_word(word).is_none());
    assert!(ScalarImmediateCompareOp::from_word(word).is_none());
    assert!(ScalarAluOp::from_word(word).is_none());
}

/// The only forms in `phoenix_v16_decode`, `phoenix_v15_decode` and
/// `phoenix_v14_decode` whose first-word mask can match a VOP1/VOPC word
/// (primary opcode 0x1f): `v_cmpx_eq_u32`, `v_exp_f32` and `v_log_f32`.
/// Every other mask in those decoders names a different primary opcode.
fn phoenix_vop1_form(first: u32) -> bool {
    first & 0xfffe_01ff == 0x7da4_0080
        || first & 0xfe01_fe00 == 0x7e00_4a00
        || first & 0xfe01_fe00 == 0x7e00_4e00
}

fn decode_vop1_vopc(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // PHOENIX_V59_RCP: keep scalar/VGPR selectors and literal extent.
    if first & 0xfe01_fe00 == 0x7e00_5400 {
        let selector = first & 511;
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            (VectorSource::Immediate(bits), 4)
        } else {
            if !matches!(selector,0..=105|255..=511) {
                return Err(unsupported("v_rcp_f32", "unsupported special source"));
            }
            vector_src0(first, bytes, "v_rcp_f32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported("v_rcp_f32", "DPP requires wave lowering"));
        }
        return Ok((
            Instruction::NativeRcpF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        ));
    }

    // PHOENIX_V70_SQRT: GFX10 VOP1 opcode 51 (0x33, bits 9-16),
    // v_sqrt_f32 dst, src (LLVM V_SQRT_F32). Same source policy as rcp.
    if first & 0xfe01_fe00 == 0x7e00_6600 {
        let selector = first & 511;
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            (VectorSource::Immediate(bits), 4)
        } else {
            if !matches!(selector,0..=105|255..=511) {
                return Err(unsupported("v_sqrt_f32", "unsupported special source"));
            }
            vector_src0(first, bytes, "v_sqrt_f32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported("v_sqrt_f32", "DPP requires wave lowering"));
        }
        return Ok((
            Instruction::NativeSqrtF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        ));
    }

    // V77-D: GFX10 VOP1 v_cos_f32 (opcode 54, mask 0x7e006c00) and
    // v_sin_f32 (opcode 53, mask 0x7e006a00), same source policy as rcp.
    if first & 0xfe01_fe00 == 0x7e00_6c00 {
        let selector = first & 511;
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            (VectorSource::Immediate(bits), 4)
        } else {
            if !matches!(selector,0..=105|255..=511) {
                return Err(unsupported("v_cos_f32", "unsupported special source"));
            }
            vector_src0(first, bytes, "v_cos_f32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported("v_cos_f32", "DPP requires wave lowering"));
        }
        return Ok((
            Instruction::NativeCosF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        ));
    }

    if first & 0xfe01_fe00 == 0x7e00_6a00 {
        let selector = first & 511;
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            (VectorSource::Immediate(bits), 4)
        } else {
            if !matches!(selector,0..=105|255..=511) {
                return Err(unsupported("v_sin_f32", "unsupported special source"));
            }
            vector_src0(first, bytes, "v_sin_f32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported("v_sin_f32", "DPP requires wave lowering"));
        }
        return Ok((
            Instruction::NativeSinF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        ));
    }

    // PHOENIX_V70_READFIRSTLANE: GFX10 VOP1 opcode 2 (bits 9-16),
    // v_readfirstlane_b32 sDst, src. Same source-selector policy as the
    // reciprocal form above; the destination field is an SGPR.
    if first & 0xfe01_fe00 == 0x7e00_0400 {
        let selector = first & 511;
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            (VectorSource::Immediate(bits), 4)
        } else {
            if !matches!(selector,0..=105|255..=511) {
                return Err(unsupported(
                    "v_readfirstlane_b32",
                    "unsupported special source",
                ));
            }
            vector_src0(first, bytes, "v_readfirstlane_b32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported(
                "v_readfirstlane_b32",
                "DPP requires wave lowering",
            ));
        }
        return Ok((
            Instruction::NativeReadFirstLane {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        ));
    }

    // V77-D: GFX10 VOP1 v_cmpx_*_f32 (opcodes 16-30 in bits 25-17, the
    // VOPC relation order offset by 16; LLVM encodings cross-checked):
    // EXEC = compare(src0, vsrc1), src1 a raw VGPR number in bits 16-9.
    // The true-always form (31) has no VectorCompareOp variant and stays
    // rejected. Sources use vector_src0 policy (incl. literal extent).
    if (first >> 26) == 0x1f {
        use xenora_isa::VectorCompareOp::*;
        let rel = match (first >> 17) & 0x1ff {
            16 => Some(CmpFF32),
            17 => Some(CmpLtF32),
            18 => Some(CmpEqF32),
            19 => Some(CmpLeF32),
            20 => Some(CmpGtF32),
            21 => Some(CmpLgF32),
            22 => Some(CmpGeF32),
            23 => Some(CmpOF32),
            24 => Some(CmpUF32),
            25 => Some(CmpNgeF32),
            26 => Some(CmpNlgF32),
            27 => Some(CmpNgtF32),
            28 => Some(CmpNleF32),
            29 => Some(CmpNeqF32),
            30 => Some(CmpNltF32),
            _ => None,
        };
        if let Some(op) = rel {
            let (src0, len) = vector_src0(first, bytes, "v_cmpx_f32")?;
            if matches!(src0, VectorSource::Dpp(_)) {
                return Err(unsupported("v_cmpx_f32", "DPP requires wave lowering"));
            }
            return Ok((
                Instruction::NativeCmpxF32 {
                    op,
                    src0,
                    src1: ((first >> 9) & 255) as u8,
                },
                len,
            ));
        }
    }

    // CMPX writes EXEC, never VCC. Leave the existing inline-zero case intact.
    if first & 0xfffe_0000 == 0x7da4_0000 && first & 511 != 128 {
        let selector = first & 511;
        if !matches!(selector,0..=105|128..=208|255..=511) {
            return Err(unsupported("v_cmpx_eq_u32", "unsupported source selector"));
        }
        let (src0, len) = vector_src0(first, bytes, "v_cmpx_eq_u32")?;
        if matches!(src0, VectorSource::Dpp(_)) {
            return Err(unsupported("v_cmpx_eq_u32", "DPP source"));
        }
        return Ok((
            Instruction::NativeCmpxEqU32Mixed {
                src0,
                src1: ((first >> 9) & 255) as u8,
            },
            len,
        ));
    }

    // VOP1 V_NOP, canonical operand-free encoding only.
    if first == 0x7e00_0000 {
        return Ok((Instruction::VectorNop, 4));
    }

    // Only three masks in the phoenix decoders can match a primary opcode
    // 0x1f word; every other form they name belongs to another family. Skip
    // the three scans when none of the three can match.
    if phoenix_vop1_form(first) {
        if let Some(native) = phoenix_v16_decode(first, bytes)? {
            return Ok(native);
        }

        if let Some(native) = phoenix_v15_decode(first, bytes)? {
            return Ok(native);
        }

        // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
        // against LLVM 19. Unsupported modifier combinations stay rejected.
        if let Some(native) = phoenix_v14_decode(first, bytes)? {
            return Ok(native);
        }
    }

    if first & 0xfe00_0000 == 0x7e00_0000 && V_MOV_B32.matches(first) {
        return move_b32(first, bytes);
    }

    // AMD RDNA 2 ISA guide 13.3.2: VDST occupies bits 17–24 and SRC0 bits 0–8.
    if let Some(op) = masked(first & 0xfe00_0000 == 0x7e00_0000, || {
        VectorUnaryOp::from_word(first)
    }) {
        let dst = (first >> 17) as u8;
        // The guide does not define how a binary32 rounding form reads an
        // integer inline constant (selectors 128-208), so they are refused.
        match op.semantics().operands {
            OperandRule::Vop1F32 if matches!(first & 0x1ff, 129..=208) => {
                return Err(unsupported(
                    op.assembly_name(),
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
                ));
            }
            OperandRule::Vop1HalfToF32
            | OperandRule::Vop1HalfFromF32
            | OperandRule::Vop1HalfToInt
            | OperandRule::Vop1HalfRound
                if matches!(first & 0x1ff, 129..=208) =>
            {
                return Err(unsupported(
                    op.assembly_name(),
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                ));
            }
            // Integer unary ops do not read float inline constants
            // (selectors 240-248); the reference refuses them there.
            OperandRule::Vop1Vgpr if matches!(first & 0x1ff, 240..=248) => {
                return Err(unsupported(
                    op.assembly_name(),
                    "expected an integer source",
                ));
            }
            _ => {}
        }
        let (src, len) = vector_src0(first, bytes, op.assembly_name())?;
        return Ok((Instruction::VectorUnary { op, dst, src }, len));
    }

    if let Some(op) = masked(first & 0xfe00_0000 == 0x7e00_0000, || {
        VectorSwapOp::from_word(first)
    }) {
        if first & 0x100 == 0 {
            return Err(unsupported(
                op.assembly_name(),
                "expected a VGPR SRC0 for writeback",
            ));
        }
        let dst = (first >> 17) as u8;
        let src = first as u8;
        return Ok((Instruction::VectorSwap { op, dst, src }, 4));
    }

    if let Some(op) = masked(first & 0xfe00_0000 == 0x7c00_0000, || {
        VectorCompareOp::from_word(first)
    }) {
        return vector_compare(op, first, bytes);
    }

    if let Some(decoded) = decode_vop2(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_vop3(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // PHOENIX_V62_MIXED_F32: preserve operand classes and source modifiers.
    // Existing canonical VGPR-only forms retain their registry representation.
    if matches!(
        first & 0xffff0000,
        0xd5040000 | 0xd5050000 | 0xd5080000 | 0xd50f0000 | 0xd5100000
    ) {
        let second = word(bytes, 8)?;
        let x = second & 511;
        let y = (second >> 9) & 511;
        if !(first & 0xff00 == 0 && second >> 18 == 128 && x >= 256 && y >= 256) {
            let op = VectorAluVop3Op::from_word(first)
                .ok_or_else(|| unsupported("vop3_f32", "opcode"))?;
            let abs = ((first >> 8) & 7) as u8;
            let neg = ((second >> 29) & 7) as u8;
            // PHOENIX_V71_OMOD: OP_SEL (first bits 11-14) still refused;
            // CLAMP (bit 15) and OMOD (second bits 27-28) are transported.
            if first & 0x7800 != 0
                || abs & 4 != 0
                || neg & 4 != 0
                || !matches!((second >> 18) & 511, 0 | 128)
                || x == 255 && y == 255
            {
                return Err(unsupported(
                    op.assembly_name(),
                    "unsupported V62 output or unused-source modifiers",
                ));
            }
            let omod = ((second >> 27) & 3) as u8;
            let clamp = (first >> 15) & 1 != 0;
            let mut len = 8;
            let source = |r: u32, len: &mut u8| -> Result<VectorSource, DecodeErrorKind> {
                Ok(match r {
                    0..=105 => VectorSource::Scalar(r as u8),
                    128 => VectorSource::Immediate(0),
                    240..=248 => {
                        VectorSource::Immediate(phoenix_v13_fp32_inline(r).ok_or_else(|| {
                            unsupported(op.assembly_name(), "FP32 inline constant")
                        })?)
                    }
                    255 => {
                        *len = 12;
                        VectorSource::Immediate(word(bytes, 12)?)
                    }
                    256..=511 => VectorSource::Register(r as u8),
                    _ => {
                        return Err(unsupported(
                            op.assembly_name(),
                            "unsupported V62 source selector",
                        ));
                    }
                })
            };
            let src0 = source(x, &mut len)?;
            let src1 = source(y, &mut len)?;
            return Ok((
                Instruction::NativeBinaryF32Vop3 {
                    op,
                    dst: first as u8,
                    src0,
                    src1,
                    abs,
                    neg,
                    omod,
                    clamp,
                },
                len,
            ));
        }
    }

    // PHOENIX_V70_FMAC_VOP3: GFX10 VOP3A v_fmac_f32 (opcode 299,
    // bits 16-25 = 0x12b; RDNA2 meta V_FMAC_F32 bits 0xd52b0000):
    // vdst = vdst + vsrc0 * vsrc1, SRC2 unused. Maps to the existing
    // NativeFmacF32 contract (graphics lifter already executes the
    // accumulator form). ABS/NEG/OMOD/CLAMP modifiers ride along (V71);
    // OP_SEL bits (dword0 11-14) remain refused. Sources: scalar/VGPR/
    // fp32-inline, inline zero, or one literal word (selector 255).
    if first & 0xffff_0000 == 0xd52b_0000 {
        if (first >> 8) & 0x78 != 0 {
            return Err(unsupported(
                "v_fmac_f32",
                "VOP3 modifiers are outside the bounded contract",
            ));
        }
        let second = word(bytes, 8)?;
        fn fmac_src(sel: u32, bytes: &[u8], len: &mut u8) -> Result<VectorSource, DecodeErrorKind> {
            if sel == 255 {
                if *len > 8 {
                    return Err(unsupported("v_fmac_f32", "only one literal source"));
                }
                *len = 12;
                return Ok(VectorSource::Immediate(word(bytes, 12)?));
            }
            if let Some(bits) = phoenix_v13_fp32_inline(sel) {
                Ok(VectorSource::Immediate(bits))
            } else if sel == 128 {
                Ok(VectorSource::Immediate(0))
            } else if sel <= 105 {
                Ok(VectorSource::Scalar(sel as u8))
            } else if (256..=511).contains(&sel) {
                Ok(VectorSource::Register(sel as u8))
            } else {
                Err(unsupported("v_fmac_f32", "unsupported source selector"))
            }
        }
        let mut len = 8u8;
        let src0 = fmac_src(second & 0x1ff, bytes, &mut len)?;
        let src1 = fmac_src((second >> 9) & 0x1ff, bytes, &mut len)?;
        if !matches!((second >> 18) & 0x1ff, 0 | 128) {
            return Err(unsupported("v_fmac_f32", "SRC2 field must be zero"));
        }

        // PHOENIX_V71_OMOD: OMOD is dword1 bits 27-28 (0 none, 1 mul:2,
        // 2 mul:4, 3 div:2; LLVM SIOutMods), CLAMP is dword0 bit 15,
        // applied after OMOD. ABS/NEG source modifiers ride along.
        let abs = ((first >> 8) & 7) as u8;
        let neg = ((second >> 29) & 7) as u8;
        let omod = ((second >> 27) & 3) as u8;
        let clamp = (first >> 15) & 1 != 0;
        return Ok((
            Instruction::NativeFmacF32 {
                dst: (first & 255) as u8,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            },
            len,
        ));
    }

    // Keep existing canonical VGPR-only triple representation unchanged.
    // Decode mixed sources and abs/neg with the same operand rules as FMA.
    if matches!(first & 0xffff_0000, 0xd5510000 | 0xd5540000 | 0xd5570000) {
        let second = word(bytes, 8)?;
        let sels = [second & 511, (second >> 9) & 511, (second >> 18) & 511];
        if first & 0xff00 != 0 || second >> 27 != 0 || sels.iter().any(|x| *x < 256) {
            if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
                return Err(unsupported(
                    "v_min/max/med3_f32",
                    "OP_SEL, CLAMP or OMOD not admitted",
                ));
            }
            let mut sources = [VectorSource::Immediate(0); 3];
            let mut length = 8;
            for (i, selector) in sels.into_iter().enumerate() {
                sources[i] = match selector {
                    0..=105 => VectorSource::Scalar(selector as u8),
                    256..=511 => VectorSource::Register(selector as u8),
                    128..=192 => VectorSource::Immediate(selector - 128),
                    193..=208 => VectorSource::Immediate(192u32.wrapping_sub(selector)),
                    255 => {
                        length = 12;
                        VectorSource::Immediate(word(bytes, 12)?)
                    }
                    _ => {
                        VectorSource::Immediate(phoenix_v13_fp32_inline(selector).ok_or_else(
                            || unsupported("v_min/max/med3_f32", "unsupported source"),
                        )?)
                    }
                };
            }
            let mode = match first & 0xffff0000 {
                0xd5510000 => 0,
                0xd5540000 => 1,
                _ => 2,
            };
            return Ok((
                Instruction::NativeFloatTripleMixed {
                    dst: first as u8,
                    sources,
                    mode,
                    abs: ((first >> 8) & 7) as u8,
                    neg: ((second >> 29) & 7) as u8,
                },
                length,
            ));
        }
    }

    // PHOENIX_V50_SHADER_RESOURCE_RECOVERY: GFX10 V_FMA_F32 opcode 0x14b.
    if first & 0xffff_0000 == 0xd54b_0000 {
        let second = word(bytes, 8)?;
        if first & 0x7800 != 0 {
            return Err(unsupported("v_fma_f32", "OP_SEL needs explicit lowering"));
        }
        // PHOENIX_V71_OMOD: transported to the lifter (see FMAC note).
        let omod = ((second >> 27) & 3) as u8;
        let clamp = (first >> 15) & 1 != 0;
        let selectors = [second & 511, (second >> 9) & 511, (second >> 18) & 511];
        let mut sources = [VectorSource::Immediate(0); 3];
        let mut length = 8;
        for (i, selector) in selectors.into_iter().enumerate() {
            sources[i] = match selector {
                0..=105 => VectorSource::Scalar(selector as u8),
                256..=511 => VectorSource::Register(selector as u8),
                128..=192 => VectorSource::Immediate(selector - 128),
                193..=208 => VectorSource::Immediate(192u32.wrapping_sub(selector)),
                255 => {
                    length = 12;
                    VectorSource::Immediate(word(bytes, 12)?)
                }
                _ => VectorSource::Immediate(
                    phoenix_v13_fp32_inline(selector)
                        .ok_or_else(|| unsupported("v_fma_f32", "unsupported special source"))?,
                ),
            };
        }
        return Ok((
            Instruction::NativeFmaF32 {
                dst: first as u8,
                sources,
                abs: ((first >> 8) & 7) as u8,
                neg: ((second >> 29) & 7) as u8,
                omod,
                clamp,
            },
            length,
        ));
    }

    // PHOENIX_NATIVE_BATCH_V9: VOP3 V_NOP (opcode 0x180). On GFX10,
    // any source field selecting the literal consumes an additional dword,
    // including fields unused by the opcode. Do not lose instruction offsets.
    if first & 0xffff_0000 == 0xd580_0000 {
        let second = word(bytes, 8)?;
        let literal = [0, 9, 18]
            .into_iter()
            .any(|shift| ((second >> shift) & 0x1ff) == 255);
        if literal {
            word(bytes, 12)?;
        }
        return Ok((Instruction::VectorNop, if literal { 12 } else { 8 }));
    }

    if let Some(native) = phoenix_v17_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(native) = phoenix_v16_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(native) = phoenix_v15_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorCompareVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        let sdst = first as u8;
        if sdst > VCC_LO {
            return Err(unsupported(
                op.assembly_name(),
                "expected a destination of s0-s105 or vcc_lo",
            ));
        }
        // PHOENIX_V70_CMP_MIXED: guest cmp_e64 forms with scalar sources
        // (selectors below 256 in the decoder convention) and a zero SRC2.
        // The VGPR-only path below keeps its exact contract for the
        // both-VGPR forms it already accepts.
        {
            let sel0 = second & 0x1ff;
            let sel1 = (second >> 9) & 0x1ff;
            let sel2 = (second >> 18) & 0x1ff;
            let abs_mixed = ((first >> 8) & 0x7) as u8;
            let neg_mixed = ((second >> 29) & 0x7) as u8;
            let both_vgpr = sel0 >= 256 && sel1 >= 256 && sel2 == 128;
            if !both_vgpr
                && sel2 == 0
                && second & 0x1800_0000 == 0
                && neg_mixed & 0b100 == 0
                && abs_mixed & 0b100 == 0
            {
                fn mixed_src(
                    sel: u32,
                    bytes: &[u8],
                    len: &mut u8,
                ) -> Result<VectorSource, DecodeErrorKind> {
                    Ok(match sel {
                        0..=106 => VectorSource::Scalar(sel as u8),
                        128..=192 => VectorSource::Immediate(sel - 128),
                        193..=208 => VectorSource::Immediate(192u32.wrapping_sub(sel)),
                        240..=248 => {
                            VectorSource::Immediate(phoenix_v13_fp32_inline(sel).ok_or_else(
                                || unsupported("v_cmp_mixed", "fp32 inline constant"),
                            )?)
                        }
                        255 => {
                            *len = 12;
                            VectorSource::Immediate(word(bytes, 12)?)
                        }
                        256..=511 => VectorSource::Register(sel as u8),
                        _ => {
                            return Err(unsupported(
                                "v_cmp_mixed",
                                "unsupported compare source selector",
                            ));
                        }
                    })
                }
                let mut len = 8u8;
                let src0 = mixed_src(sel0, bytes, &mut len)?;
                let src1 = mixed_src(sel1, bytes, &mut len)?;
                if len == 12 && (sel0 == 255) == (sel1 == 255) && sel0 == 255 {
                    // Two literals cannot both fit the single extension word.
                    return Err(unsupported(
                        op.assembly_name(),
                        "mixed compare literal form",
                    ));
                }
                return Ok((
                    Instruction::NativeCmpVop3Mixed {
                        op,
                        sdst,
                        src0,
                        src1,
                        abs: abs_mixed,
                        neg: neg_mixed,
                    },
                    len,
                ));
            }
        }
        let (src0, src1) = vop3_cmp_vgpr2_sources(op.assembly_name(), first, second)?;
        let abs = ((first >> 8) & 0x7) as u8;
        let neg = ((second >> 29) & 0x7) as u8;
        if op.base().semantics().signedness != Signedness::Float && (abs != 0 || neg != 0) {
            return Err(unsupported(
                op.assembly_name(),
                "integer compare input modifiers are unsupported",
            ));
        }
        if abs & 0b100 != 0 || neg & 0b100 != 0 {
            return Err(unsupported(
                op.assembly_name(),
                "the unused SRC2 modifier bit must be clear",
            ));
        }
        return Ok((
            Instruction::VectorCompareVop3 {
                op,
                sdst,
                src0,
                src1,
                abs,
                neg,
            },
            8,
        ));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorCompareVop3PairOp::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        let sdst = first as u8;
        if sdst > VCC_LO {
            return Err(unsupported(
                op.assembly_name(),
                "expected a destination of s0-s105 or vcc_lo",
            ));
        }
        let (src0, src1) = vop3_cmp_vgpr2_sources(op.assembly_name(), first, second)?;
        if first & 0x700 != 0 || second & 0xe000_0000 != 0 || src0 == 255 || src1 == 255 {
            return Err(unsupported(
                op.assembly_name(),
                "integer pair compare modifiers and v255 pair bases are unsupported",
            ));
        }
        return Ok((
            Instruction::VectorCompareVop3Pair {
                op,
                sdst,
                src0,
                src1,
            },
            8,
        ));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorCndmaskVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return Ok((vop3_cndmask_vgpr(op, first, second)?, 8));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorCarryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return Ok((vop3sdst_carry_vcc(op, first, second)?, 8));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorTernaryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_f32_ternary(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorLdexpF16Vop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_ldexp_f16(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorPackF16Vop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_pack_f16(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorF16TernaryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_f16_ternary(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorF16Vop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_f16(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorFloatAluVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3_f32_legacy(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorIntegerTernaryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return phoenix_v11_int3(op, first, second, bytes);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorUnaryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return Ok((vop3_unary_vgpr(op, first, second)?, 8));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorAluVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return Ok((vop3_vgpr2(op, first, second)?, 8));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorMbcntOp::from_word(first)
    }) {
        // V_MBCNT_LO/HI_U32_B32 (guide 12.12, printed page 184): the count
        // reads ThreadPosition, never an implicit EXEC operand; a program
        // supplies the mask as SRC0 (ballot SGPR, `exec_lo`/`exec_hi`, or
        // `-1` for the lane number). The destination write is EXEC-gated
        // like every VALU result (guide 6.2.2). Modifiers are refused
        // rather than dropped, unused SRC2 must be zero or inline zero,
        // and at most one source may select the literal word.
        let second = word(bytes, 8)?;
        if first & 0xff00 != 0 || second >> 27 != 0 {
            return Err(unsupported(
                op.assembly_name(),
                "expected no VOP3 modifiers on mbcnt",
            ));
        }
        let x = second & 511;
        let y = (second >> 9) & 511;
        let z = (second >> 18) & 511;
        if !matches!(z, 0 | 128) {
            return Err(unsupported(
                op.assembly_name(),
                "expected unused SRC2 zero or inline zero on mbcnt",
            ));
        }
        if x == 255 && y == 255 {
            return Err(unsupported(
                op.assembly_name(),
                "only one source may select a literal",
            ));
        }
        let mut len = 8u8;
        let mut source = |bits: u32| -> Result<VectorSource, DecodeErrorKind> {
            Ok(match bits {
                0..=106 | 126 | 127 => VectorSource::Scalar(bits as u8),
                128..=192 => VectorSource::Immediate(bits - 128),
                193..=208 => VectorSource::Immediate(u32::from(192u16).wrapping_sub(bits)),
                255 => {
                    len = 12;
                    VectorSource::Immediate(word(bytes, 12)?)
                }
                256..=511 => VectorSource::Register(bits as u8),
                _ => {
                    return Err(unsupported(
                        op.assembly_name(),
                        "expected a VGPR, SGPR, vcc_lo, EXEC half, inline integer or literal mbcnt source",
                    ));
                }
            })
        };
        let src0 = source(x)?;
        let src1 = source(y)?;
        return Ok((
            Instruction::VectorMbcntVop3 {
                op,
                dst: first as u8,
                src0,
                src1,
            },
            len,
        ));
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xd400_0000, || {
        VectorBinaryVop3Op::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        // PHOENIX_FIRST_LIGHT_V12: preserve the register class of integer operands.
        let x = second & 511;
        let y = (second >> 9) & 511;
        if x >= 256 && y >= 256 && second >> 18 == 128 {
            return Ok((vop3_int2_vgpr(op, first, second)?, 8));
        }
        if first & 0xff00 != 0
            || second >> 18 != 0
            || !matches!(op.lowering(),VectorLowering::Binary(b) if !b.is_float() && !b.is_f16())
        {
            // VOP3 unused SRC2 is zero in the observed instruction. Also admit
            // the existing inline-zero convention below, never modifiers.
            if first & 0xff00 != 0
                || second >> 18 != 128
                || !matches!(op.lowering(),VectorLowering::Binary(b) if !b.is_float() && !b.is_f16())
            {
                return Err(unsupported(
                    op.assembly_name(),
                    "mixed VOP3 binary modifiers or operation",
                ));
            }
        }
        let (src0, a) = phoenix_v11_int_src(x, bytes, op.assembly_name())?;
        let (src1, b) = phoenix_v11_int_src(y, bytes, op.assembly_name())?;
        if matches!(src0, VectorSource::Scalar(106)) || matches!(src1, VectorSource::Scalar(106)) {
            return Err(unsupported(op.assembly_name(), "special scalar source"));
        }
        return Ok((
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst: first as u8,
                src0,
                src1,
            },
            a.max(b),
        ));
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_sop(first: u32, bytes: &[u8], offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // PHOENIX_V51_MASK_RESOURCE: GFX10 SOP1 pair forms, register operands only.
    if matches!(first & 0xff80_ff00, 0xbe80_0400 | 0xbe80_0a00) {
        let dst = ((first >> 16) & 127) as u8;
        let src = first as u8;
        let pair = |r: u8| r.is_multiple_of(2) && matches!(r, 0..=104 | 106 | 126);
        if !pair(dst) || !pair(src) {
            return Err(unsupported(
                "s_mov/wqm_b64",
                "requires an aligned SGPR, VCC or EXEC pair",
            ));
        }
        return Ok((
            Instruction::NativeMaskPair {
                dst,
                src,
                wqm: first & 0xff00 == 0x0a00,
            },
            4,
        ));
    }

    // PHOENIX_NATIVE_BATCH_V10: SOPP S_INST_PREFETCH is a cache hint.
    // The translated program is already resident; no guest state changes.
    if first & 0xffff_0000 == 0xbfa0_0000 {
        return Ok((Instruction::InstructionPrefetch { hint: first as u16 }, 4));
    }

    // SOPP S_NOP. The low immediate encodes the delay; scheduling delay has
    // no architectural side effects in this synchronous translator.
    if first & 0xffff_0000 == 0xbf80_0000 {
        let cycles = first as u16;
        // PHOENIX_V58_DESCRIPTOR_LIFETIME: reserved internal typed transfer transport.
        // Raw stage relocation rejects these tags before translating the input.
        let transfer_words = (cycles >> 7) & 31;
        let transfer_dst = cycles & 127;
        let transport = cycles & 0xf000 == 0x8000
            && matches!(transfer_words, 4 | 8 | 16)
            && transfer_dst.is_multiple_of(4)
            && transfer_dst + transfer_words <= 106;
        if cycles > 15 && !transport {
            return Err(unsupported("s_nop", "reserved delay bits"));
        }
        return Ok((Instruction::ScalarNop { cycles }, 4));
    }

    if let Some(native) = phoenix_v16_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(native) = phoenix_v15_decode(first, bytes)? {
        return Ok(native);
    }

    // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
    // against LLVM 19. Unsupported modifier combinations stay rejected.
    if let Some(native) = phoenix_v14_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(op) = masked(first & 0xff80_0000 == 0xbe80_0000, || {
        ScalarUnaryOp::from_word(first)
    }) {
        // SOP1: SSRC0 in bits 0-7, SDST in bits 16-22.
        let mnemonic = op.mnemonic();
        let dst = ((first >> 16) & 0x7f) as u8;
        match op.semantics().operands {
            OperandRule::Sop1Move if !matches!(dst, 0..=107 | 124 | 126..=127) => {
                return Err(unsupported(
                    mnemonic,
                    "expected a normal SGPR, M0, or EXEC/VCC destination",
                ));
            }
            OperandRule::Sop1Sgpr if dst > 105 => {
                return Err(unsupported(mnemonic, "expected a normal SGPR destination"));
            }
            OperandRule::Sop1Sgpr if matches!(first as u8, 106 | 107) => {
                return Err(unsupported(
                    mnemonic,
                    "VCC halves are not supported unary sources",
                ));
            }
            OperandRule::Sop1SaveExec if dst > 105 => {
                // Guide 5.3, printed page 33: an out-of-range destination leaves
                // no SGPR written, but SCC and EXEC are still written. The form
                // is refused here rather than executed with a discarded result.
                return Err(unsupported(mnemonic, "expected a normal SGPR destination"));
            }
            _ => {}
        }
        let (src, len) = scalar_source(first as u8, bytes, mnemonic)?;
        return Ok((Instruction::ScalarUnary { op, dst, src }, len));
    }

    if let Some(op) = masked(first & 0xff80_0000 == 0xbf00_0000, || {
        ScalarCompareOp::from_word(first)
    }) {
        let mnemonic = op.mnemonic();
        let src0_bits = first as u8;
        let src1_bits = (first >> 8) as u8;
        if op.width() == 64 {
            if src0_bits > 104
                || !src0_bits.is_multiple_of(2)
                || src1_bits > 104
                || !src1_bits.is_multiple_of(2)
            {
                return Err(unsupported(mnemonic, "expected an even normal SGPR pair"));
            }
            return Ok((
                Instruction::ScalarCompare {
                    op,
                    src0: ScalarSource::Register(src0_bits),
                    src1: ScalarSource::Register(src1_bits),
                },
                4,
            ));
        }
        if src0_bits == 255 && src1_bits == 255 {
            return Err(unsupported(
                mnemonic,
                "only one source may select a literal",
            ));
        }
        let (src0, len0) = scalar_source(src0_bits, bytes, mnemonic)?;
        let (src1, len1) = scalar_source(src1_bits, bytes, mnemonic)?;
        return Ok((
            Instruction::ScalarCompare { op, src0, src1 },
            len0.max(len1),
        ));
    }

    if let Some(op) = masked(first & 0xff80_0000 == 0xbf00_0000, || {
        ScalarBitTestOp::from_word(first)
    }) {
        let mnemonic = op.mnemonic();
        let src0_bits = first as u8;
        let src1_bits = (first >> 8) as u8;
        if op.width() == 64 {
            if src0_bits > 104 || !src0_bits.is_multiple_of(2) {
                return Err(unsupported(mnemonic, "expected an even normal SGPR pair"));
            }
        } else if src0_bits > 105 {
            return Err(unsupported(mnemonic, "expected a normal SGPR"));
        }
        if src1_bits > 105 {
            return Err(unsupported(mnemonic, "expected a normal SGPR"));
        }
        return Ok((
            Instruction::ScalarBitTest {
                op,
                src0: src0_bits,
                src1: src1_bits,
            },
            4,
        ));
    }

    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateOp::from_word(first)
    }) {
        // SOPK: SIMM16 in bits 0-15, SDST in bits 16-22; the word has no literal.
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(unsupported(
                op.mnemonic(),
                "expected a normal SGPR destination",
            ));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediate { op, dst, simm16 }, 4));
    }

    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateCompareOp::from_word(first)
    }) {
        let src = ((first >> 16) & 0x7f) as u8;
        if src > 105 {
            return Err(unsupported(op.mnemonic(), "expected a normal SGPR operand"));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediateCompare { op, src, simm16 }, 4));
    }

    if first == S_WAITCNT_LGKMCNT_0 {
        return Ok((Instruction::WaitScalarLoad, 4));
    }

    if first & 0xffff_0000 == 0xbf85_0000 {
        return Ok((
            Instruction::BranchSccNonzero {
                target: branch_target(first as u16, offset, "s_cbranch_scc1")?,
            },
            4,
        ));
    }

    // PHOENIX_V70_CMP_MIXED: SOPP opcode 7 (s_cbranch_vccnz) is not in the
    // generated SoppControlOp table; decode it directly like scc1 above.
    if first & 0xffff_0000 == 0xbf87_0000 {
        return Ok((
            Instruction::BranchVccNonzero {
                target: branch_target(first as u16, offset, "s_cbranch_vccnz")?,
            },
            4,
        ));
    }

    if let Some(op) = masked(first & 0xff80_0000 == 0xbf80_0000, || {
        SoppControlOp::from_word(first)
    }) {
        let immediate = first as u16;
        if op
            .required_immediate()
            .is_some_and(|exact| immediate != exact)
        {
            let detail = if op == SoppControlOp::EndProgram {
                "expected zero immediate"
            } else {
                "expected vmcnt(0) alone"
            };
            return Err(unsupported(op.mnemonic(), detail));
        }
        let instruction = op.decode(|| branch_target(immediate, offset, op.mnemonic()))?;
        return Ok((instruction, 4));
    }

    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_mimg(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // V77-D: NSA2 2D-array implicit-LOD sample (guest LLPC encoding:
    // word0 low byte 0x2a = DIM_2D_ARRAY with NSA addressing; bits
    // 19-12 differ between LLPC (0) and LLVM (0xC0) encodings and are
    // masked out, as is bit 20). Three coordinate VGPRs: u in word1
    // low byte, v and array slice in word2 bytes 0 and 1.
    if first & 0xffe0_00ff == 0xf080_002a {
        let second = word(bytes, 8)?;
        let extra = word(bytes, 12)?;
        let dst = (second >> 8) as u8;
        let u = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        let sampler = (((second >> 21) & 31) * 4) as u8;
        let dmask = ((first >> 8) & 15) as u8;
        if second & 0xfc00_0000 != 0
            || extra >> 16 != 0
            || dmask == 0
            || resource > 98
            || sampler > 102
            || u16::from(dst) + dmask.count_ones() as u16 > 256
        {
            return Err(unsupported(
                "image_sample_2darray",
                "unsupported descriptor, flags or result span",
            ));
        }
        let v = extra as u8;
        let array = ((extra >> 8) & 0xff) as u8;
        return Ok((
            Instruction::NativeImageSample2dArray {
                dst,
                coords: [u, v, array],
                resource,
                sampler,
                dmask,
            },
            12,
        ));
    }

    // PHOENIX_V55_OPERANDS: GFX10 2D implicit LOD, with either contiguous
    // VADDR or exactly one NSA extension word. Not an LZ sample.
    if matches!(first & !0xf00, 0xf0800008 | 0xf080000a) {
        let second = word(bytes, 8)?;
        let dst = (second >> 8) as u8;
        let u = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        let sampler = (((second >> 21) & 31) * 4) as u8;
        let dmask = ((first >> 8) & 15) as u8;
        if second & 0xfc00_0000 != 0
            || dmask == 0
            || resource > 98
            || sampler > 102
            || u16::from(dst) + dmask.count_ones() as u16 > 256
        {
            return Err(unsupported(
                "image_sample",
                "unsupported descriptor, flags or result span",
            ));
        }
        let (v, len) = if first & 2 != 0 {
            let extra = word(bytes, 12)?;
            if extra >> 8 != 0 {
                return Err(unsupported(
                    "image_sample",
                    "nonzero unused NSA address fields",
                ));
            }
            (extra as u8, 12)
        } else {
            (
                u.checked_add(1)
                    .ok_or_else(|| unsupported("image_sample", "coordinate span"))?,
                8,
            )
        };
        return Ok((
            Instruction::NativeImageSample2d {
                dst,
                coords: [u, v],
                resource,
                sampler,
                dmask,
            },
            len,
        ));
    }

    if let Some(native) = phoenix_v16_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(native) = phoenix_v15_decode(first, bytes)? {
        return Ok(native);
    }

    // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
    // against LLVM 19. Unsupported modifier combinations stay rejected.
    if let Some(native) = phoenix_v14_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(op) = masked(first & 0xfc00_0000 == 0xf000_0000, || {
        ImageSampleOp::from_word(first)
    }) {
        // Non-NSA MIMG is two dwords; the form never takes a literal.
        let len = 8;
        let second = word(bytes, len)?;
        let (dst, coord, resource, sampler, dmask, array2d, tfe) =
            image_sample_operands(first, second, op)?;
        return Ok((
            match op {
                ImageSampleOp::ImageSampleLz => Instruction::ImageSampleLz {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                ImageSampleOp::ImageSampleL => Instruction::ImageSampleL {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                ImageSampleOp::ImageSampleB => Instruction::ImageSampleB {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                ImageSampleOp::ImageSampleD => Instruction::ImageSampleD {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                ImageSampleOp::ImageGather4 => Instruction::ImageGather4 {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                ImageSampleOp::ImageLoad => Instruction::ImageLoad {
                    dst,
                    coord,
                    resource,
                    dmask,
                    array_coord: array2d.then_some(coord.wrapping_add(2)),
                    tfe,
                },
                ImageSampleOp::ImageLoadMip => Instruction::ImageLoadMip {
                    dst,
                    coord,
                    resource,
                    dmask,
                },
                ImageSampleOp::ImageStore => Instruction::ImageStore {
                    data: dst,
                    coord,
                    resource,
                    dmask,
                },
                ImageSampleOp::ImageStoreMip => Instruction::ImageStoreMip {
                    data: dst,
                    coord,
                    resource,
                    dmask,
                },
                ImageSampleOp::ImageGetResInfo => Instruction::ImageGetResInfo {
                    dst,
                    coord,
                    resource,
                    dmask,
                },
            },
            len,
        ));
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_smem(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // GFX10 S_LOAD: SOFFSET is a register selector in bits 57:63;
    // the observed variants use an unsigned register byte offset and a
    // nonnegative immediate. Preserve the register, do not use its number
    // as a byte offset. Negative immediates and cache flags remain rejected.
    if matches!(
        first & 0xfffc_0000,
        0xf400_0000 | 0xf404_0000 | 0xf408_0000 | 0xf40c_0000 | 0xf410_0000
    ) {
        let second = word(bytes, 8)?;
        let soffset = (second >> 25) as u8;
        if soffset <= 105 {
            let dst = ((first >> 6) & 127) as u8;
            let base = ((first & 63) * 2) as u8;
            let dwords = 1u8 << ((first >> 18) & 7);
            let offset = second & 0x001f_ffff;
            if first & 0x0003_e000 != 0
                || second & 0x01e0_0000 != 0
                || offset & 0x0010_0000 != 0
                || offset % 4 != 0
                || base > 104
                || u16::from(dst) + u16::from(dwords) > 106
            {
                return Err(unsupported(
                    "s_load_dword",
                    "dynamic address flags or register span",
                ));
            }
            return Ok((
                Instruction::NativeScalarPointerLoadReg {
                    dst,
                    base,
                    offset,
                    soffset,
                    dwords,
                },
                8,
            ));
        }
    }

    // SMEM S_LOAD_DWORD{,X2,X4,X8,X16}, immediate offset, null SOFFSET.
    // An SGPR pair is a raw address, never an S_BUFFER_LOAD descriptor quad.
    if matches!(
        first & 0xfffc_0000,
        0xf400_0000 | 0xf404_0000 | 0xf408_0000 | 0xf40c_0000 | 0xf410_0000
    ) {
        let second = word(bytes, 8)?;
        let dst = ((first >> 6) & 127) as u8;
        let base = ((first & 63) * 2) as u8;
        let dwords = 1u8 << ((first >> 18) & 7);
        let offset = second & 0x000f_ffff;
        if first & 0x0003_e000 != 0
            || second & 0xfff0_0000 != 0xfa00_0000
            || offset % 4 != 0
            || u16::from(dst) + u16::from(dwords) > 106
            || base > 104
        {
            return Err(unsupported(
                "s_load_dword",
                "unsupported SMEM address, offset or modifiers",
            ));
        }
        return Ok((
            Instruction::ScalarPointerLoad {
                dst,
                base,
                offset,
                dwords,
            },
            8,
        ));
    }

    if let Some(dwords) = scalar_buffer_load_dwords(first) {
        let second = word(bytes, 8)?;
        return Ok((scalar_buffer_load(first, second, dwords)?, 8));
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_flat(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if first >> 26 == 0x37 {
        for (opcode, global, load, dwords) in [
            (FLAT_LOAD_DWORD, false, true, 1_u8),
            (FLAT_LOAD_DWORDX4, false, true, 4),
            (FLAT_STORE_DWORD, false, false, 1),
            (FLAT_STORE_DWORDX4, false, false, 4),
            (GLOBAL_LOAD_DWORD, true, true, 1),
            (GLOBAL_LOAD_DWORDX4, true, true, 4),
            (GLOBAL_STORE_DWORD, true, false, 1),
            (GLOBAL_STORE_DWORDX4, true, false, 4),
        ] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = match (global, load, dwords) {
                    (false, true, 1) => "flat_load_dword",
                    (false, true, _) => "flat_load_dwordx4",
                    (false, false, 1) => "flat_store_dword",
                    (false, false, _) => "flat_store_dwordx4",
                    (true, true, 1) => "global_load_dword",
                    (true, true, _) => "global_load_dwordx4",
                    (true, false, 1) => "global_store_dword",
                    (true, false, _) => "global_store_dwordx4",
                };
                let (data, addr) = flat_operands(first, second, mnemonic, load, dwords)?;
                let instruction = match (global, load, dwords) {
                    (false, true, 1) => Instruction::FlatLoadDword { data, addr },
                    (false, true, _) => Instruction::FlatLoadDwordx4 { data, addr },
                    (false, false, 1) => Instruction::FlatStoreDword { data, addr },
                    (false, false, _) => Instruction::FlatStoreDwordx4 { data, addr },
                    (true, true, 1) => Instruction::GlobalLoadDword { data, addr },
                    (true, true, _) => Instruction::GlobalLoadDwordx4 { data, addr },
                    (true, false, 1) => Instruction::GlobalStoreDword { data, addr },
                    (true, false, _) => Instruction::GlobalStoreDwordx4 { data, addr },
                };
                return Ok((instruction, len));
            }
        }
        for (opcode, kind) in [
            (SCRATCH_LOAD_UBYTE, 0_u8),
            (SCRATCH_LOAD_SBYTE, 1),
            (SCRATCH_LOAD_USHORT, 2),
            (SCRATCH_LOAD_SSHORT, 3),
        ] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = match kind {
                    0 => "scratch_load_ubyte",
                    1 => "scratch_load_sbyte",
                    2 => "scratch_load_ushort",
                    _ => "scratch_load_sshort",
                };
                let (data, addr, imm) = scratch_operands(first, second, mnemonic, true, 1)?;
                let instruction = match kind {
                    0 => Instruction::ScratchLoadUbyte { data, addr, imm },
                    1 => Instruction::ScratchLoadSbyte { data, addr, imm },
                    2 => Instruction::ScratchLoadUshort { data, addr, imm },
                    _ => Instruction::ScratchLoadSshort { data, addr, imm },
                };
                return Ok((instruction, len));
            }
        }
        for (opcode, short) in [(SCRATCH_STORE_BYTE, false), (SCRATCH_STORE_SHORT, true)] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = if short {
                    "scratch_store_short"
                } else {
                    "scratch_store_byte"
                };
                let (data, addr, imm) = scratch_operands(first, second, mnemonic, false, 1)?;
                let instruction = if short {
                    Instruction::ScratchStoreShort { data, addr, imm }
                } else {
                    Instruction::ScratchStoreByte { data, addr, imm }
                };
                return Ok((instruction, len));
            }
        }
        for (opcode, load, dwords) in [
            (SCRATCH_LOAD_DWORD, true, 1_u8),
            (SCRATCH_LOAD_DWORDX2, true, 2),
            (SCRATCH_LOAD_DWORDX3, true, 3),
            (SCRATCH_LOAD_DWORDX4, true, 4),
            (SCRATCH_STORE_DWORD, false, 1),
            (SCRATCH_STORE_DWORDX2, false, 2),
            (SCRATCH_STORE_DWORDX3, false, 3),
            (SCRATCH_STORE_DWORDX4, false, 4),
        ] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = match (load, dwords) {
                    (true, 1) => "scratch_load_dword",
                    (true, 2) => "scratch_load_dwordx2",
                    (true, 3) => "scratch_load_dwordx3",
                    (true, _) => "scratch_load_dwordx4",
                    (false, 1) => "scratch_store_dword",
                    (false, 2) => "scratch_store_dwordx2",
                    (false, 3) => "scratch_store_dwordx3",
                    (false, _) => "scratch_store_dwordx4",
                };
                let (data, addr, imm) = scratch_operands(first, second, mnemonic, load, dwords)?;
                let instruction = match (load, dwords) {
                    (true, 1) => Instruction::ScratchLoadDword { data, addr, imm },
                    (true, 2) => Instruction::ScratchLoadDwordx2 { data, addr, imm },
                    (true, 3) => Instruction::ScratchLoadDwordx3 { data, addr, imm },
                    (true, _) => Instruction::ScratchLoadDwordx4 { data, addr, imm },
                    (false, 1) => Instruction::ScratchStoreDword { data, addr, imm },
                    (false, 2) => Instruction::ScratchStoreDwordx2 { data, addr, imm },
                    (false, 3) => Instruction::ScratchStoreDwordx3 { data, addr, imm },
                    (false, _) => Instruction::ScratchStoreDwordx4 { data, addr, imm },
                };
                return Ok((instruction, len));
            }
        }
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_ds(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(op) = masked(first & 0xfc00_0000 == 0xd800_0000, || {
        DataShareOp::from_word(first)
    }) {
        // Guide section 13.5.1: OFFSET0/OFFSET1 are the low bytes,
        // bit 16 is reserved clear, bit 17 is GDS (outside the LDS subset),
        // and the second word carries byte-wise VGPR operand fields.
        if first & 0x0003_0000 != 0 {
            return Err(unsupported(
                op.mnemonic(),
                "expected LDS with reserved bit 16 and GDS clear",
            ));
        }
        let len = 8;
        let second = word(bytes, len)?;
        let [addr, data0, data1, vdst] = second.to_le_bytes();
        let combined = (first & 0xffff) as u16;
        let offset0 = first as u8;
        let offset1 = (first >> 8) as u8;
        let instruction = match op {
            DataShareOp::WriteB32 => Instruction::DataShareWrite {
                addr,
                data0,
                offset: combined,
            },
            DataShareOp::SwizzleB32 => {
                if data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS DATA0 and DATA1 to be zero",
                    ));
                }
                // Guide section 12.13.1: the example and pseudocode do not
                // agree on the source-lane mapping of nonzero rotate masks.
                if (0xc000..0xe000).contains(&combined) && combined & 31 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "masked DS_SWIZZLE rotate is outside the verified domain",
                    ));
                }
                Instruction::DataShareSwizzle {
                    dst: vdst,
                    data: addr,
                    pattern: combined,
                }
            }
            DataShareOp::PermuteB32 | DataShareOp::BpermuteB32 => {
                if data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS DATA1 to be zero",
                    ));
                }
                Instruction::DataSharePermute {
                    dst: vdst,
                    addr,
                    data0,
                    offset: combined,
                    scatter: op == DataShareOp::PermuteB32,
                }
            }
            DataShareOp::WriteAddTidB32 => {
                if addr != 0 || data1 != 0 || vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareWriteAddTid {
                    data0,
                    offset: combined,
                }
            }
            DataShareOp::ReadAddTidB32 => {
                if addr != 0 || data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareReadAddTid {
                    dst: vdst,
                    offset: combined,
                }
            }
            DataShareOp::WriteB8 | DataShareOp::WriteB16 => {
                if data1 != 0 || vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS data and destination fields to be zero",
                    ));
                }
                let width = match op {
                    DataShareOp::WriteB8 => DataShareWriteWidth::Byte,
                    DataShareOp::WriteB16 => DataShareWriteWidth::Halfword,
                    _ => unreachable!(),
                };
                Instruction::DataShareWriteNarrow {
                    addr,
                    data0,
                    offset: combined,
                    width,
                }
            }
            DataShareOp::WriteB8D16Hi | DataShareOp::WriteB16D16Hi => {
                if data1 != 0 || vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS data and destination fields to be zero",
                    ));
                }
                Instruction::DataShareWriteD16High {
                    addr,
                    data0,
                    offset: combined,
                    width: if op == DataShareOp::WriteB8D16Hi {
                        DataShareWriteWidth::Byte
                    } else {
                        DataShareWriteWidth::Halfword
                    },
                }
            }
            DataShareOp::Write2B32 | DataShareOp::Write2St64B32 => {
                if op == DataShareOp::Write2St64B32 && vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS destination field to be zero",
                    ));
                }
                Instruction::DataShareWrite2 {
                    addr,
                    data0,
                    data1,
                    offset0,
                    offset1,
                    stride: if op == DataShareOp::Write2St64B32 {
                        DataSharePairStride::St64
                    } else {
                        DataSharePairStride::Dword
                    },
                }
            }
            DataShareOp::ReadB32 => Instruction::DataShareRead {
                dst: vdst,
                addr,
                offset: combined,
            },
            DataShareOp::ReadI8
            | DataShareOp::ReadU8
            | DataShareOp::ReadI16
            | DataShareOp::ReadU16 => {
                if data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS data fields to be zero",
                    ));
                }
                let width = match op {
                    DataShareOp::ReadI8 => DataShareReadWidth::I8,
                    DataShareOp::ReadU8 => DataShareReadWidth::U8,
                    DataShareOp::ReadI16 => DataShareReadWidth::I16,
                    DataShareOp::ReadU16 => DataShareReadWidth::U16,
                    _ => unreachable!("only narrow LDS reads reach this branch"),
                };
                Instruction::DataShareReadNarrow {
                    dst: vdst,
                    addr,
                    offset: combined,
                    width,
                }
            }
            DataShareOp::ReadU8D16
            | DataShareOp::ReadU8D16Hi
            | DataShareOp::ReadI8D16
            | DataShareOp::ReadI8D16Hi
            | DataShareOp::ReadU16D16
            | DataShareOp::ReadU16D16Hi => {
                if data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS data fields to be zero",
                    ));
                }
                let (width, high) = match op {
                    DataShareOp::ReadU8D16 => (DataShareD16ReadWidth::U8, false),
                    DataShareOp::ReadU8D16Hi => (DataShareD16ReadWidth::U8, true),
                    DataShareOp::ReadI8D16 => (DataShareD16ReadWidth::I8, false),
                    DataShareOp::ReadI8D16Hi => (DataShareD16ReadWidth::I8, true),
                    DataShareOp::ReadU16D16 => (DataShareD16ReadWidth::U16, false),
                    DataShareOp::ReadU16D16Hi => (DataShareD16ReadWidth::U16, true),
                    _ => unreachable!("only D16 reads reach this branch"),
                };
                Instruction::DataShareReadD16 {
                    dst: vdst,
                    addr,
                    offset: combined,
                    width,
                    high,
                }
            }
            DataShareOp::Read2B32 | DataShareOp::Read2St64B32 => {
                if vdst == u8::MAX {
                    return Err(unsupported(
                        op.mnemonic(),
                        "VDST must start a two-register pair",
                    ));
                }
                if op == DataShareOp::Read2St64B32 && (data0 != 0 || data1 != 0) {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS data fields to be zero",
                    ));
                }
                Instruction::DataShareRead2 {
                    dst: vdst,
                    addr,
                    offset0,
                    offset1,
                    stride: if op == DataShareOp::Read2St64B32 {
                        DataSharePairStride::St64
                    } else {
                        DataSharePairStride::Dword
                    },
                }
            }
            DataShareOp::ReadB64 | DataShareOp::ReadB96 | DataShareOp::ReadB128 => {
                let width = match op {
                    DataShareOp::ReadB64 => DataShareWideWidth::B64,
                    DataShareOp::ReadB96 => DataShareWideWidth::B96,
                    _ => DataShareWideWidth::B128,
                };
                if data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS fields to be zero",
                    ));
                }
                if u16::from(vdst) + u16::from(width.dwords()) > 256 {
                    return Err(unsupported(op.mnemonic(), "VGPR span exceeds v255"));
                }
                Instruction::DataShareReadWide {
                    dst: vdst,
                    addr,
                    offset: combined,
                    width,
                }
            }
            DataShareOp::WriteB64 | DataShareOp::WriteB96 | DataShareOp::WriteB128 => {
                let width = match op {
                    DataShareOp::WriteB64 => DataShareWideWidth::B64,
                    DataShareOp::WriteB96 => DataShareWideWidth::B96,
                    _ => DataShareWideWidth::B128,
                };
                if data1 != 0 || vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS fields to be zero",
                    ));
                }
                if u16::from(data0) + u16::from(width.dwords()) > 256 {
                    return Err(unsupported(op.mnemonic(), "VGPR span exceeds v255"));
                }
                Instruction::DataShareWriteWide {
                    data0,
                    addr,
                    offset: combined,
                    width,
                }
            }
            DataShareOp::Write2B64 | DataShareOp::Write2St64B64 => {
                if vdst != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS destination field to be zero",
                    ));
                }
                if data0 == u8::MAX || (offset0 != offset1 && data1 == u8::MAX) {
                    return Err(unsupported(op.mnemonic(), "VGPR source pair exceeds v255"));
                }
                Instruction::DataShareWrite2Wide {
                    addr,
                    data0,
                    data1,
                    offset0,
                    offset1,
                    stride: if op == DataShareOp::Write2St64B64 {
                        DataSharePairStride::St64
                    } else {
                        DataSharePairStride::Dword
                    },
                }
            }
            DataShareOp::Read2B64 | DataShareOp::Read2St64B64 => {
                if data0 != 0 || data1 != 0 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused DS data fields to be zero",
                    ));
                }
                if vdst > 252 {
                    return Err(unsupported(
                        op.mnemonic(),
                        "VGPR destination span exceeds v255",
                    ));
                }
                Instruction::DataShareRead2Wide {
                    dst: vdst,
                    addr,
                    offset0,
                    offset1,
                    stride: if op == DataShareOp::Read2St64B64 {
                        DataSharePairStride::St64
                    } else {
                        DataSharePairStride::Dword
                    },
                }
            }
            DataShareOp::Wrxchg2RtnB32 | DataShareOp::Wrxchg2St64RtnB32 => {
                if vdst == u8::MAX {
                    return Err(unsupported(
                        op.mnemonic(),
                        "VDST must start a two-register pair",
                    ));
                }
                Instruction::DataShareAtomicExchange2 {
                    dst: vdst,
                    addr,
                    data0,
                    data1,
                    offset0,
                    offset1,
                    stride: if op == DataShareOp::Wrxchg2St64RtnB32 {
                        DataSharePairStride::St64
                    } else {
                        DataSharePairStride::Dword
                    },
                }
            }
            DataShareOp::AddU32 => Instruction::DataShareAtomicAdd {
                addr,
                data0,
                offset: combined,
            },
            DataShareOp::AddRtnU32 => Instruction::DataShareAtomicAddReturn {
                dst: vdst,
                addr,
                data0,
                offset: combined,
            },
            DataShareOp::AddF32 | DataShareOp::AddRtnF32 => {
                let returns = op == DataShareOp::AddRtnF32;
                if data1 != 0 || (!returns && vdst != 0) {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareAtomicAddF32 {
                    dst: returns.then_some(vdst),
                    addr,
                    data0,
                    offset: combined,
                }
            }
            DataShareOp::AndB32
            | DataShareOp::OrB32
            | DataShareOp::XorB32
            | DataShareOp::AndRtnB32
            | DataShareOp::OrRtnB32
            | DataShareOp::XorRtnB32 => {
                let (bitwise, dst) = match op {
                    DataShareOp::AndB32 => (DataShareBitwiseOp::And, None),
                    DataShareOp::OrB32 => (DataShareBitwiseOp::Or, None),
                    DataShareOp::XorB32 => (DataShareBitwiseOp::Xor, None),
                    DataShareOp::AndRtnB32 => (DataShareBitwiseOp::And, Some(vdst)),
                    DataShareOp::OrRtnB32 => (DataShareBitwiseOp::Or, Some(vdst)),
                    DataShareOp::XorRtnB32 => (DataShareBitwiseOp::Xor, Some(vdst)),
                    _ => unreachable!("only DS bitwise forms reach this branch"),
                };
                if data1 != 0 || (dst.is_none() && vdst != 0) {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareAtomicBitwise {
                    op: bitwise,
                    dst,
                    addr,
                    data0,
                    offset: combined,
                }
            }
            DataShareOp::MinI32
            | DataShareOp::MaxI32
            | DataShareOp::MinU32
            | DataShareOp::MaxU32
            | DataShareOp::MinRtnI32
            | DataShareOp::MaxRtnI32
            | DataShareOp::MinRtnU32
            | DataShareOp::MaxRtnU32 => {
                let (kind, dst) = match op {
                    DataShareOp::MinI32 => (DataShareMinMaxOp::MinI32, None),
                    DataShareOp::MaxI32 => (DataShareMinMaxOp::MaxI32, None),
                    DataShareOp::MinU32 => (DataShareMinMaxOp::MinU32, None),
                    DataShareOp::MaxU32 => (DataShareMinMaxOp::MaxU32, None),
                    DataShareOp::MinRtnI32 => (DataShareMinMaxOp::MinI32, Some(vdst)),
                    DataShareOp::MaxRtnI32 => (DataShareMinMaxOp::MaxI32, Some(vdst)),
                    DataShareOp::MinRtnU32 => (DataShareMinMaxOp::MinU32, Some(vdst)),
                    DataShareOp::MaxRtnU32 => (DataShareMinMaxOp::MaxU32, Some(vdst)),
                    _ => unreachable!("only DS min/max forms reach this branch"),
                };
                if data1 != 0 || (dst.is_none() && vdst != 0) {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareAtomicMinMax {
                    op: kind,
                    dst,
                    addr,
                    data0,
                    offset: combined,
                }
            }
            DataShareOp::SubU32
            | DataShareOp::RsubU32
            | DataShareOp::IncU32
            | DataShareOp::DecU32
            | DataShareOp::SubRtnU32
            | DataShareOp::RsubRtnU32
            | DataShareOp::IncRtnU32
            | DataShareOp::DecRtnU32 => {
                let (kind, dst) = match op {
                    DataShareOp::SubU32 => (DataShareArithmeticOp::Sub, None),
                    DataShareOp::RsubU32 => (DataShareArithmeticOp::Rsub, None),
                    DataShareOp::IncU32 => (DataShareArithmeticOp::Inc, None),
                    DataShareOp::DecU32 => (DataShareArithmeticOp::Dec, None),
                    DataShareOp::SubRtnU32 => (DataShareArithmeticOp::Sub, Some(vdst)),
                    DataShareOp::RsubRtnU32 => (DataShareArithmeticOp::Rsub, Some(vdst)),
                    DataShareOp::IncRtnU32 => (DataShareArithmeticOp::Inc, Some(vdst)),
                    DataShareOp::DecRtnU32 => (DataShareArithmeticOp::Dec, Some(vdst)),
                    _ => unreachable!("only DS arithmetic opcodes reach this branch"),
                };
                if data1 != 0 || (dst.is_none() && vdst != 0) {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareAtomicArithmetic {
                    op: kind,
                    dst,
                    addr,
                    data0,
                    offset: combined,
                }
            }
            DataShareOp::MskorB32
            | DataShareOp::MskorRtnB32
            | DataShareOp::CmpstB32
            | DataShareOp::CmpstRtnB32
            | DataShareOp::CmpstF32
            | DataShareOp::CmpstRtnF32
            | DataShareOp::WrxchgRtnB32 => {
                let (kind, dst) = match op {
                    DataShareOp::MskorB32 => (DataShareExchangeOp::MaskedOr, None),
                    DataShareOp::MskorRtnB32 => (DataShareExchangeOp::MaskedOr, Some(vdst)),
                    DataShareOp::CmpstB32 => (DataShareExchangeOp::CompareStore, None),
                    DataShareOp::CmpstRtnB32 => (DataShareExchangeOp::CompareStore, Some(vdst)),
                    DataShareOp::CmpstF32 => (DataShareExchangeOp::CompareStoreF32, None),
                    DataShareOp::CmpstRtnF32 => (DataShareExchangeOp::CompareStoreF32, Some(vdst)),
                    DataShareOp::WrxchgRtnB32 => (DataShareExchangeOp::Exchange, Some(vdst)),
                    _ => unreachable!(
                        "only DS exchange and conditional operations reach this branch"
                    ),
                };
                if (kind == DataShareExchangeOp::Exchange && data1 != 0)
                    || (dst.is_none() && vdst != 0)
                {
                    return Err(unsupported(
                        op.mnemonic(),
                        "expected unused LDS fields to be zero",
                    ));
                }
                Instruction::DataShareAtomicExchange {
                    op: kind,
                    dst,
                    addr,
                    data0,
                    data1: (kind != DataShareExchangeOp::Exchange).then_some(data1),
                    offset: combined,
                }
            }
        };
        return Ok((instruction, len));
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_exp(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
    // against LLVM 19. Unsupported modifier combinations stay rejected.
    if let Some(native) = phoenix_v14_decode(first, bytes)? {
        return Ok(native);
    }

    if first & 0xfc00_0000 == 0xf800_0000 && EXP.matches(first) {
        let len = EXP.byte_len();
        let sources = word(bytes, len)?.to_le_bytes();
        // RDNA 2 ISA Table 56. Match the four enable bits, compression,
        // reserved bits and the bounded target/DONE/VM combinations. DONE is
        // meaningful on pixel color exports: earlier MRT exports clear it and
        // the final export sets it.
        let enable = first & 0xf;
        let target_index = ((first >> 4) & 0x3f) as u8;
        let compressed = first & (1 << 10) != 0;
        let done = first & (1 << 11) != 0;
        let valid_mask = first & (1 << 12) != 0;
        let reserved = first & 0x03ff_e000 != 0;
        let target = if enable != 0xf || compressed || reserved {
            None
        } else {
            match target_index {
                0..=7 if valid_mask => Some(ExportTarget::RenderTarget {
                    index: target_index,
                    done,
                }),
                8 if valid_mask => Some(ExportTarget::Depth { done }),
                12 if done && !valid_mask => Some(ExportTarget::Position0),
                32..=39 if !done && !valid_mask => Some(ExportTarget::Parameter(target_index - 32)),
                _ => None,
            }
        };
        let Some(target) = target else {
            return Err(unsupported(
                "exp",
                "expected full uncompressed POS0 done, PARAM0-7, MRT0-7 vm, or MRTZ vm with DONE on the final export",
            ));
        };
        return Ok((Instruction::Export { target, sources }, len));
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_vop3p(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(op) = masked(first & 0xfc00_0000 == 0xcc00_0000, || {
        VectorPackedOp::from_word(first)
    }) {
        let second = word(bytes, 8)?;
        return vop3p_packed(op, first, second);
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_vintrp(first: u32, _bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if first & 0xfc03_0000 == 0xc802_0000 {
        let parameter = first as u8;
        if parameter > 2 {
            return Err(unsupported(
                "v_interp_mov_f32",
                "invalid parameter selector",
            ));
        }
        return Ok((
            Instruction::InterpolateMove {
                dst: (first >> 18) as u8,
                parameter,
                attribute: ((first >> 10) & 63) as u8,
                component: ((first >> 8) & 3) as u8,
            },
            4,
        ));
    }

    if first & 0xfc00_0000 == 0xc800_0000 {
        for (opcode, phase) in [
            (V_INTERP_P1_F32, InterpolationPhase::First),
            (V_INTERP_P2_F32, InterpolationPhase::Second),
        ] {
            if opcode.matches(first) {
                return Ok((
                    Instruction::Interpolate {
                        phase,
                        dst: (first >> 18) as u8,
                        coordinate: first as u8,
                        attribute: ((first >> 10) & 0x3f) as u8,
                        component: ((first >> 8) & 3) as u8,
                    },
                    opcode.byte_len(),
                ));
            }
        }
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_mtbuf(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if first & 0xfc00_0000 == 0xe800_0000 {
        let second = word(bytes, 8)?;
        return typed_buffer_operands(first, second);
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_sop2_high(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    // PHOENIX_V53_EXEC_RESTORE: GFX10 SOP2 register-pair bitwise forms.
    if let Some(op) = match first & 0xff80_0000 {
        0x8780_0000 => Some(0),
        0x8880_0000 => Some(1),
        0x8980_0000 => Some(2),
        0x8a80_0000 => Some(3),
        _ => None,
    } {
        let dst = ((first >> 16) & 127) as u8;
        let src0 = first as u8;
        let src1 = (first >> 8) as u8;
        let pair = |r: u8| r.is_multiple_of(2) && matches!(r, 0..=104 | 106 | 126);
        if !pair(dst) || !pair(src0) || !pair(src1) {
            return Err(unsupported(
                "s_logic_b64",
                "aligned normal, EXEC or VCC register pairs required",
            ));
        }
        return Ok((
            Instruction::NativeMaskLogic {
                dst,
                src0,
                src1,
                op,
            },
            4,
        ));
    }

    // S_CSELECT_B64 (SOP2 OP field 267): dst is an even-pair base in
    // bits 16-22; sources are 8-bit SOP2 fields holding SGPR pair bases
    // (even Register, incl. EXEC 126) or inline immediates. Literal
    // 64-bit sources (selector 255) are not modeled.
    if first & 0xff80_0000 == 0x8580_0000 {
        let dst = ((first >> 16) & 0x7f) as u8;
        if !dst.is_multiple_of(2) || dst > 104 {
            return Err(unsupported(
                "s_cselect_b64",
                "expected an even normal SGPR pair destination",
            ));
        }
        let src0_bits = first as u8;
        let src1_bits = (first >> 8) as u8;
        if src0_bits == 255 || src1_bits == 255 {
            return Err(unsupported(
                "s_cselect_b64",
                "literal 64-bit sources are not modeled",
            ));
        }
        // EXEC_LO (126) is the usual pair source and sits outside
        // scalar_source's normal-SGPR range; map it directly.
        let pair_source = |bits: u8| -> Result<(ScalarSource, u8), DecodeErrorKind> {
            if bits == 126 {
                Ok((ScalarSource::Register(126), 4))
            } else {
                scalar_source(bits, bytes, "s_cselect_b64")
            }
        };
        let (src0, len0) = pair_source(src0_bits)?;
        let (src1, len1) = pair_source(src1_bits)?;
        for src in [&src0, &src1] {
            if let ScalarSource::Register(r) = src
                && !r.is_multiple_of(2)
            {
                    return Err(unsupported(
                        "s_cselect_b64",
                        "expected an even SGPR pair source",
                    ));
            }
        }
        return Ok((
            Instruction::ScalarCselectB64 { dst, src0, src1 },
            len0.max(len1),
        ));
    }

    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_sopk(first: u32, bytes: &[u8], _offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateOp::from_word(first)
    }) {
        // SOPK: SIMM16 in bits 0-15, SDST in bits 16-22; the word has no literal.
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(unsupported(
                op.mnemonic(),
                "expected a normal SGPR destination",
            ));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediate { op, dst, simm16 }, 4));
    }

    if let Some(op) = masked(first & 0xf000_0000 == 0xb000_0000, || {
        ScalarImmediateCompareOp::from_word(first)
    }) {
        let src = ((first >> 16) & 0x7f) as u8;
        if src > 105 {
            return Err(unsupported(op.mnemonic(), "expected a normal SGPR operand"));
        }
        let simm16 = first as u16;
        return Ok((Instruction::ScalarImmediateCompare { op, src, simm16 }, 4));
    }

    if let Some(decoded) = decode_sop2_alu(first, bytes)? { return Ok(decoded); }
    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

fn decode_mubuf(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    const MUBUF_OPCODE_MASK: u32 = 0xfffc_0000;
    // MUBUF encodings only (111000); other families skip the width scans (larp gfx10 top-bits dispatch).
    if first >> 26 == 0x38 {
        let load_width = [
            (0xe020_0000, BufferLoadWidth::U8, "buffer_load_ubyte"),
            (0xe024_0000, BufferLoadWidth::S8, "buffer_load_sbyte"),
            (0xe028_0000, BufferLoadWidth::U16, "buffer_load_ushort"),
            (0xe02c_0000, BufferLoadWidth::S16, "buffer_load_sshort"),
            (0xe030_0000, BufferLoadWidth::Dword, "buffer_load_dword"),
        ]
        .into_iter()
        .find(|(bits, _, _)| first & MUBUF_OPCODE_MASK == *bits);
        if let Some((_, width, mnemonic)) = load_width {
            let len = 8;
            let second = word(bytes, len)?;
            let (data, index, resource, _) = buffer_operands(first, second, mnemonic, false)?;
            return Ok((
                Instruction::BufferLoad {
                    data,
                    index,
                    resource,
                    width,
                },
                len,
            ));
        }
        let store_width = [
            (0xe060_0000, BufferStoreWidth::Byte, "buffer_store_byte"),
            (0xe068_0000, BufferStoreWidth::Short, "buffer_store_short"),
            (0xe070_0000, BufferStoreWidth::Dword, "buffer_store_dword"),
        ]
        .into_iter()
        .find(|(bits, _, _)| first & MUBUF_OPCODE_MASK == *bits);
        if let Some((_, width, mnemonic)) = store_width {
            let len = 8;
            let second = word(bytes, len)?;
            let (data, index, resource, _) = buffer_operands(first, second, mnemonic, false)?;
            return Ok((
                Instruction::BufferStore {
                    data,
                    index,
                    resource,
                    width,
                },
                len,
            ));
        }
    }

    if let Some(native) = phoenix_v16_decode(first, bytes)? {
        return Ok(native);
    }

    if let Some(native) = phoenix_v15_decode(first, bytes)? {
        return Ok(native);
    }

    if first >> 26 == 0x38 {
        for (opcode, dwords, store) in [
            (BUFFER_LOAD_DWORDX2, 2_u8, false),
            (BUFFER_LOAD_DWORDX4, 4, false),
            (BUFFER_STORE_DWORDX2, 2, true),
            (BUFFER_STORE_DWORDX4, 4, true),
        ] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = if store {
                    if dwords == 2 {
                        "buffer_store_dwordx2"
                    } else {
                        "buffer_store_dwordx4"
                    }
                } else if dwords == 2 {
                    "buffer_load_dwordx2"
                } else {
                    "buffer_load_dwordx4"
                };
                let (data, index, resource, _) = buffer_operands(first, second, mnemonic, false)?;
                // RDNA 2 ISA §3.6.4: operations using VGPR pairs have no
                // alignment restrictions, and §3.6.1 requires only that the
                // whole destination span (VDST..VDST+3 for DWORDX4) be in
                // range. Multiword loads therefore admit any data register
                // with an in-range span; stores remain aligned in this subset.
                if (store && !data.is_multiple_of(dwords)) || data.checked_add(dwords - 1).is_none()
                {
                    return Err(unsupported(
                        mnemonic,
                        "expected an aligned consecutive VGPR range",
                    ));
                }
                let instruction = match (store, dwords) {
                    (false, 2) => Instruction::BufferLoad {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx2,
                    },
                    (false, _) => Instruction::BufferLoad {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx4,
                    },
                    (true, 2) => Instruction::BufferStore {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx2,
                    },
                    (true, _) => Instruction::BufferStore {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx4,
                    },
                };
                return Ok((instruction, len));
            }
        }
        for (opcode, cmpswap) in [(BUFFER_ATOMIC_CMPSWAP, true), (BUFFER_ATOMIC_ADD, false)] {
            if opcode.matches(first) {
                let len = opcode.byte_len();
                let second = word(bytes, len)?;
                let mnemonic = if cmpswap {
                    "buffer_atomic_cmpswap"
                } else {
                    "buffer_atomic_add"
                };
                let (data, index, resource, returning) =
                    buffer_operands(first, second, mnemonic, true)?;
                if cmpswap && (!data.is_multiple_of(2) || data == u8::MAX) {
                    return Err(unsupported(
                        mnemonic,
                        "expected an even consecutive VGPR pair",
                    ));
                }
                let instruction = if cmpswap {
                    Instruction::BufferAtomicCmpSwap {
                        data,
                        index,
                        resource,
                        returning,
                    }
                } else {
                    Instruction::BufferAtomicAdd {
                        data,
                        index,
                        resource,
                        returning,
                    }
                };
                return Ok((instruction, len));
            }
        }
    }

    // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
    // against LLVM 19. Unsupported modifier combinations stay rejected.
    if let Some(native) = phoenix_v14_decode(first, bytes)? {
        return Ok(native);
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

/// VOP2 forms (the `0x00..=0x1f` primary-opcode families). Returns `None`
/// when the word is not a VOP2 form this decoder models.
fn decode_vop2(first: u32, bytes: &[u8]) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    let Some(op) = masked(first & 0x8000_0000 == 0x0000_0000, || {
        VectorAluOp::from_word(first)
    }) else {
        return Ok(None);
    };

        // VOP2: SRC0 in bits 0-8, VSRC1 in bits 9-16, VDST in bits 17-24.
        let dst = ((first >> 17) & 0xff) as u8;
        let src1 = ((first >> 9) & 0xff) as u8;
        let (src0, len) =
            match op.operand_rule() {
                // A DPP extension still names a VGPR in its control dword.
                OperandRule::Vop2Vgpr2
                    if matches!(first & 0x1ff, SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16) =>
                {
                    dpp_source(first, bytes, first & 0x1ff, op.assembly_name())?
                }
                // Without DPP, `vop2_vgpr2` admits only a direct VGPR (256-511).
                // PHOENIX_FIRST_LIGHT_V13: mixed bitwise operands have integer semantics.
                OperandRule::Vop2Vgpr2
                    if matches!(
                        op,
                        VectorAluOp::LshlrevB32 | VectorAluOp::LshrrevB32 | VectorAluOp::AshrrevI32
                    ) || matches!(
                        op.lowering(),
                        VectorLowering::Binary(
                            VectorBinary::And
                                | VectorBinary::Or
                                | VectorBinary::Xor
                                | VectorBinary::Xnor
                        )
                    ) =>
                {
                    vector_src0(first, bytes, op.assembly_name())?
                }
                OperandRule::Vop2Vgpr2 => {
                    let (_, src0, _) = vop2_registers(first, op.assembly_name())?;
                    (VectorSource::Register(src0), 4)
                }
                OperandRule::Vop2Vgpr | OperandRule::Vop2Vcc => {
                    vector_src0(first, bytes, op.assembly_name())?
                }
                // Operand rule `vop2_f32`: the guide does not define how a binary32
                // form reads an integer inline constant (selectors 128-208).
                OperandRule::Vop2F32 | OperandRule::Vop2F32Legacy
                    if matches!(first & 0x1ff, 129..=208) =>
                {
                    return Err(unsupported(
                        op.assembly_name(),
                        "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
                    ));
                }
                OperandRule::Vop2F32 | OperandRule::Vop2F32Legacy
                    if matches!(first & 0x1ff, 240..=248) =>
                {
                    (
                        VectorSource::Immediate(phoenix_v13_fp32_inline(first & 511).ok_or_else(
                            || unsupported(op.assembly_name(), "inline FP32 selector"),
                        )?),
                        4,
                    )
                }
                OperandRule::Vop2F32 | OperandRule::Vop2F32Legacy => {
                    vector_src0(first, bytes, op.assembly_name())?
                }
                OperandRule::Vop2F16 => {
                    if matches!(first & 0x1ff, 129..=208) {
                        return Err(unsupported(
                            op.assembly_name(),
                            "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                        ));
                    }
                    vector_src0(first, bytes, op.assembly_name())?
                }
                _ => unreachable!("non-VOP2 operand rule for VOP2 instruction"),
            };
        Ok(Some((
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            },
            len,
        )))
}

/// SOP2 arithmetic forms (the `0x20..=0x2f` primary-opcode families).
fn decode_sop2_alu(first: u32, bytes: &[u8]) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    let Some(op) = masked(first & 0xc000_0000 == 0x8000_0000, || {
        ScalarAluOp::from_word(first)
    }) else {
        return Ok(None);
    };
    scalar_alu(op, first, bytes).map(Some)
}
