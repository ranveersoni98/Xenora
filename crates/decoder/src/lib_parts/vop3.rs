fn scalar_form(
    word: u32,
    byte_len: u8,
    expected: u32,
    instruction: Instruction,
    detail: &'static str,
) -> Result<(Instruction, u8), DecodeErrorKind> {
    if word == expected {
        Ok((instruction, byte_len))
    } else {
        Err(unsupported(instruction.mnemonic(), detail))
    }
}

fn vop3_f16(
    op: VectorF16Vop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    // Default modifier fields only: ABS/NEG clear, no OP_SEL, CLAMP or OMOD,
    // and the unused SRC2 field at inline zero.
    if first & 0xff00 != 0 || second & 0xf800_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected default binary16 modifier fields",
        ));
    }
    if !matches!((second >> 18) & 0x1ff, 0 | 128) {
        return Err(unsupported(mnemonic, "expected SRC2 inline zero"));
    }
    let mut src0_bits = second & 0x1ff;
    let mut src1_bits = (second >> 9) & 0x1ff;
    // The reversed-subtract form computes S1 - S0: swap the decoded sources so
    // the lifting keeps one operand order for every binary16 form.
    if matches!(op, VectorF16Vop3Op::SubrevF16) {
        std::mem::swap(&mut src0_bits, &mut src1_bits);
    }
    if src0_bits == 255 && src1_bits == 255 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    let mut len = 8;
    let source = |selector: u32, len: &mut u8| -> Result<VectorSource, DecodeErrorKind> {
        Ok(match selector {
            0..=106 => VectorSource::Scalar(selector as u8),
            256..=511 => VectorSource::Register(selector as u8),
            128 => VectorSource::Immediate(0),
            240..=248 => VectorSource::Immediate(phoenix_v13_fp32_inline(selector).unwrap()),
            255 => {
                *len = 12;
                VectorSource::Immediate(word(bytes, 12)?)
            }
            _ => {
                return Err(unsupported(
                    mnemonic,
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                ));
            }
        })
    };
    let src0 = source(src0_bits, &mut len)?;
    let src1 = source(src1_bits, &mut len)?;
    Ok((
        Instruction::VectorF16AluVop3 {
            op,
            dst: first as u8,
            src0,
            src1,
        },
        len,
    ))
}

fn vop3_f16_ternary(
    op: VectorF16TernaryVop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    if first & 0xff00 != 0 || second & 0x1800_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected default binary16 modifier fields",
        ));
    }
    let selectors = [
        second & 0x1ff,
        (second >> 9) & 0x1ff,
        (second >> 18) & 0x1ff,
    ];
    let mut len = 8;
    let mut literals = 0;
    let source =
        |selector: u32, len: &mut u8, literals: &mut u8| -> Result<VectorSource, DecodeErrorKind> {
            Ok(match selector {
                0..=106 => VectorSource::Scalar(selector as u8),
                256..=511 => VectorSource::Register(selector as u8),
                255 => {
                    *literals += 1;
                    *len = 12;
                    VectorSource::Immediate(word(bytes, 12)?)
                }
                _ => {
                    return Err(unsupported(
                        mnemonic,
                        "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                    ));
                }
            })
        };
    let src0 = source(selectors[0], &mut len, &mut literals)?;
    let src1 = source(selectors[1], &mut len, &mut literals)?;
    let src2 = source(selectors[2], &mut len, &mut literals)?;
    if literals > 1 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    Ok((
        Instruction::VectorF16TernaryVop3 {
            op,
            dst: first as u8,
            src0,
            src1,
            src2,
        },
        len,
    ))
}

fn vop3_pack_f16(
    op: VectorPackF16Vop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    if first & 0xff00 != 0 || second & 0x1800_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected default binary16 modifier fields",
        ));
    }
    if !matches!((second >> 18) & 0x1ff, 0 | 128) {
        return Err(unsupported(mnemonic, "expected SRC2 inline zero"));
    }
    let selectors = [second & 0x1ff, (second >> 9) & 0x1ff];
    let mut len = 8;
    let mut literals = 0;
    let source =
        |selector: u32, len: &mut u8, literals: &mut u8| -> Result<VectorSource, DecodeErrorKind> {
            Ok(match selector {
                0..=106 => VectorSource::Scalar(selector as u8),
                256..=511 => VectorSource::Register(selector as u8),
                255 => {
                    *literals += 1;
                    *len = 12;
                    VectorSource::Immediate(word(bytes, 12)?)
                }
                _ => {
                    return Err(unsupported(
                        mnemonic,
                        "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                    ));
                }
            })
        };
    let src0 = source(selectors[0], &mut len, &mut literals)?;
    let src1 = source(selectors[1], &mut len, &mut literals)?;
    if literals > 1 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    Ok((
        Instruction::VectorPackF16Vop3 {
            op,
            dst: first as u8,
            src0,
            src1,
        },
        len,
    ))
}

fn vop3_ldexp_f16(
    op: VectorLdexpF16Vop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    if first & 0xff00 != 0 || second & 0x1800_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected default binary16 modifier fields",
        ));
    }
    if !matches!((second >> 18) & 0x1ff, 0 | 128) {
        return Err(unsupported(mnemonic, "expected SRC2 inline zero"));
    }
    let selectors = [second & 0x1ff, (second >> 9) & 0x1ff];
    let mut len = 8;
    let mut literals = 0;
    let source =
        |selector: u32, len: &mut u8, literals: &mut u8| -> Result<VectorSource, DecodeErrorKind> {
            Ok(match selector {
                0..=106 => VectorSource::Scalar(selector as u8),
                256..=511 => VectorSource::Register(selector as u8),
                255 => {
                    *literals += 1;
                    *len = 12;
                    VectorSource::Immediate(word(bytes, 12)?)
                }
                _ => {
                    return Err(unsupported(
                        mnemonic,
                        "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                    ));
                }
            })
        };
    let src0 = source(selectors[0], &mut len, &mut literals)?;
    let src1 = source(selectors[1], &mut len, &mut literals)?;
    if literals > 1 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    Ok((
        Instruction::VectorLdexpF16Vop3 {
            op,
            dst: first as u8,
            src0,
            src1,
        },
        len,
    ))
}

const HANDWRITTEN_FORMS: [(&str, EncodingFamily); 50] = [
    ("BUFFER_LOAD_UBYTE", EncodingFamily::Mubuf),
    ("BUFFER_LOAD_SBYTE", EncodingFamily::Mubuf),
    ("BUFFER_LOAD_USHORT", EncodingFamily::Mubuf),
    ("BUFFER_LOAD_SSHORT", EncodingFamily::Mubuf),
    ("BUFFER_LOAD_DWORD", EncodingFamily::Mubuf),
    ("BUFFER_STORE_BYTE", EncodingFamily::Mubuf),
    ("BUFFER_STORE_SHORT", EncodingFamily::Mubuf),
    ("BUFFER_STORE_DWORD", EncodingFamily::Mubuf),
    ("FLAT_LOAD_DWORD", EncodingFamily::Flat),
    ("FLAT_LOAD_DWORDX4", EncodingFamily::Flat),
    ("FLAT_STORE_DWORD", EncodingFamily::Flat),
    ("FLAT_STORE_DWORDX4", EncodingFamily::Flat),
    ("GLOBAL_LOAD_DWORD", EncodingFamily::Global),
    ("GLOBAL_LOAD_DWORDX4", EncodingFamily::Global),
    ("GLOBAL_STORE_DWORD", EncodingFamily::Global),
    ("GLOBAL_STORE_DWORDX4", EncodingFamily::Global),
    ("SCRATCH_LOAD_UBYTE", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_SBYTE", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_USHORT", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_SSHORT", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_DWORD", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_DWORDX2", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_DWORDX3", EncodingFamily::Scratch),
    ("SCRATCH_LOAD_DWORDX4", EncodingFamily::Scratch),
    ("SCRATCH_STORE_BYTE", EncodingFamily::Scratch),
    ("SCRATCH_STORE_SHORT", EncodingFamily::Scratch),
    ("SCRATCH_STORE_DWORD", EncodingFamily::Scratch),
    ("SCRATCH_STORE_DWORDX2", EncodingFamily::Scratch),
    ("SCRATCH_STORE_DWORDX3", EncodingFamily::Scratch),
    ("SCRATCH_STORE_DWORDX4", EncodingFamily::Scratch),
    ("TBUFFER_LOAD_FORMAT_X", EncodingFamily::Mtbuf),
    ("TBUFFER_LOAD_FORMAT_XY", EncodingFamily::Mtbuf),
    ("TBUFFER_LOAD_FORMAT_XYZW", EncodingFamily::Mtbuf),
    ("TBUFFER_STORE_FORMAT_X", EncodingFamily::Mtbuf),
    ("TBUFFER_STORE_FORMAT_XY", EncodingFamily::Mtbuf),
    ("TBUFFER_STORE_FORMAT_XYZW", EncodingFamily::Mtbuf),
    ("EXP", EncodingFamily::Exp),
    ("S_BUFFER_LOAD_DWORD", EncodingFamily::Smem),
    ("S_BUFFER_LOAD_DWORDX2", EncodingFamily::Smem),
    ("S_BUFFER_LOAD_DWORDX4", EncodingFamily::Smem),
    ("BUFFER_LOAD_DWORDX2", EncodingFamily::Mubuf),
    ("BUFFER_LOAD_DWORDX4", EncodingFamily::Mubuf),
    ("BUFFER_STORE_DWORDX2", EncodingFamily::Mubuf),
    ("BUFFER_STORE_DWORDX4", EncodingFamily::Mubuf),
    ("BUFFER_ATOMIC_CMPSWAP", EncodingFamily::Mubuf),
    ("BUFFER_ATOMIC_ADD", EncodingFamily::Mubuf),
    ("S_WAITCNT_VSCNT", EncodingFamily::Sopk),
    ("V_INTERP_P1_F32", EncodingFamily::Vintrp),
    ("V_INTERP_P2_F32", EncodingFamily::Vintrp),
    ("V_MOV_B32", EncodingFamily::Vop1),
];

fn vop3_unary_vgpr(
    op: VectorUnaryVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    // SRC0 is a VGPR. Unused SRC1/SRC2 both encode inline zero (selector 128):
    // SRC1 makes the second word's high bits 1 and SRC2 makes its low flag
    // bits 2. All input and output modifiers are clear.
    let src0 = second & 0x1ff;
    if first & 0xff00 != 0
        || second >> 27 != 0
        || src0 < 256
        || !matches!((second >> 9) & 0x1ff, 0 | 128)
        || !matches!((second >> 18) & 0x1ff, 0 | 128)
    {
        return Err(unsupported(
            op.assembly_name(),
            "expected one VGPR source, inline-zero unused sources and no modifiers",
        ));
    }
    Ok(Instruction::VectorUnaryVop3 {
        op,
        dst: first as u8,
        src: src0 as u8,
    })
}


// PHOENIX_FIRST_LIGHT_V11: unmodified 32-bit integer operands. A VOP3 literal
// is the third dword; multiple literal selectors refer to that same word.
fn phoenix_v11_int_src(bits:u32, bytes:&[u8], mnemonic:&'static str)->Result<(VectorSource,u8),DecodeErrorKind>{
    Ok(match bits {
        0..=106=>(VectorSource::Scalar(bits as u8),8),
        128..=192=>(VectorSource::Immediate(bits-128),8),
        193..=208=>(VectorSource::Immediate(192u32.wrapping_sub(bits)),8),
        255=>(VectorSource::Immediate(word(bytes,12)?),12),
        256..=511=>(VectorSource::Register(bits as u8),8),
        _=>return Err(unsupported(mnemonic,"unsupported integer source selector")),
    })
}
fn phoenix_v11_int3(op:VectorIntegerTernaryVop3Op,first:u32,second:u32,bytes:&[u8])->Result<(Instruction,u8),DecodeErrorKind>{
    let x=second&511;let y=(second>>9)&511;let z=(second>>18)&511;
    if x>=256 && y>=256 && z>=256{return Ok((vop3_int3_vgpr(op,first,second)?,8));}
    if first&0xff00!=0 || second>>27!=0{return Err(unsupported(op.assembly_name(),"integer VOP3 modifiers unsupported"));}
    // Restrict new admission to shift/add and bitwise integer operations for
    // which the existing compiler already has a bit-exact arithmetic lowering.
    if !matches!(op.lowering(),VectorTernary::LshlAddU32|VectorTernary::AddLshlU32|VectorTernary::Add3U32|VectorTernary::LshlOrB32|VectorTernary::AndOrB32|VectorTernary::Or3B32|VectorTernary::BfiB32) /* PHOENIX_V63_BFI */{return Err(unsupported(op.assembly_name(),"mixed integer VOP3 operation outside subset"));}
    let source=|r|{
        if matches!(op.lowering(),VectorTernary::BfiB32)
            && let Some(bits)=phoenix_v13_fp32_inline(r){
            return Ok((VectorSource::Immediate(bits),8));
        }
        phoenix_v11_int_src(r,bytes,op.assembly_name())
    };
    let (src0,a)=source(x)?;
    let (src1,b)=source(y)?;
    let (src2,c)=source(z)?;
    Ok((Instruction::VectorIntegerMixedVop3{op,dst:first as u8,src0,src1,src2},a.max(b).max(c)))
}

fn vop3_int3_vgpr(
    op: VectorIntegerTernaryVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    let src2 = (second >> 18) & 0x1ff;
    if first & 0xff00 != 0 || second >> 27 != 0 || src0 < 256 || src1 < 256 || src2 < 256 {
        return Err(unsupported(
            op.assembly_name(),
            "expected three VGPR sources and no modifiers",
        ));
    }
    Ok(Instruction::VectorIntegerTernaryVop3 {
        op,
        dst: first as u8,
        src0: src0 as u8,
        src1: src1 as u8,
        src2: src2 as u8,
    })
}

fn vop3_cndmask_vgpr(
    op: VectorCndmaskVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    let src2 = (second >> 18) & 0x1ff;
    // SRC2 carries the condition: vcc_lo lane mask (bit-18 form 0 or
    // selector 106), or an even SGPR pair holding a uniform condition
    // mask built by earlier cselect/or sequences. vcc_hi (1/107) is not
    // modeled by the lifter's single predicate and stays rejected.
    // Sources use the full VOP3 selector space: VGPR (256+), normal
    // SGPR, float inline constants (240-248), and inline zero (128).
    // Literal-source forms (selector 255, 12 bytes) stay rejected here.
    let cond = match src2 {
        0 | 106 => xenora_isa::CndmaskCondition::VccLo,
        even if even % 2 == 0 && (even <= 104 || even == 126) => {
            xenora_isa::CndmaskCondition::ScalarPair(even as u8)
        }
        _ => {
            return Err(unsupported(
                op.assembly_name(),
                "expected vcc_lo or an even SGPR pair as SRC2 condition",
            ))
        }
    };
    fn cndmask_source(
        mnemonic: &'static str,
        selector: u32,
    ) -> Result<VectorSource, DecodeErrorKind> {
        Ok(match selector {
            0..=105 => VectorSource::Scalar(selector as u8),
            256..=511 => VectorSource::Register(selector as u8),
            128 => VectorSource::Immediate(0),
            240..=248 => {
                VectorSource::Immediate(phoenix_v13_fp32_inline(selector).unwrap())
            }
            _ => {
                return Err(unsupported(
                    mnemonic,
                    "expected VGPR, normal SGPR, float inline or zero sources",
                ))
            }
        })
    }
    if first & 0xff00 != 0 || second >> 27 != 0 {
        return Err(unsupported(
            op.assembly_name(),
            "expected two VGPR numeric sources, vcc_lo as SRC2, and no modifiers",
        ));
    }
    Ok(Instruction::VectorCndmaskVop3 {
        op,
        dst: first as u8,
        src0: cndmask_source(op.assembly_name(), src0)?,
        src1: cndmask_source(op.assembly_name(), src1)?,
        cond,
    })
}

fn vop3sdst_carry_vcc(
    op: VectorCarryVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let sdst = ((first >> 8) & 0x7f) as u8;
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    let src2 = (second >> 18) & 0x1ff;
    if first & 0x8000 != 0
        || sdst != VCC_LO
        || second >> 27 != 0
        || src0 < 256
        || src1 < 256
        || src2 != u32::from(VCC_LO)
    {
        return Err(unsupported(
            op.assembly_name(),
            "expected two VGPR numeric sources and vcc_lo as SDST and SRC2",
        ));
    }
    Ok(Instruction::VectorCarryVop3 {
        op,
        dst: first as u8,
        sdst,
        src0: src0 as u8,
        src1: src1 as u8,
    })
}

fn vop3_int2_vgpr(
    op: VectorBinaryVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let float_op = matches!(op.lowering(), VectorLowering::Binary(b) if b.is_float() || b.is_f16());
    let (src0, src1) = vop3_vgpr2_sources(op.assembly_name(), float_op, first, second)?;
    Ok(Instruction::VectorBinaryVop3 {
        op,
        dst: first as u8,
        src0,
        src1,
    })
}


