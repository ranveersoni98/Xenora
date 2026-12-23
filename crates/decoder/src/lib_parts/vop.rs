/// VOPC: SRC0 in bits 0-8, VSRC1 in bits 9-16 (RDNA 2 ISA section 12.9). The
/// destination is implicitly `vcc_lo`. Integer compares exclude inline float
/// constants; all compares exclude `vcc_hi`, EXEC, M0, TTMPs and the condition
/// selectors (SDWA 249, DPP 250/233).
fn vector_compare(
    op: VectorCompareOp,
    first: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let src1 = ((first >> 9) & 0xff) as u8;
    let mnemonic = op.assembly_name();
    let semantics = op.semantics();
    if semantics.width == 64 {
        // Guide §3.6.3 requires even SGPR bases. Reject invalid selectors
        // before reading a literal word or considering the execution mask.
        let source = first & 0x1ff;
        if src1 == 255
            || !matches!(source, 0..=104 | 128..=208 | 256..=510)
            || (source <= 104 && !source.is_multiple_of(2))
        {
            return Err(unsupported(mnemonic, "invalid 64-bit compare source"));
        }
    }
    if semantics.width == 16 && first & 0x1ff == 255 {
        return Err(unsupported(mnemonic, "literal in 16-bit compare"));
    }
    if semantics.operands != OperandRule::VopcVccF32
        && matches!(first & 0x1ff, 240..=248)
    {
        return Err(unsupported(mnemonic, "floating inline constant in integer compare"));
    }
    // VOPC binary32 compares (#786): the guide does not define how a float
    // operation reads an integer inline constant (selectors 128-208).
    // PHOENIX_V59_LANE_MASK: inline zero has the same bit representation
    // in the integer and floating domains. Floating selectors preserve IEEE bits.
    if semantics.operands==OperandRule::VopcVccF32 {
        let selector=first&511;
        if let Some(bits)=if selector==128{Some(0)}else{phoenix_v13_fp32_inline(selector)}{
            return Ok((Instruction::VectorCompare{op,src0:VectorSource::Immediate(bits),src1},4));
        }
    }
    if semantics.operands == OperandRule::VopcVccF32 && matches!(first & 0x1ff, 128..=208) {
        return Err(unsupported(
            mnemonic,
            "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
        ));
    }
    // Guide section 6.9 lists VOP1 and VOP2; the selector table also mentions
    // VOPC. The pinned gfx1030 XML has no VOPC DPP form and llvm-mc refuses it,
    // so this decoder conservatively refuses VOPC DPP selectors.
    if matches!(first & 0x1ff, SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16) {
        return Err(unsupported(
            mnemonic,
            "DPP is not available on a VOPC source",
        ));
    }
    let (src0, len) = vector_src0(first, bytes, mnemonic)?;
    Ok((Instruction::VectorCompare { op, src0, src1 }, len))
}

/// The 9-bit SRC0 of a VOP1, VOP2 or VOPC word: a VGPR, `s0-s105`, `vcc_lo`,
/// an inline integer -16..64, a literal word or (VOP1/VOP2 only) a DPP control
/// dword; everything else is unsupported.
fn vector_src0(
    first: u32,
    bytes: &[u8],
    mnemonic: &'static str,
) -> Result<(VectorSource, u8), DecodeErrorKind> {
    let source = first & 0x1ff;
    let base_len = 4;
    Ok(match source {
        0..=106 => (VectorSource::Scalar(source as u8), base_len),
        128..=192 => (VectorSource::Immediate(source - 128), base_len),
        193..=208 => (
            VectorSource::Immediate(192u32.wrapping_sub(source)),
            base_len,
        ),
        // Float inline constants (0.5, -0.5, 1.0, -1.0, 2.0, -2.0, 4.0,
        // -4.0, 1/(2pi)): guest LLPC output uses selector 242 (1.0) as a
        // VOP2 cndmask source, among others.
        240..=248 => (
            VectorSource::Immediate(phoenix_v13_fp32_inline(source).unwrap()),
            base_len,
        ),
        255 => {
            let len = base_len + 4;
            (VectorSource::Immediate(word(bytes, len)?), len)
        }
        SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16 => dpp_source(first, bytes, source, mnemonic)?,
        256..=511 => (VectorSource::Register(source as u8), base_len),
        _ => {
            return Err(unsupported(
                mnemonic,
                "expected a VGPR, normal SGPR, vcc_lo, inline integer or literal",
            ));
        }
    })
}

/// One row of the pruned DPP metadata table: the identifying pattern of a
/// `xenora_isa::meta::Form` plus its index into `FORMS`.
struct DppFormRow {
    mask: u64,
    bits: u64,
    bytes: u8,
    index: u32,
}

/// `FORMS` rows whose low-dword pattern can match a first word with bit 31
/// clear (every word that reaches [`dpp_source`] is VOP1/VOP2/VOPC-shaped).
/// Rows requiring bit 31 set can never match such a word, so scanning this
/// table in `FORMS` order finds the same row `identify` would. Built once;
/// 318 of the 1465 rows qualify.
fn dpp_form_rows() -> &'static [DppFormRow] {
    static ROWS: std::sync::OnceLock<Vec<DppFormRow>> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| {
        xenora_isa::meta::FORMS
            .iter()
            .enumerate()
            .filter(|(_, form)| {
                form.mask as u32 & 0x8000_0000 == 0 || form.bits as u32 & 0x8000_0000 == 0
            })
            .map(|(index, form)| DppFormRow {
                mask: form.mask,
                bits: form.bits,
                bytes: form.bytes,
                index: index as u32,
            })
            .collect()
    })
}

/// Mirrors `xenora_isa::meta::identify(..).is_ok()` for the case
/// [`dpp_source`] needs: the second dword (the DPP control word) is
/// present and `available` is the remaining stream length. The form
/// search scans [`dpp_form_rows`]; the trailer, extension and length
/// decisions then follow `identify` step for step. The unit test below
/// pins the equivalence against `identify` itself.
fn meta_form_accepts_dpp(first: u32, control: u32, available: usize) -> bool {
    use xenora_isa::meta::{EncodingFamily, Extensions, VectorControl, SRC_LITERAL, FORMS};
    let rows = dpp_form_rows();
    let raw_guess = u64::from(first) | (u64::from(control) << 32);
    // identify()'s first scan: (bytes == 4 || second.is_some()) && match.
    // The second dword is present here, so the first clause is always true.
    let found = rows
        .iter()
        .find(|row| raw_guess & row.mask == row.bits)
        .or_else(|| {
            rows.iter().find(|row| {
                row.bytes == 8
                    && u64::from(first) & row.mask & 0xffff_ffff == row.bits & 0xffff_ffff
            })
        });
    let Some(row) = found else {
        return false;
    };
    let form = &FORMS[row.index as usize];
    let raw = if form.bytes == 4 {
        u64::from(first)
    } else {
        raw_guess
    };
    let mut literal = false;
    let mut vector_control = None;
    let mut nsa_dwords = 0u8;
    let source = |name: &str| form.field(name).map(|field| field.extract(raw));
    match form.family {
        EncodingFamily::Sop1 | EncodingFamily::Sop2 | EncodingFamily::Sopc => {
            literal = [source("SSRC0"), source("SSRC1")]
                .into_iter()
                .flatten()
                .any(|value| value == SRC_LITERAL);
        }
        EncodingFamily::Vop1 | EncodingFamily::Vop2 | EncodingFamily::Vopc => {
            match source("SRC0") {
                Some(SRC_LITERAL) => literal = true,
                Some(xenora_isa::meta::SRC_SDWA) => vector_control = Some(VectorControl::Sdwa),
                Some(SRC_DPP16) => vector_control = Some(VectorControl::Dpp16),
                Some(SRC_DPP8) => {
                    vector_control = Some(VectorControl::Dpp8 { fetch_inactive: false })
                }
                Some(SRC_DPP8_FI) => {
                    vector_control = Some(VectorControl::Dpp8 { fetch_inactive: true })
                }
                _ => {}
            }
        }
        EncodingFamily::Vop3 | EncodingFamily::Vop3Sdst | EncodingFamily::Vop3p => {
            literal = ["SRC0", "SRC1", "SRC2"]
                .into_iter()
                .filter(|name| {
                    !form
                        .operands
                        .iter()
                        .any(|operand| operand.field == *name && operand.kind == "OPR_ATTR")
                })
                .filter_map(source)
                .any(|value| value == SRC_LITERAL);
        }
        EncodingFamily::Mimg => {
            nsa_dwords = source("NSA").unwrap_or(0) as u8;
        }
        _ => {}
    }
    if form.extensions.contains(Extensions::ALWAYS_LITERAL) {
        literal = true;
    } else if literal && !form.extensions.contains(Extensions::LITERAL) {
        return false;
    }
    match vector_control {
        Some(VectorControl::Sdwa) if !form.extensions.contains(Extensions::SDWA) => return false,
        Some(VectorControl::Dpp8 { .. }) if !form.extensions.contains(Extensions::DPP8) => {
            return false;
        }
        Some(VectorControl::Dpp16) if !form.extensions.contains(Extensions::DPP16) => {
            return false;
        }
        _ => {}
    }
    if nsa_dwords > 0 && !form.extensions.contains(Extensions::NSA) {
        return false;
    }
    let len = usize::from(form.bytes)
        + 4 * usize::from(literal)
        + 4 * usize::from(vector_control.is_some())
        + 4 * usize::from(nsa_dwords);
    available >= len
}

/// A DPP-modified SRC0. Selectors 233, 234 and 250 replace SRC0 and add a
/// second dword in its place (AMD RDNA 2 ISA guide Table 77), whose layout is
/// Table 90 for DPP16 and Table 92 for DPP8.
///
/// The DPP16 dword also carries four source-modifier bits, which have no home
/// on a VOP1 or VOP2 source; they are refused rather than dropped.
fn dpp_source(
    first: u32,
    bytes: &[u8],
    selector: u32,
    mnemonic: &'static str,
) -> Result<(VectorSource, u8), DecodeErrorKind> {
    // The base word plus the control dword.
    let len = 8;
    let control = word(bytes, len)?;
    // The public XML identifies DPP extensions per form. A family being
    // compatible with DPP does not imply every operation allows it.
    if !meta_form_accepts_dpp(first, control, bytes.len()) {
        return Err(unsupported(mnemonic, "DPP is not available on this form"));
    }
    let kind = if selector == SRC_DPP16 {
        // Table 90 and the pinned public XML leave bit 49 unassigned.
        if control & (1 << 17) != 0 {
            return Err(unsupported(mnemonic, "reserved DPP16 control bit"));
        }
        // Table 90: SRC0_NEG [52], SRC0_ABS [53], SRC1_NEG [54], SRC1_ABS [55]
        // are control-dword bits 20-23.
        if control & 0x00f0_0000 != 0 {
            return Err(unsupported(
                mnemonic,
                "DPP16 source modifiers are unsupported",
            ));
        }
        // Table 91 and the LLVM gfx1030 assembler establish the supported
        // control values. Other values are refused.
        let Some(control_value) = Dpp16Control::decode(((control >> 8) & 0x1ff) as u16) else {
            return Err(unsupported(mnemonic, "reserved DPP16 control value"));
        };
        DppKind::Dpp16 {
            control: control_value,
            // Table 90: FI [50] and BC [51] are control-dword bits 18 and 19.
            fetch_inactive: control & (1 << 18) != 0,
            bound_control: control & (1 << 19) != 0,
            // Table 90: BANK_MASK [59:56] and ROW_MASK [63:60].
            bank_mask: ((control >> 24) & 0xf) as u8,
            row_mask: ((control >> 28) & 0xf) as u8,
        }
    } else {
        // Table 92: LANE_SEL0 at bits 42:40 and one every three bits after it,
        // covering control-dword bits 8-31 with nothing left for a mask.
        let mut lane_select = [0u8; 8];
        for (index, lane) in lane_select.iter_mut().enumerate() {
            *lane = ((control >> (8 + index * 3)) & 0x7) as u8;
        }
        DppKind::Dpp8 {
            lane_select,
            // Table 92 has no FI bit; the selector itself carries it.
            fetch_inactive: selector == SRC_DPP8_FI,
        }
    };
    // Table 90/92: SRC0 [39:32] is the VGPR the source lanes read.
    Ok((
        VectorSource::Dpp(DppSource {
            register: (control & 0xff) as u8,
            kind,
        }),
        len,
    ))
}

fn move_b32(first: u32, bytes: &[u8]) -> Result<(Instruction, u8), DecodeErrorKind> {
    let dst = (first >> 17) as u8;
    let source = first & 0x1ff;
    let base_len = V_MOV_B32.byte_len();
    let (src, len) = match source {
        0..=105 => (VectorSource::Scalar(source as u8), base_len),
        // vcc_lo, which may hold a lane-derived compare mask (docs/shaders/vector-compare.md).
        106 => (VectorSource::Scalar(VCC_LO), base_len),
        128..=192 => (VectorSource::Immediate(source - 128), base_len),
        193..=208 => (
            VectorSource::Immediate(192u32.wrapping_sub(source)),
            base_len,
        ),
        // AMD RDNA 2 ISA Table 77: VOP1 source selector 242 supplies +1.0f.
        242 => (VectorSource::Immediate(0x3f80_0000), base_len),
        SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16 => dpp_source(first, bytes, source, "v_mov_b32_e32")?,
        255 => {
            let len = base_len + 4;
            (VectorSource::Immediate(word(bytes, len)?), len)
        }
        256..=511 => (VectorSource::Register(source as u8), base_len),
        _ => {
            return Err(unsupported(
                "v_mov_b32_e32",
                "expected a VGPR, normal SGPR, vcc_lo, inline integer, inline +1.0f or literal",
            ));
        }
    };
    Ok((Instruction::MoveB32 { dst, src }, len))
}

/// VOP3 three-input binary32 form. OP_SEL, CLAMP and OMOD are refused;
/// all three ABS/NEG source modifier bits are meaningful.
fn vop3_f32_ternary(
    op: VectorTernaryVop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
        return Err(unsupported(mnemonic, "expected no OP_SEL, CLAMP or OMOD"));
    }
    let abs = ((first >> 8) & 0x7) as u8;
    let neg = ((second >> 29) & 0x7) as u8;
    let selectors = [
        second & 0x1ff,
        (second >> 9) & 0x1ff,
        (second >> 18) & 0x1ff,
    ];
    if selectors.iter().filter(|&&source| source == 255).count() > 1 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    let mut len = 8;
    let mut sources = [VectorSource::Immediate(0); 3];
    for (index, selector) in selectors.into_iter().enumerate() {
        sources[index] = match selector {
            0..=106 => VectorSource::Scalar(selector as u8),
            256..=511 => VectorSource::Register(selector as u8),
            128 => VectorSource::Immediate(0),
            240..=248 => VectorSource::Immediate(phoenix_v13_fp32_inline(selector).unwrap()),
            255 => {
                len = 12;
                VectorSource::Immediate(word(bytes, 12)?)
            }
            _ => {
                return Err(unsupported(
                    mnemonic,
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
                ));
            }
        };
    }
    Ok((
        Instruction::VectorTernaryVop3 {
            op,
            dst: first as u8,
            src0: sources[0],
            src1: sources[1],
            src2: sources[2],
            abs,
            neg,
        },
        len,
    ))
}

/// VOP3P packed 16-bit operation (RDNA 2 ISA section 13.3.6, printed pages
/// 263-265). VDST is the low byte of the first word. The first batch keeps the
/// default element-wise pairing: OP_SEL is 0 for the low result half and
/// OP_SEL_HI (with OP_SEL_HI2 for SRC2) is 1 for the high half, so every result
/// half reads the same half of each source. CLAMP, NEG and NEG_HI are clear,
/// every source is a VGPR, and a two-source form requires its unused SRC2 field
/// to select inline integer zero.
fn vop3p_packed(
    op: VectorPackedOp,
    first: u32,
    second: u32,
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    let lowering = op.lowering();
    let f16 = lowering.is_f16();
    let dot = lowering.is_dot();
    let low = ((first >> 11) & 7) as u8;
    let high =
        (((second >> 27) & 1) | (((second >> 28) & 1) << 1) | (((first >> 14) & 1) << 2)) as u8;
    let clamp = first & 0x8000 != 0;
    let low_neg = ((second >> 29) & 7) as u8;
    let high_neg = ((first >> 8) & 7) as u8;
    if dot {
        // The dot products keep the default element-wise fields: no selection,
        // no clamp, no negate modifiers, OP_SEL_HI2 default.
        if first & 0xff00 != 0x4000 || second >> 27 != 3 {
            return Err(unsupported(
                mnemonic,
                "expected the default selection, negate and clamp fields",
            ));
        }
    } else {
        if !f16 && (low_neg != 0 || high_neg != 0) {
            return Err(unsupported(mnemonic, "negate modifiers are unsupported"));
        }
        if clamp && !lowering.supports_clamp() {
            return Err(unsupported(mnemonic, "clamp is unsupported for this form"));
        }
    }
    // The unused SRC2 selection bits of a two-source form are ignored and
    // canonicalized to the default high-half value, so any producer encoding is
    // accepted without changing the result.
    let (low, high) = if !dot && op.source_operands() == 2 {
        (low & 0b011, (high & 0b011) | 0b100)
    } else {
        (low, high)
    };
    let select = PackedSelect { low, high, clamp };
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    let src2 = (second >> 18) & 0x1ff;
    if src0 < 256 || src1 < 256 {
        return Err(unsupported(mnemonic, "expected two VGPR sources"));
    }
    let dst = first as u8;
    if op.source_operands() == 3 {
        if src2 < 256 {
            return Err(unsupported(mnemonic, "expected a third VGPR source"));
        }
        let instruction = if dot {
            Instruction::VectorPackedDotVop3 {
                op,
                dst,
                src0: src0 as u8,
                src1: src1 as u8,
                src2: src2 as u8,
            }
        } else if f16 {
            Instruction::VectorPackedFloatTernaryVop3 {
                op,
                dst,
                src0: src0 as u8,
                src1: src1 as u8,
                src2: src2 as u8,
                low_neg,
                high_neg,
                select,
            }
        } else {
            Instruction::VectorPackedMadVop3 {
                op,
                dst,
                src0: src0 as u8,
                src1: src1 as u8,
                src2: src2 as u8,
                select,
            }
        };
        return Ok((instruction, 8));
    }
    if src2 != 128 && src2 != 0 {
        return Err(unsupported(mnemonic, "expected SRC2 inline zero"));
    }
    let instruction = if f16 {
        Instruction::VectorPackedFloatVop3 {
            op,
            dst,
            src0: src0 as u8,
            src1: src1 as u8,
            low_neg,
            high_neg,
            select,
        }
    } else {
        Instruction::VectorPackedVop3 {
            op,
            dst,
            src0: src0 as u8,
            src1: src1 as u8,
            select,
        }
    };
    Ok((instruction, 8))
}

/// VOP3 encoding of the DX9 legacy binary32 multiply. OP_SEL, CLAMP, OMOD
/// and the unused SRC2 are refused; ABS/NEG are transported per source.
fn vop3_f32_legacy(
    op: VectorFloatAluVop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.assembly_name();
    // OP_SEL (first bits 11-14) is outside the bounded form; CLAMP (15)
    // and OMOD (second bits 27-28) are transported (PHOENIX_V71_OMOD).
    if first & 0x7800 != 0 {
        return Err(unsupported(mnemonic, "expected no OP_SEL"));
    }
    let omod = ((second >> 27) & 3) as u8;
    let clamp = (first >> 15) & 1 != 0;
    // PHOENIX_V59_LEGACY: unused SRC2 is encoded as zero or inline zero.
    if !matches!((second >> 18) & 0x1ff, 0|128) {
        return Err(unsupported(mnemonic, "expected SRC2 inline zero"));
    }
    let abs = ((first >> 8) & 0x7) as u8;
    let neg = ((second >> 29) & 0x7) as u8;
    if abs & 0b100 != 0 || neg & 0b100 != 0 {
        return Err(unsupported(
            mnemonic,
            "the unused SRC2 modifier bit must be clear",
        ));
    }
    let src0_bits = second & 0x1ff;
    let src1_bits = (second >> 9) & 0x1ff;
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
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
                ));
            }
        })
    };
    let src0 = source(src0_bits, &mut len)?;
    let src1 = source(src1_bits, &mut len)?;
    Ok((
        Instruction::VectorFloatAluVop3 {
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
    ))
}

fn vop3_vgpr2(
    op: VectorAluVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let float_op = matches!(op.base().lowering(), VectorLowering::Binary(b) if b.is_float() || b.is_f16());
    let (src0, src1) = vop3_vgpr2_sources(op.assembly_name(), float_op, first, second)?;
    Ok(Instruction::VectorAluVop3 {
        op,
        dst: first as u8,
        src0,
        src1,
    })
}

/// VOP3A compare source and modifier checks (RDNA 2 ISA section 13.3.4).
/// SRC0 and SRC1 are VGPRs, the unused SRC2 is inline zero, and OP_SEL,
/// CLAMP and OMOD are clear. ABS/NEG are decoded separately so the compare's
/// operand kind can decide whether they are meaningful.
fn vop3_cmp_vgpr2_sources(
    mnemonic: &'static str,
    first: u32,
    second: u32,
) -> Result<(u8, u8), DecodeErrorKind> {
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    if first & 0xf800 != 0
        || second & 0x1800_0000 != 0
        || !matches!((second >> 18) & 0x1ff, 0 | 128)
        || src0 < 256
        || src1 < 256
    {
        return Err(unsupported(
            mnemonic,
            "expected two VGPR sources, SRC2 inline zero, and no output modifiers",
        ));
    }
    Ok((src0 as u8, src1 as u8))
}

/// Common VOP3A source and modifier checks (RDNA 2 ISA section 13.3.4).
/// SRC0 and SRC1 are VGPRs, the unused SRC2 is inline zero, and ABS, OP_SEL,
/// CLAMP, OMOD and NEG are clear.
fn vop3_vgpr2_sources(
    mnemonic: &'static str,
    float_op: bool,
    first: u32,
    second: u32,
) -> Result<(u8, u8), DecodeErrorKind> {
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    // Guest LLPC output sets the CLAMP bit (15) on float VOP3 ops; clamp
    // has no effect on floating-point results, so it is accepted and
    // ignored for f32/f16 mnemonics. Integer ops keep the strict check
    // (clamp saturation is not modeled). The caller derives `float_op` from
    // the operation's lowering; `vop3_lowering_class_matches_the_mnemonic`
    // pins it to the mnemonic test this replaced.
    let modifiers_ok = if float_op {
        first & 0x7f00 == 0
    } else {
        first & 0xff00 == 0
    };
    if !modifiers_ok || !matches!(second >> 18, 0 | 128) || src0 < 256 || src1 < 256 {
        return Err(unsupported(
            mnemonic,
            "expected two VGPR sources and no modifiers",
        ));
    }
    Ok((src0 as u8, src1 as u8))
}

#[cfg(test)]
mod dpp_meta_tests {
    use super::*;

    /// `meta_form_accepts_dpp` must agree with `identify(..).is_ok()`
    /// whenever a second dword is present (the `dpp_source` case).
    #[test]
    fn pruned_dpp_search_matches_identify() {
        let check = |first: u32, control: u32, extra: usize| {
            let mut bytes = Vec::with_capacity(8 + extra);
            bytes.extend_from_slice(&first.to_le_bytes());
            bytes.extend_from_slice(&control.to_le_bytes());
            bytes.resize(8 + extra, 0);
            assert_eq!(
                meta_form_accepts_dpp(first, control, bytes.len()),
                xenora_isa::meta::identify(&bytes).is_ok(),
                "first={first:#010x} control={control:#010x} len={}",
                bytes.len()
            );
        };
        // VOP1: every opcode x DPP/SDWA/literal selectors x control shapes.
        for opcode in 0..256u32 {
            for selector in [233u32, 234, 249, 250, 255] {
                let first = 0x7e00_0000 | (opcode << 9) | (3 << 17) | selector;
                for control in [0u32, 1, 1 << 17, 0x00f0_0000, 0x1ff << 8, u32::MAX] {
                    for extra in [0usize, 4, 8] {
                        check(first, control, extra);
                    }
                }
            }
        }
        // VOP2 and VOPC samples.
        for opcode in 0..64u32 {
            for selector in [233u32, 250, 255] {
                let first = (opcode << 25) | (5 << 17) | (7 << 9) | selector;
                for control in [0u32, 0x00f0_0000, u32::MAX] {
                    check(first, control, 0);
                    check(first, control, 4);
                }
            }
        }
        for opcode in (0..256u32).step_by(7) {
            let first = 0x7c00_0000 | (opcode << 17) | (9 << 9) | 250;
            check(first, 0x1234_5678, 0);
            check(first, 0x1234_5678, 8);
        }
    }
}

#[cfg(test)]
mod vop3_float_class_tests {
    use super::*;

    /// The mnemonic test `vop3_vgpr2_sources` used before it took the class
    /// from the operation's lowering.
    fn mnemonic_is_float(name: &str) -> bool {
        name.contains("_f32") || name.contains("_f16")
    }

    #[test]
    fn vop3_lowering_class_matches_the_mnemonic_it_replaces() {
        for op in VectorAluVop3Op::ALL {
            let lowered = matches!(
                op.base().lowering(),
                VectorLowering::Binary(b) if b.is_float() || b.is_f16()
            );
            assert_eq!(lowered, mnemonic_is_float(op.assembly_name()), "{}", op.assembly_name());
        }
        for op in VectorBinaryVop3Op::ALL {
            let lowered = matches!(
                op.lowering(),
                VectorLowering::Binary(b) if b.is_float() || b.is_f16()
            );
            assert_eq!(lowered, mnemonic_is_float(op.assembly_name()), "{}", op.assembly_name());
        }
    }
}
