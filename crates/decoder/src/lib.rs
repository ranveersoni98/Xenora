//! Decoder for Xenora's bounded little-endian gfx1030 instruction stream.

use std::fmt;

pub use xenora_isa::{
    Architecture, BufferLoadWidth, BufferStoreWidth, CompareRelation, DataShareArithmeticOp,
    DataShareBitwiseOp, DataShareD16ReadWidth, DataShareExchangeOp, DataShareMinMaxOp, DataShareOp,
    DataSharePairStride, DataShareReadWidth, DataShareWideWidth, DataShareWriteWidth, Dpp16Control,
    DppKind, DppSource, ExportTarget, GraphicsSampleMode, ImageDimension, ImageSampleOp,
    Instruction, InterpolationPhase, PackedSelect, ScalarAluOp, ScalarBitTestOp, ScalarCompareOp,
    ScalarImmediateCompareOp, ScalarImmediateOp, ScalarSource, ScalarUnaryOp, SoppControlOp,
    TypedBufferFormat, TypedBufferWidth, VectorAluOp, VectorAluVop3Op, VectorBinaryVop3Op,
    VectorCarryVop3Op, VectorCndmaskVop3Op, VectorCompareOp, VectorCompareVop3Op,
    VectorCompareVop3PairOp, VectorF16TernaryVop3Op, VectorF16Vop3Op, VectorFloatAluVop3Op,
    VectorIntegerTernaryVop3Op, VectorLdexpF16Vop3Op, VectorPackF16Vop3Op, VectorPackedOp,
    VectorSource, VectorSwapOp, VectorTernaryVop3Op, VectorUnaryOp, VectorUnaryVop3Op,
};
use xenora_isa::{
    BUFFER_ATOMIC_ADD, BUFFER_ATOMIC_CMPSWAP, BUFFER_LOAD_DWORDX2, BUFFER_LOAD_DWORDX4,
    BUFFER_STORE_DWORDX2, BUFFER_STORE_DWORDX4, EXP, FLAT_LOAD_DWORD, FLAT_LOAD_DWORDX4,
    FLAT_STORE_DWORD, FLAT_STORE_DWORDX4, GLOBAL_LOAD_DWORD, GLOBAL_LOAD_DWORDX4,
    GLOBAL_STORE_DWORD, GLOBAL_STORE_DWORDX4, S_WAITCNT_VSCNT, SCRATCH_LOAD_DWORD,
    SCRATCH_LOAD_DWORDX2, SCRATCH_LOAD_DWORDX3, SCRATCH_LOAD_DWORDX4, SCRATCH_LOAD_SBYTE,
    SCRATCH_LOAD_SSHORT, SCRATCH_LOAD_UBYTE, SCRATCH_LOAD_USHORT, SCRATCH_STORE_BYTE,
    SCRATCH_STORE_DWORD, SCRATCH_STORE_DWORDX2, SCRATCH_STORE_DWORDX3, SCRATCH_STORE_DWORDX4,
    SCRATCH_STORE_SHORT, V_INTERP_P1_F32, V_INTERP_P2_F32, V_MOV_B32, VCC_LO,
};

use xenora_isa::meta::{EncodingFamily, SRC_DPP8, SRC_DPP8_FI, SRC_DPP16};
use xenora_isa::semantics::{FORM_IDS, OperandRule};
pub use xenora_isa::semantics::{
    Signedness, VectorBinary, VectorLowering, VectorPacked, VectorTernary, VectorUnary, VectorVcc,
};

/// Metadata forms that [`decode`] turns into an [`Instruction`] for at least one
/// operand combination: the hand-written forms below followed by every form of
/// the semantic registry ([`xenora_isa::semantics::FORM_IDS`]). Operand
/// restrictions are listed in docs/status.toml; every other form in
/// [`xenora_isa::meta::FORMS`] is rejected as unsupported.
pub const SEMANTIC_FORMS: [(&str, EncodingFamily); HANDWRITTEN_FORMS.len() + FORM_IDS.len()] =
    concat_forms();

const fn concat_forms<const N: usize>() -> [(&'static str, EncodingFamily); N] {
    let mut forms = [("", EncodingFamily::Sop2); N];
    let mut index = 0;
    while index < N {
        forms[index] = if index < HANDWRITTEN_FORMS.len() {
            HANDWRITTEN_FORMS[index]
        } else {
            FORM_IDS[index - HANDWRITTEN_FORMS.len()]
        };
        index += 1;
    }
    forms
}

/// Decoded forms not yet described by the semantic registry.
/// A successfully decoded instruction and its location in the input stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedInstruction {
    /// Byte offset from the start of the stream.
    pub offset: usize,
    /// Total size in bytes, including any literal word.
    pub byte_len: u8,
    /// The decoded instruction and operand fields.
    pub instruction: Instruction,
}

impl DecodedInstruction {
    /// Destination byte offset of a branch, from the start of the stream.
    #[must_use]
    pub fn branch_target(&self) -> Option<usize> {
        match self.instruction {
            Instruction::Branch { target }
            | Instruction::BranchSccZero { target }
            | Instruction::BranchSccNonzero { target }
            | Instruction::BranchExecZero { target }
            | Instruction::BranchExecNonzero { target }
            | Instruction::BranchVccZero { target } => Some(target),
            _ => None,
        }
    }
}

impl fmt::Display for DecodedInstruction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:04x}: {}", self.offset, self.instruction)
    }
}

/// Decoder failures classified for callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeErrorKind {
    /// An instruction, second word or literal extends past the available input.
    Truncated {
        /// Number of bytes required at the instruction start.
        needed: u8,
        /// Number of bytes available at the instruction start.
        available: usize,
    },
    /// No supported opcode pattern matches the first word.
    UnsupportedOpcode {
        /// First instruction word in host integer order.
        word: u32,
    },
    /// A supported opcode uses an operand or modifier outside the subset.
    UnsupportedForm {
        /// Opcode mnemonic.
        mnemonic: &'static str,
        /// Details of the unsupported or reserved fields.
        detail: &'static str,
    },
    /// A forward branch leaves the stream or lands inside an instruction.
    InvalidBranchTarget {
        /// Destination byte offset from the start of the stream.
        target: usize,
    },
}

/// A decoder error and the offset of the offending instruction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeError {
    /// Byte offset from the start of the stream.
    pub offset: usize,
    /// Decoder-specific failure.
    pub kind: DecodeErrorKind,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "gfx1030 decode at byte 0x{:x}: ", self.offset)?;
        match self.kind {
            DecodeErrorKind::Truncated { needed, available } => {
                write!(
                    formatter,
                    "instruction requires {needed} bytes, found {available}"
                )
            }
            DecodeErrorKind::UnsupportedOpcode { word } => {
                write!(formatter, "unsupported opcode in 0x{word:08x}")
            }
            DecodeErrorKind::UnsupportedForm { mnemonic, detail } => {
                write!(formatter, "unsupported {mnemonic} form: {detail}")
            }
            DecodeErrorKind::InvalidBranchTarget { target } => {
                write!(
                    formatter,
                    "branch target 0x{target:x} is outside instruction boundaries"
                )
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes a stream of instructions. Program termination, memory hazards and
/// register initialization are checked by later stages.
///
/// # Errors
/// Returns the failing byte offset for a truncated instruction, unsupported
/// opcode, unsupported form or invalid branch target. An empty stream
/// decodes to an empty list.
pub fn decode(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, DecodeError> {
    let mut result = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let decoded = decode_at(architecture, bytes, offset)?;
        offset += usize::from(decoded.byte_len);
        result.push(decoded);
    }
    for decoded in &result {
        if let Some(target) = decoded.branch_target()
            && result
                .binary_search_by_key(&target, |item| item.offset)
                .is_err()
        {
            return Err(DecodeError {
                offset: decoded.offset,
                kind: DecodeErrorKind::InvalidBranchTarget { target },
            });
        }
    }
    Ok(result)
}

/// Decodes the one instruction that starts at `offset` in `bytes`. Branch
/// targets are stream offsets, but whether they land on an instruction
/// boundary is left to the caller, which knows the rest of the stream.
/// Returns `offset` with a truncated instruction, unsupported opcode or
/// unsupported form. An `offset` at or past the end is truncated.
pub fn decode_at(
    architecture: Architecture,
    bytes: &[u8],
    offset: usize,
) -> Result<DecodedInstruction, DecodeError> {
    let decode_instruction = match architecture {
        Architecture::Gfx1030 => decode_gfx1030,
    };
    let rest = bytes.get(offset..).unwrap_or_default();
    let (instruction, byte_len) =
        decode_instruction(rest, offset).map_err(|kind| DecodeError { offset, kind })?;
    Ok(DecodedInstruction {
        offset,
        byte_len,
        instruction,
    })
}

fn word(bytes: &[u8], end: u8) -> Result<u32, DecodeErrorKind> {
    let end_index = usize::from(end);
    let Some(word) = bytes
        .get(end_index - 4..end_index)
        .and_then(|word| <[u8; 4]>::try_from(word).ok())
    else {
        return Err(DecodeErrorKind::Truncated {
            needed: end,
            available: bytes.len(),
        });
    };
    Ok(u32::from_le_bytes(word))
}

fn unsupported(mnemonic: &'static str, detail: &'static str) -> DecodeErrorKind {
    DecodeErrorKind::UnsupportedForm { mnemonic, detail }
}

fn decode_gfx1030(bytes: &[u8], offset: usize) -> Result<(Instruction, u8), DecodeErrorKind> {
    let first = word(bytes, 4)?;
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
            if first & 0xf800 != 0
                || second & 0x18000000 != 0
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
                },
                len,
            ));
        }
    }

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
                || !dst.is_multiple_of(dwords.min(4))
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
        let pair = |r: u8| r % 2 == 0 && matches!(r, 0..=104 | 106 | 126);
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
    // PHOENIX_V51_MASK_RESOURCE: GFX10 SOP1 pair forms, register operands only.
    if matches!(first & 0xff80_ff00, 0xbe80_0400 | 0xbe80_0a00) {
        let dst = ((first >> 16) & 127) as u8;
        let src = first as u8;
        let pair = |r: u8| r % 2 == 0 && matches!(r, 0..=104 | 106 | 126);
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
        if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
            return Err(unsupported(
                "v_fma_f32",
                "OP_SEL, CLAMP or OMOD needs explicit lowering",
            ));
        }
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
            && transfer_dst % 4 == 0
            && transfer_dst + transfer_words <= 106;
        if cycles > 15 && !transport {
            return Err(unsupported("s_nop", "reserved delay bits"));
        }
        return Ok((Instruction::ScalarNop { cycles }, 4));
    }
    // VOP1 V_NOP, canonical operand-free encoding only.
    if first == 0x7e00_0000 {
        return Ok((Instruction::VectorNop, 4));
    }

    if first & 0xfc00_0000 == 0xe800_0000 {
        let second = word(bytes, 8)?;
        return typed_buffer_operands(first, second);
    }

    const MUBUF_OPCODE_MASK: u32 = 0xfffc_0000;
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
    if let Some(native) = phoenix_v17_decode(first, bytes)? {
        return Ok(native);
    }
    if let Some(native) = phoenix_v16_decode(first, bytes)? {
        return Ok(native);
    }
    if let Some(native) = phoenix_v15_decode(first, bytes)? {
        return Ok(native);
    }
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
            // Multiword buffer forms need the VGPR range aligned to its
            // width in both directions (guide: the base register is the
            // width-aligned first of a consecutive span), not only stores.
            if !data.is_multiple_of(dwords) || data.checked_add(dwords - 1).is_none() {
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
    // PHOENIX_FIRST_LIGHT_V14: observed GFX1030 forms, independently checked
    // against LLVM 19. Unsupported modifier combinations stay rejected.
    if let Some(native) = phoenix_v14_decode(first, bytes)? {
        return Ok(native);
    }
    if EXP.matches(first) {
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
        if enable == 0
            && target_index == 9
            && done
            && valid_mask
            && !compressed
            && !reserved
            && sources == [0; 4]
        {
            return Ok((Instruction::ExportNull, len));
        }
        let target = if enable != 0xf || compressed || reserved {
            None
        } else {
            match target_index {
                0..=3 if valid_mask => Some(ExportTarget::RenderTarget {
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
                "expected full uncompressed POS0 done, PARAM0-7, MRT0-3 vm, or MRTZ vm with DONE on the final export",
            ));
        };
        return Ok((Instruction::Export { target, sources }, len));
    }
    if let Some(op) = DataShareOp::from_word(first) {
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
    // Public gfx1030 MIMG opcodes, checked with native LLVM MC. Preserve the
    // existing 2D compute variants and route only the added graphics forms here.
    if first & 0xfc00_0001 == 0xf000_0000 {
        let opcode = (first >> 18) & 0x7f;
        let dim = (first >> 3) & 7;
        let mode = match opcode {
            40 => Some(GraphicsSampleMode::Compare),
            44 => Some(GraphicsSampleMode::CompareL),
            47 => Some(GraphicsSampleMode::CompareLz),
            36 if dim != 1 => Some(GraphicsSampleMode::L),
            39 if dim != 1 => Some(GraphicsSampleMode::Lz),
            64 if dim != 1 => Some(GraphicsSampleMode::Gather),
            _ => None,
        };
        if mode.is_some() || (opcode == 14 && dim != 1) {
            let dimension = match dim {
                1 => ImageDimension::D2,
                3 => ImageDimension::Cube,
                5 => ImageDimension::D2Array,
                _ => {
                    return Err(unsupported(
                        mode.map_or("image_get_resinfo", GraphicsSampleMode::mnemonic),
                        "unsupported translated resource dimension",
                    ));
                }
            };
            let second = word(bytes, 8)?;
            // Reuse validation for all modifiers, DMASK and descriptor registers,
            // with the 2D DIM/coordinate span temporarily normalized.
            let validation_op = match mode {
                Some(GraphicsSampleMode::Gather) => ImageSampleOp::ImageGather4,
                Some(_) => ImageSampleOp::ImageSampleLz,
                None => ImageSampleOp::ImageGetResInfo,
            };
            let (dst, coord, resource, sampler, dmask) =
                image_sample_operands((first & !0x38) | 8, second, validation_op).map_err(
                    |error| match error {
                        DecodeErrorKind::UnsupportedForm { detail, .. } => unsupported(
                            mode.map_or("image_get_resinfo", GraphicsSampleMode::mnemonic),
                            detail,
                        ),
                        other => other,
                    },
                )?;
            let instruction = if let Some(mode) = mode {
                let count = dimension.coordinate_count()
                    + u8::from(mode.comparison())
                    + u8::from(mode.explicit_lod());
                if coord.checked_add(count - 1).is_none() {
                    return Err(unsupported(
                        mode.mnemonic(),
                        "coordinate tuple exceeds v255",
                    ));
                }
                if mode.comparison() && dmask != 1 {
                    return Err(unsupported(
                        mode.mnemonic(),
                        "bounded comparison sampling requires dmask:0x1",
                    ));
                }
                Instruction::ImageSampleGraphics {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                    dimension,
                    mode,
                }
            } else {
                Instruction::ImageGetResInfoGraphics {
                    dst,
                    coord,
                    resource,
                    dmask,
                    dimension,
                }
            };
            return Ok((instruction, 8));
        }
    }
    if let Some(op) = ImageSampleOp::from_word(first) {
        // Non-NSA MIMG is two dwords; the form never takes a literal.
        let len = 8;
        let second = word(bytes, len)?;
        let (dst, coord, resource, sampler, dmask) = image_sample_operands(first, second, op)?;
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
    if V_MOV_B32.matches(first) {
        return move_b32(first, bytes);
    }
    // AMD RDNA 2 ISA guide 13.3.2: VDST occupies bits 17–24 and SRC0 bits 0–8.
    if let Some(op) = VectorUnaryOp::from_word(first) {
        let dst = (first >> 17) as u8;
        // The guide does not define how a binary32 rounding form reads an
        // integer inline constant (selectors 128-208), so they are refused.
        match op.semantics().operands {
            OperandRule::Vop1F32 if matches!(first & 0x1ff, 128..=208) => {
                return Err(unsupported(
                    op.assembly_name(),
                    "expected a VGPR, normal SGPR, vcc_lo or literal binary32 source",
                ));
            }
            OperandRule::Vop1HalfToF32
            | OperandRule::Vop1HalfFromF32
            | OperandRule::Vop1HalfToInt
            | OperandRule::Vop1HalfRound
                if matches!(first & 0x1ff, 128..=208) =>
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
        let (src, len) = vop1_unary_src0(op, first, bytes)?;
        return Ok((Instruction::VectorUnary { op, dst, src }, len));
    }
    if let Some(op) = VectorSwapOp::from_word(first) {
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
    // VOPC compare-and-update-EXEC, bounded register-only binary32 forms.
    // gfx1030 opcode table and native LLVM MC confirm these encodings.
    let compare_x = match first & 0xfffe_0000 {
        0x7c22_0000 => Some(CompareRelation::Less),
        0x7c24_0000 => Some(CompareRelation::Equal),
        0x7c26_0000 => Some(CompareRelation::LessOrEqual),
        0x7c28_0000 => Some(CompareRelation::Greater),
        0x7c2c_0000 => Some(CompareRelation::GreaterOrEqual),
        _ => None,
    };
    if let Some(relation) = compare_x {
        let source = first & 0x1ff;
        if !(256..=511).contains(&source) {
            return Err(unsupported("v_cmpx_f32", "expected two VGPR operands"));
        }
        return Ok((
            Instruction::GraphicsCompareX {
                relation,
                src0: (source - 256) as u8,
                src1: ((first >> 9) & 255) as u8,
            },
            4,
        ));
    }
    if let Some(op) = VectorCompareOp::from_word(first) {
        return vector_compare(op, first, bytes);
    }
    if let Some(op) = VectorCompareVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        let sdst = first as u8;
        if sdst > VCC_LO {
            return Err(unsupported(
                op.assembly_name(),
                "expected a destination of s0-s105 or vcc_lo",
            ));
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
    if let Some(op) = VectorCompareVop3PairOp::from_word(first) {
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
    if let Some(op) = VectorCndmaskVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return Ok((vop3_cndmask_vgpr(op, first, second)?, 8));
    }
    if let Some(op) = VectorCarryVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return Ok((vop3sdst_carry_vcc(op, first, second)?, 8));
    }
    if let Some(op) = VectorTernaryVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_f32_ternary(op, first, second, bytes);
    }
    if let Some(op) = VectorPackedOp::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3p_packed(op, first, second);
    }
    if let Some(op) = VectorLdexpF16Vop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_ldexp_f16(op, first, second, bytes);
    }
    if let Some(op) = VectorPackF16Vop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_pack_f16(op, first, second, bytes);
    }
    if let Some(op) = VectorF16TernaryVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_f16_ternary(op, first, second, bytes);
    }
    if let Some(op) = VectorF16Vop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_f16(op, first, second, bytes);
    }
    if let Some(op) = VectorFloatAluVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return vop3_f32_legacy(op, first, second, bytes);
    }
    if let Some(op) = VectorIntegerTernaryVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return phoenix_v11_int3(op, first, second, bytes);
    }
    if let Some(op) = VectorUnaryVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return Ok((vop3_unary_vgpr(op, first, second)?, 8));
    }
    if let Some(op) = VectorAluVop3Op::from_word(first) {
        let second = word(bytes, 8)?;
        return Ok((vop3_vgpr2(op, first, second)?, 8));
    }
    if let Some(op) = VectorBinaryVop3Op::from_word(first) {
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
    if let Some(op) = ScalarUnaryOp::from_word(first) {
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
    if let Some(op) = ScalarCompareOp::from_word(first) {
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
    if let Some(op) = ScalarBitTestOp::from_word(first) {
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
    if let Some(op) = ScalarImmediateOp::from_word(first) {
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
    if let Some(op) = ScalarImmediateCompareOp::from_word(first) {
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
        // Guide table 27: two words need an even destination, four or more a
        // multiple of four — in both cache-line widths and the raw forms.
        if first & 0x0003_e000 != 0
            || second & 0xfff0_0000 != 0xfa00_0000
            || offset % 4 != 0
            || !dst.is_multiple_of(dwords.min(4))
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
    if first & 0xffff_0000 == 0xbf85_0000 {
        return Ok((
            Instruction::BranchSccNonzero {
                target: branch_target(first as u16, offset, "s_cbranch_scc1")?,
            },
            4,
        ));
    }
    if let Some(op) = SoppControlOp::from_word(first) {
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
    if let Some(op) = ScalarAluOp::from_word(first) {
        return scalar_alu(op, first, bytes);
    }
    if let Some(op) = VectorAluOp::from_word(first) {
        // VOP2: SRC0 in bits 0-8, VSRC1 in bits 9-16, VDST in bits 17-24.
        let dst = ((first >> 17) & 0xff) as u8;
        let src1 = ((first >> 9) & 0xff) as u8;
        let (src0, len) =
            match op.operand_rule() {
                // A DPP extension still names a VGPR in its control dword.
                OperandRule::Vop2Vgpr2
                    if matches!(first & 0x1ff, SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16) =>
                {
                    dpp_source(bytes, first & 0x1ff, op.assembly_name())?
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
                    if matches!(first & 0x1ff, 128..=208) =>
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
                    if matches!(first & 0x1ff, 128..=208) {
                        return Err(unsupported(
                            op.assembly_name(),
                            "expected a VGPR, normal SGPR, vcc_lo or literal binary16 source",
                        ));
                    }
                    vector_src0(first, bytes, op.assembly_name())?
                }
                _ => unreachable!("non-VOP2 operand rule for VOP2 instruction"),
            };
        return Ok((
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            },
            len,
        ));
    }
    if S_WAITCNT_VSCNT.matches(first) {
        return scalar_form(
            first,
            S_WAITCNT_VSCNT.byte_len(),
            0xbbfd_0000,
            Instruction::WaitStore,
            "expected null, 0",
        );
    }

    Err(DecodeErrorKind::UnsupportedOpcode { word: first })
}

/// SOP2: SSRC0 in bits 0-7, SSRC1 in bits 8-15, SDST in bits 16-22.
/// Other SOP2 opcodes stay unsupported.
fn scalar_alu(
    op: ScalarAluOp,
    first: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.mnemonic();
    let dst = ((first >> 16) & 0x7f) as u8;
    if dst > 105 {
        return Err(unsupported(mnemonic, "expected a normal SGPR destination"));
    }
    let src0_bits = first as u8;
    let src1_bits = (first >> 8) as u8;
    if src0_bits == 255 && src1_bits == 255 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    let (src0, len0) = scalar_source(src0_bits, bytes, mnemonic)?;
    let (src1, len1) = scalar_source(src1_bits, bytes, mnemonic)?;
    Ok((
        Instruction::ScalarAlu {
            op,
            dst,
            src0,
            src1,
        },
        len0.max(len1),
    ))
}

fn scalar_source(
    bits: u8,
    bytes: &[u8],
    mnemonic: &'static str,
) -> Result<(ScalarSource, u8), DecodeErrorKind> {
    let value = u32::from(bits);
    match bits {
        0..=107 => Ok((ScalarSource::Register(bits), 4)),
        128..=192 => Ok((ScalarSource::Immediate(value - 128), 4)),
        193..=208 => Ok((ScalarSource::Immediate(192u32.wrapping_sub(value)), 4)),
        255 => Ok((ScalarSource::Immediate(word(bytes, 8)?), 8)),
        _ => Err(unsupported(
            mnemonic,
            "expected a normal SGPR, inline integer or literal",
        )),
    }
}

fn branch_target(
    immediate: u16,
    offset: usize,
    mnemonic: &'static str,
) -> Result<usize, DecodeErrorKind> {
    let displacement = immediate as i16;
    let target = offset as i64 + 4 + i64::from(displacement) * 4;
    usize::try_from(target).map_err(|_| unsupported(mnemonic, "target byte offset underflowed"))
}

fn vop2_registers(first: u32, mnemonic: &'static str) -> Result<(u8, u8, u8), DecodeErrorKind> {
    if first & 0x100 == 0 {
        return Err(unsupported(
            mnemonic,
            "expected two unmodified VGPR sources",
        ));
    }
    Ok(((first >> 17) as u8, first as u8, (first >> 9) as u8))
}

fn image_sample_operands(
    first: u32,
    second: u32,
    op: ImageSampleOp,
) -> Result<(u8, u8, u8, u8, u8), DecodeErrorKind> {
    let mnemonic = op.mnemonic();
    // The generated `from_word` dispatch matches the encoding and opcode; the
    // bounded 2D scope is enforced here. Fixed bits: NSA 0 (1-2), DIM 1 = 2D
    // (3-5), reserved bit 6 and DLC (7) clear, UNORM/GLC/DA/R128/TFE/LWE clear
    // (12-17) and SLC clear (25). The data mask (8-11) and opcode stay variable.
    const MIMG_FIXED_MASK: u32 = 0x0203_f0fe;
    const MIMG_FIXED_2D: u32 = 0x0000_0008;
    let typed = matches!(
        op,
        ImageSampleOp::ImageLoad
            | ImageSampleOp::ImageLoadMip
            | ImageSampleOp::ImageStore
            | ImageSampleOp::ImageStoreMip
            | ImageSampleOp::ImageGetResInfo
    );
    let expected_fixed = if typed {
        MIMG_FIXED_2D | 0x1000 // UNORM: integer texel addressing
    } else {
        MIMG_FIXED_2D
    };
    if first & MIMG_FIXED_MASK != expected_fixed {
        return Err(unsupported(
            mnemonic,
            if typed {
                "expected dim:SQ_RSRC_IMG_2D unorm with other modifier flags clear"
            } else {
                "expected dim:SQ_RSRC_IMG_2D with zero modifier flags"
            },
        ));
    }
    let dmask = ((first >> 8) & 0xf) as u8;
    if dmask == 0 {
        return Err(unsupported(mnemonic, "expected a nonzero data mask"));
    }
    if op == ImageSampleOp::ImageGetResInfo && dmask != 0xf {
        return Err(unsupported(
            mnemonic,
            "resource-information queries require dmask:0xf in the bounded contract",
        ));
    }
    if op == ImageSampleOp::ImageGather4 && !dmask.is_power_of_two() {
        return Err(unsupported(
            mnemonic,
            "gather4 requires exactly one DMASK component bit",
        ));
    }
    // In word 1: bits 0..7 are VADDR, 8..15 VDATA, 16..20 SRSRC (>> 2) and
    // 21..25 SSAMP (>> 2). The reserved bits 26..29 and the A16/D16 flags must
    // be clear.
    if second & 0xfc00_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected 32-bit coordinates and data without A16/D16",
        ));
    }

    let coord = (second & 0xff) as u8;
    let dst = ((second >> 8) & 0xff) as u8;
    let resource = (((second >> 16) & 0x1f) * 4) as u8;
    let sampler = (((second >> 21) & 0x1f) * 4) as u8;
    if typed && sampler != 0 {
        return Err(unsupported(
            mnemonic,
            "typed image operations have no sampler operand and require a zero sampler field",
        ));
    }

    // One destination VGPR per DMASK-selected component, except gather4 which
    // always returns the four texels of its 2x2 footprint.
    let components = if op == ImageSampleOp::ImageGather4 {
        4
    } else {
        u16::from(dmask.count_ones() as u8)
    };
    if u16::from(dst) + components - 1 > 255 {
        return Err(unsupported(mnemonic, "destination span exceeds v255"));
    }
    // The address tuple is (u, v) for LZ and GATHER4, (u, v, lod) for L,
    // (bias, u, v) for B and six derivative/coordinate words for D.
    let address_components: u16 = match op {
        ImageSampleOp::ImageGetResInfo => 1,
        ImageSampleOp::ImageSampleLz
        | ImageSampleOp::ImageGather4
        | ImageSampleOp::ImageLoad
        | ImageSampleOp::ImageStore => 2,
        ImageSampleOp::ImageSampleL
        | ImageSampleOp::ImageSampleB
        | ImageSampleOp::ImageLoadMip
        | ImageSampleOp::ImageStoreMip => 3,
        ImageSampleOp::ImageSampleD => 6,
    };
    if u16::from(coord) + address_components - 1 > 255 {
        return Err(unsupported(mnemonic, "coordinate tuple exceeds v255"));
    }

    // The RDNA 2 resource descriptor (T#) spans eight SGPRs and the sampler
    // (S#) four, both four-aligned (guide 8.2, printed page 69); the range is
    // s[0:105] for normal allocatable SGPRs.
    if resource > 98 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs s[0:105]",
        ));
    }
    if !typed && sampler > 102 {
        return Err(unsupported(
            mnemonic,
            "sampler descriptor must fit in normal SGPRs s[0:105]",
        ));
    }

    Ok((dst, coord, resource, sampler, dmask))
}

/// SOPP `s_waitcnt lgkmcnt(0)` alone: the other counters at their maximum.
const S_WAITCNT_LGKMCNT_0: u32 = 0xbf8c_c07f;

/// Words loaded by an SMEM `s_buffer_load_dword`, `_x2` or `_x4` (guide Tables
/// 73 and 74: encoding in bits 26-31, opcode in bits 18-25).
fn scalar_buffer_load_dwords(first: u32) -> Option<u8> {
    match first >> 18 {
        0x3d08 => Some(1),
        0x3d09 => Some(2),
        0x3d0a => Some(4),
        0x3d0b => Some(8),
        0x3d0c => Some(16),
        _ => None,
    }
}

/// Guide 7.1 and 7.5: SBASE names an SGPR pair and must be even, SDATA is
/// aligned to the number of words, and the offset must be positive.
fn scalar_buffer_load(first: u32, second: u32, dwords: u8) -> Result<Instruction, DecodeErrorKind> {
    const NULL: u8 = 125;
    let mnemonic = match dwords {
        1 => "s_buffer_load_dword",
        2 => "s_buffer_load_dwordx2",
        4 => "s_buffer_load_dwordx4",
        8 => "s_buffer_load_dwordx8",
        16 => "s_buffer_load_dwordx16",
        _ => return Err(unsupported("s_buffer_load", "invalid width")),
    };
    // Bits 13-17 hold DLC, GLC and reserved bits; 21-24 of the second word are
    // reserved.
    if first & 0x0003_e000 != 0 || second & 0x01e0_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected cache policy and reserved bits to be zero",
        ));
    }
    let base = (first & 0x3f) as u8;
    let resource = base * 2;
    if !base.is_multiple_of(2) || resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must be four aligned normal SGPRs",
        ));
    }
    let dst = ((first >> 6) & 0x7f) as u8;
    if !dst.is_multiple_of(dwords.min(4)) || dst + dwords > 106 {
        return Err(unsupported(
            mnemonic,
            "expected an aligned destination in normal SGPRs",
        ));
    }
    let offset = second & 0x001f_ffff;
    if offset >> 20 != 0 {
        return Err(unsupported(
            mnemonic,
            "a buffer load needs a positive offset",
        ));
    }
    let soffset = match (second >> 25) as u8 {
        NULL => None,
        register @ 0..=105 => Some(register),
        _ => {
            return Err(unsupported(
                mnemonic,
                "expected a normal SGPR offset or null",
            ));
        }
    };
    Ok(Instruction::ScalarBufferLoad {
        dst,
        resource,
        offset,
        soffset,
        dwords,
    })
}

fn typed_buffer_operands(first: u32, second: u32) -> Result<(Instruction, u8), DecodeErrorKind> {
    // MTBUF encoding 111010. The bounded form has a zero immediate offset,
    // IDXEN alone, OFFEN/GLC/DLC clear, no SLC/TFE, inline-zero SOFFSET and a
    // four-SGPR resource. OP bit 3 is bit 53 (bit 21 of the second word), so
    // D16 opcodes 8-15 are distinguished here rather than from the first word.
    if first & 0xfc00_0000 != 0xe800_0000 {
        return Err(unsupported("mtbuf", "not a typed-buffer encoding"));
    }
    let op = ((first >> 16) & 7) | (((second >> 21) & 1) << 3);
    let mnemonic = match op {
        0 => "tbuffer_load_format_x",
        1 => "tbuffer_load_format_xy",
        2 => "tbuffer_load_format_xyz",
        3 => "tbuffer_load_format_xyzw",
        4 => "tbuffer_store_format_x",
        5 => "tbuffer_store_format_xy",
        6 => "tbuffer_store_format_xyz",
        7 => "tbuffer_store_format_xyzw",
        _ => "tbuffer_format_d16",
    };
    if op >= 8 {
        return Err(unsupported(
            mnemonic,
            "D16 typed-buffer forms are outside this batch",
        ));
    }
    if first & 0xffff != 1 << 13 || second & 0xffe0_0000 != 0x8000_0000 {
        return Err(unsupported(
            mnemonic,
            "expected idxen alone with zero offsets and cache/control bits clear",
        ));
    }
    if matches!(op, 2 | 6) {
        return Err(unsupported(
            mnemonic,
            "the three-component XYZ form is outside this batch",
        ));
    }
    let width = match op & 3 {
        0 => TypedBufferWidth::X,
        1 => TypedBufferWidth::XY,
        _ => TypedBufferWidth::XYZW,
    };
    let format_field = ((first >> 19) & 0x7f) as u8;
    let Some(format) = TypedBufferFormat::from_field(format_field) else {
        return Err(unsupported(
            mnemonic,
            "expected a supported typed-buffer format in the dword-aligned subset",
        ));
    };
    if format.components() != width.components() {
        return Err(unsupported(
            mnemonic,
            "format component count must match the instruction component count",
        ));
    }
    let index = second as u8;
    let data = (second >> 8) as u8;
    let resource = ((second >> 16) & 0x1f) as u8 * 4;
    if resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs",
        ));
    }
    let components = width.components();
    if !data.is_multiple_of(components) || data.checked_add(components - 1).is_none() {
        return Err(unsupported(
            mnemonic,
            "expected an aligned consecutive VGPR range",
        ));
    }
    let instruction = if op < 4 {
        Instruction::TypedBufferLoad {
            data,
            index,
            resource,
            width,
            format,
        }
    } else {
        Instruction::TypedBufferStore {
            data,
            index,
            resource,
            width,
            format,
        }
    };
    Ok((instruction, 8))
}

fn buffer_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    atomic: bool,
) -> Result<(u8, u8, u8, bool), DecodeErrorKind> {
    // OFFSET, OFFEN, IDXEN, GLC, DLC, LDS and the reserved bit before OP.
    const ADDRESS_MODE_MASK: u32 = 0x0003_ffff;
    const IDXEN: u32 = 1 << 13;
    const GLC: u32 = 1 << 14;

    // SOFFSET is inline zero. TFE, SLC and the reserved high operand bit are zero.
    let mode = first & ADDRESS_MODE_MASK;
    let returning = atomic && mode & GLC != 0;
    if mode != IDXEN && (!atomic || mode != (IDXEN | GLC)) || second & 0xffe0_0000 != 0x8000_0000 {
        return Err(unsupported(
            mnemonic,
            if atomic {
                "expected idxen alone with zero offsets; GLC only selects an atomic return"
            } else {
                "expected idxen alone with zero offsets"
            },
        ));
    }

    let index = second as u8;
    let data = (second >> 8) as u8;
    let resource = ((second >> 16) & 0x1f) as u8 * 4;
    // AMD RDNA 2 ISA §3.6.2. A resource descriptor requires four normal SGPRs.
    if resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs",
        ));
    }
    Ok((data, index, resource, returning))
}

/// FLAT/GLOBAL operand validation for the bounded synthetic subset: zero
/// immediate offset, null SADDR, no cache-control bits and no LDS aperture.
fn flat_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    load: bool,
    dwords: u8,
) -> Result<(u8, u8), DecodeErrorKind> {
    // OFFSET bits 0-11, DLC bit 12, LDS bit 13, GLC bit 16 and SLC bit 17 are
    // all clear; SEG and OP are covered by the opcode match itself.
    if first & 0x0003_3fff != 0 {
        return Err(unsupported(
            mnemonic,
            "expected zero offset with cache-control and LDS bits clear",
        ));
    }
    let bytes = second.to_le_bytes();
    let addr = bytes[0];
    let data_field = bytes[1];
    let saddr = bytes[2];
    let vdst = bytes[3];
    // SADDR is the null scalar register and its high bit is clear.
    if saddr != 0x7d {
        return Err(unsupported(mnemonic, "expected a null scalar address"));
    }
    let data = if load {
        if data_field != 0 {
            return Err(unsupported(mnemonic, "load encodes a nonzero data field"));
        }
        vdst
    } else {
        if vdst != 0 {
            return Err(unsupported(
                mnemonic,
                "store encodes a nonzero destination field",
            ));
        }
        data_field
    };
    if usize::from(data) + usize::from(dwords) > 256 {
        return Err(unsupported(
            mnemonic,
            "consecutive VGPR range exceeds the register file",
        ));
    }
    if usize::from(addr) + 1 > 255 {
        return Err(unsupported(
            mnemonic,
            "address pair exceeds the register file",
        ));
    }
    Ok((data, addr))
}

/// SCRATCH operand validation for the bounded synthetic subset: signed immediate
/// offset, null SADDR (so the VGPR supplies the private-memory offset), no
/// cache-control bits and no LDS aperture.
fn scratch_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    load: bool,
    dwords: u8,
) -> Result<(u8, u8, i16), DecodeErrorKind> {
    if first & 0x0003_3000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected cache-control and LDS bits clear",
        ));
    }
    let bytes = second.to_le_bytes();
    let addr = bytes[0];
    let data_field = bytes[1];
    let saddr = bytes[2];
    let vdst = bytes[3];
    if saddr != 0x7d {
        return Err(unsupported(mnemonic, "expected a null scalar address"));
    }
    let data = if load {
        if data_field != 0 {
            return Err(unsupported(mnemonic, "load encodes a nonzero data field"));
        }
        vdst
    } else {
        if vdst != 0 {
            return Err(unsupported(
                mnemonic,
                "store encodes a nonzero destination field",
            ));
        }
        data_field
    };
    if usize::from(data) + usize::from(dwords) > 256 {
        return Err(unsupported(
            mnemonic,
            "consecutive VGPR range exceeds the register file",
        ));
    }
    let raw = first & 0xfff;
    let imm = if raw & 0x800 != 0 {
        (raw | 0xf000) as u16 as i16
    } else {
        raw as i16
    };
    Ok((data, addr, imm))
}

/// VOPC: SRC0 in bits 0-8, VSRC1 in bits 9-16 (RDNA 2 ISA section 12.9). The
/// destination is implicitly `vcc_lo`. SRC0 excludes inline float constants,
/// `vcc_hi`, EXEC, M0, TTMPs and the condition selectors (SDWA 249, DPP 250/233).
fn vector_compare(
    op: VectorCompareOp,
    first: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let src1 = ((first >> 9) & 0xff) as u8;
    let mnemonic = op.assembly_name();
    if op.semantics().width == 64 {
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
    if op.semantics().width == 16 && first & 0x1ff == 255 {
        return Err(unsupported(mnemonic, "literal in 16-bit compare"));
    }
    // VOPC binary32 compares (#786): the guide does not define how a float
    // operation reads an integer inline constant (selectors 128-208).
    // PHOENIX_V59_LANE_MASK: inline zero has the same bit representation
    // in the integer and floating domains. Floating selectors preserve IEEE bits.
    if op.semantics().operands == OperandRule::VopcVccF32 {
        let selector = first & 511;
        if let Some(bits) = if selector == 128 {
            Some(0)
        } else {
            phoenix_v13_fp32_inline(selector)
        } {
            return Ok((
                Instruction::VectorCompare {
                    op,
                    src0: VectorSource::Immediate(bits),
                    src1,
                },
                4,
            ));
        }
    }
    if op.semantics().operands == OperandRule::VopcVccF32 && matches!(first & 0x1ff, 128..=208) {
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

/// SRC0 selectors from guide Table 20 that the VOP1 path resolves itself.
const VCC_HI: u32 = 107;
const M0: u32 = 124;
const NULL_SOURCE: u32 = 125;

/// The SRC0 of a VOP1 unary form. On top of the generic vector sources it
/// carries the classes Table 20 gives for VOP1 alone: `vcc_hi`, `m0`, `null`
/// and the nine inline floats, whose bit pattern follows the source width.
fn vop1_unary_src0(
    op: VectorUnaryOp,
    first: u32,
    bytes: &[u8],
) -> Result<(VectorSource, u8), DecodeErrorKind> {
    let selector = first & 0x1ff;
    if let Some(bits) = vop1_inline_float(op.semantics().operands, selector) {
        return Ok((VectorSource::Immediate(bits), 4));
    }
    match selector {
        VCC_HI => Ok((VectorSource::Scalar(VCC_HI as u8), 4)),
        M0 => Ok((VectorSource::Scalar(M0 as u8), 4)),
        NULL_SOURCE => Ok((VectorSource::Immediate(0), 4)),
        _ => vector_src0(first, bytes, op.assembly_name()),
    }
}

/// Inline float SRC0 selectors 240-248 (guide Table 20): one binary32 bit
/// pattern when the form reads a binary32 source, the binary16 pattern when
/// the form reads a binary16 source. Integer-source rules reject them.
fn vop1_inline_float(rule: OperandRule, selector: u32) -> Option<u32> {
    let half = match rule {
        OperandRule::Vop1F32 | OperandRule::Vop1HalfFromF32 => false,
        OperandRule::Vop1HalfToF32 | OperandRule::Vop1HalfToInt | OperandRule::Vop1HalfRound => {
            true
        }
        _ => return None,
    };
    let single = match selector {
        240 => 0x3f00_0000, // +0.5
        241 => 0xbf00_0000, // -0.5
        242 => 0x3f80_0000, // +1.0
        243 => 0xbf80_0000, // -1.0
        244 => 0x4000_0000, // +2.0
        245 => 0xc000_0000, // -2.0
        246 => 0x4080_0000, // +4.0
        247 => 0xc080_0000, // -4.0
        248 => 0x3e22_f983, // 1/(2*pi)
        _ => return None,
    };
    if !half {
        return Some(single);
    }
    Some(match selector {
        240 => 0x3800,
        241 => 0xb800,
        242 => 0x3c00,
        243 => 0xbc00,
        244 => 0x4000,
        245 => 0xc000,
        246 => 0x4400,
        247 => 0xc400,
        // Guide Table 20 pins the binary16 pattern of 1/(2*pi).
        _ => 0x3118,
    })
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
        255 => {
            let len = base_len + 4;
            (VectorSource::Immediate(word(bytes, len)?), len)
        }
        SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16 => dpp_source(bytes, source, mnemonic)?,
        256..=511 => (VectorSource::Register(source as u8), base_len),
        _ => {
            return Err(unsupported(
                mnemonic,
                "expected a VGPR, normal SGPR, vcc_lo, inline integer or literal",
            ));
        }
    })
}

/// A DPP-modified SRC0. Selectors 233, 234 and 250 replace SRC0 and add a
/// second dword in its place (AMD RDNA 2 ISA guide Table 77), whose layout is
/// Table 90 for DPP16 and Table 92 for DPP8.
///
/// The DPP16 dword also carries four source-modifier bits, which have no home
/// on a VOP1 or VOP2 source; they are refused rather than dropped.
fn dpp_source(
    bytes: &[u8],
    selector: u32,
    mnemonic: &'static str,
) -> Result<(VectorSource, u8), DecodeErrorKind> {
    // The base word plus the control dword.
    let len = 8;
    let control = word(bytes, len)?;
    // The public XML identifies DPP extensions per form. A family being
    // compatible with DPP does not imply every operation allows it.
    if xenora_isa::meta::identify(bytes).is_err() {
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
        // AMD RDNA 2 ISA Table 77: selectors 240 and 242 supply +0.5f and +1.0f.
        240 => (VectorSource::Immediate(0x3f00_0000), base_len),
        242 => (VectorSource::Immediate(0x3f80_0000), base_len),
        SRC_DPP8 | SRC_DPP8_FI | SRC_DPP16 => dpp_source(bytes, source, "v_mov_b32_e32")?,
        255 => {
            let len = base_len + 4;
            (VectorSource::Immediate(word(bytes, len)?), len)
        }
        256..=511 => (VectorSource::Register(source as u8), base_len),
        _ => {
            return Err(unsupported(
                "v_mov_b32_e32",
                "expected a VGPR, normal SGPR, vcc_lo, inline integer, inline +0.5f/+1.0f or literal",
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
    if src2 != 128 {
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
    // OP_SEL (first bits 11-14), CLAMP (15), OMOD (second bits 27-28), and the
    // unused SRC2 modifier bit are outside the bounded form.
    if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
        return Err(unsupported(mnemonic, "expected no OP_SEL, CLAMP or OMOD"));
    }
    // PHOENIX_V59_LEGACY: unused SRC2 is encoded as zero or inline zero.
    if !matches!((second >> 18) & 0x1ff, 0 | 128) {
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
        },
        len,
    ))
}

fn vop3_vgpr2(
    op: VectorAluVop3Op,
    first: u32,
    second: u32,
) -> Result<Instruction, DecodeErrorKind> {
    let (src0, src1) = vop3_vgpr2_sources(op.assembly_name(), first, second)?;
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
        || (second >> 18) & 0x1ff != 128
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
    first: u32,
    second: u32,
) -> Result<(u8, u8), DecodeErrorKind> {
    let src0 = second & 0x1ff;
    let src1 = (second >> 9) & 0x1ff;
    if first & 0xff00 != 0 || second >> 18 != 128 || src0 < 256 || src1 < 256 {
        return Err(unsupported(
            mnemonic,
            "expected two VGPR sources and no modifiers",
        ));
    }
    Ok((src0 as u8, src1 as u8))
}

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
    if (second >> 18) & 0x1ff != 128 {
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
    if (second >> 18) & 0x1ff != 128 {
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
    if (second >> 18) & 0x1ff != 128 {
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

const HANDWRITTEN_FORMS: [(&str, EncodingFamily); 58] = [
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
    ("IMAGE_SAMPLE_C", EncodingFamily::Mimg),
    ("IMAGE_SAMPLE_C_L", EncodingFamily::Mimg),
    ("IMAGE_SAMPLE_C_LZ", EncodingFamily::Mimg),
    ("V_CMPX_LT_F32", EncodingFamily::Vopc),
    ("V_CMPX_EQ_F32", EncodingFamily::Vopc),
    ("V_CMPX_LE_F32", EncodingFamily::Vopc),
    ("V_CMPX_GT_F32", EncodingFamily::Vopc),
    ("V_CMPX_GE_F32", EncodingFamily::Vopc),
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
        || (second >> 9) & 0x1ff != 128
        || (second >> 18) & 0x1ff != 128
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
fn phoenix_v11_int_src(
    bits: u32,
    bytes: &[u8],
    mnemonic: &'static str,
) -> Result<(VectorSource, u8), DecodeErrorKind> {
    Ok(match bits {
        0..=106 => (VectorSource::Scalar(bits as u8), 8),
        128..=192 => (VectorSource::Immediate(bits - 128), 8),
        193..=208 => (VectorSource::Immediate(192u32.wrapping_sub(bits)), 8),
        255 => (VectorSource::Immediate(word(bytes, 12)?), 12),
        256..=511 => (VectorSource::Register(bits as u8), 8),
        _ => return Err(unsupported(mnemonic, "unsupported integer source selector")),
    })
}
fn phoenix_v11_int3(
    op: VectorIntegerTernaryVop3Op,
    first: u32,
    second: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let x = second & 511;
    let y = (second >> 9) & 511;
    let z = (second >> 18) & 511;
    if x >= 256 && y >= 256 && z >= 256 {
        return Ok((vop3_int3_vgpr(op, first, second)?, 8));
    }
    if first & 0xff00 != 0 || second >> 27 != 0 {
        return Err(unsupported(
            op.assembly_name(),
            "integer VOP3 modifiers unsupported",
        ));
    }
    // Restrict new admission to shift/add and bitwise integer operations for
    // which the existing compiler already has a bit-exact arithmetic lowering.
    if !matches!(
        op.lowering(),
        VectorTernary::LshlAddU32
            | VectorTernary::AddLshlU32
            | VectorTernary::Add3U32
            | VectorTernary::LshlOrB32
            | VectorTernary::AndOrB32
            | VectorTernary::Or3B32
            | VectorTernary::BfiB32
    )
    /* PHOENIX_V63_BFI */
    {
        return Err(unsupported(
            op.assembly_name(),
            "mixed integer VOP3 operation outside subset",
        ));
    }
    let source = |r| {
        if matches!(op.lowering(), VectorTernary::BfiB32) {
            if let Some(bits) = phoenix_v13_fp32_inline(r) {
                return Ok((VectorSource::Immediate(bits), 8));
            }
        }
        phoenix_v11_int_src(r, bytes, op.assembly_name())
    };
    let (src0, a) = source(x)?;
    let (src1, b) = source(y)?;
    let (src2, c) = source(z)?;
    Ok((
        Instruction::VectorIntegerMixedVop3 {
            op,
            dst: first as u8,
            src0,
            src1,
            src2,
        },
        a.max(b).max(c),
    ))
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
    if first & 0xff00 != 0
        || second >> 27 != 0
        || src0 < 256
        || src1 < 256
        || src2 != u32::from(VCC_LO)
    {
        return Err(unsupported(
            op.assembly_name(),
            "expected two VGPR numeric sources, vcc_lo as SRC2, and no modifiers",
        ));
    }
    Ok(Instruction::VectorCndmaskVop3 {
        op,
        dst: first as u8,
        src0: src0 as u8,
        src1: src1 as u8,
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
    let (src0, src1) = vop3_vgpr2_sources(op.assembly_name(), first, second)?;
    Ok(Instruction::VectorBinaryVop3 {
        op,
        dst: first as u8,
        src0,
        src1,
    })
}

#[cfg(test)]
mod phoenix_v9_nop_tests {
    use super::*;
    fn words(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    #[test]
    fn phoenix_v9_literal_framing() {
        // Synthetic VOP3 marker, not extracted game data.
        let code = words(&[
            0xd580_1234,
            255 << 18,
            0x1234_abcd,
            0xbf80_0000,
            0xbf81_0000,
        ]);
        let d = decode(Architecture::Gfx1030, &code).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].instruction, Instruction::VectorNop);
        assert_eq!(d[0].byte_len, 12);
        assert_eq!(d[1].offset, 12);
        assert_eq!(d[2].offset, 16);
        assert!(decode(Architecture::Gfx1030, &code[..8]).is_err());
        for shift in [0, 9, 18] {
            let code = words(&[0xd580_0000, 255 << shift, 0, 0xbf81_0000]);
            assert_eq!(
                decode(Architecture::Gfx1030, &code).unwrap()[0].byte_len,
                12
            );
        }
        assert_eq!(
            decode(Architecture::Gfx1030, &words(&[0xd580_0000, 0])).unwrap()[0].byte_len,
            8
        );
        assert!(decode(Architecture::Gfx1030, &words(&[0xbf80_0010])).is_err());
    }
}

#[cfg(test)]
#[test]
fn phoenix_v10_prefetch_framing() {
    let bytes: Vec<u8> = [0xbfa00003u32, 0xbfa01234, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let d = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(
        d[0].instruction,
        Instruction::InstructionPrefetch { hint: 3 }
    );
    assert_eq!(
        d[1].instruction,
        Instruction::InstructionPrefetch { hint: 0x1234 }
    );
    assert_eq!(d[2].offset, 8);
    assert_eq!(d[0].instruction.to_string(), "s_inst_prefetch 0x3");
}

#[cfg(test)]
#[test]
fn phoenix_v11_mixed_integer_framing() {
    use VectorSource::*;
    assert_eq!(
        phoenix_v11_int_src(132, &[], "test").unwrap(),
        (Immediate(4), 8)
    );
    assert_eq!(
        phoenix_v11_int_src(208, &[], "test").unwrap(),
        (Immediate(0xfffffff0), 8)
    );
    assert_eq!(phoenix_v11_int_src(3, &[], "test").unwrap(), (Scalar(3), 8));
    assert_eq!(
        phoenix_v11_int_src(259, &[], "test").unwrap(),
        (Register(3), 8)
    );
    assert!(phoenix_v11_int_src(255, &[0; 8], "test").is_err());
    let mut b = [0u8; 12];
    b[8..12].copy_from_slice(&0x12345678u32.to_le_bytes());
    assert_eq!(
        phoenix_v11_int_src(255, &b, "test").unwrap(),
        (Immediate(0x12345678), 12)
    );
    let d = decode(
        Architecture::Gfx1030,
        &[0x0a, 0x00, 0x85, 0xbf, 0, 0, 0x81, 0xbf],
    );
    assert!(d.is_err()); // target outside stream, never silently accepted
    let d = decode(Architecture::Gfx1030, &[0, 0, 0x85, 0xbf, 0, 0, 0x81, 0xbf]).unwrap();
    assert_eq!(d[0].branch_target(), Some(4));
    assert_eq!(
        d[0].instruction,
        Instruction::BranchSccNonzero { target: 4 }
    );
    let b: Vec<u8> = [
        0xd7460002u32,
        (3u32 << 18) | (131u32 << 9) | 256u32,
        0xbf810000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let d = decode(Architecture::Gfx1030, &b).unwrap();
    assert_eq!(d[0].byte_len, 8);
    assert_eq!(
        d[0].instruction,
        Instruction::VectorIntegerMixedVop3 {
            op: VectorIntegerTernaryVop3Op::LshlAddU32,
            dst: 2,
            src0: Register(0),
            src1: Immediate(3),
            src2: Scalar(3)
        }
    );
    let b: Vec<u8> = [0x34020480u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let d = decode(Architecture::Gfx1030, &b).unwrap();
    assert!(matches!(
        d[0].instruction,
        Instruction::VectorAlu {
            op: VectorAluOp::LshlrevB32,
            src0: Immediate(0),
            ..
        }
    ));
}

#[cfg(test)]
#[test]
fn phoenix_v12_observed_decoder_forms() {
    let code = |words: &[u32]| {
        words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>()
    };
    let d = decode(
        Architecture::Gfx1030,
        &code(&[0xf4080202, 0xfa000040, 0xbf810000]),
    )
    .unwrap();
    assert_eq!(
        d[0].instruction,
        Instruction::ScalarPointerLoad {
            dst: 8,
            base: 4,
            offset: 64,
            dwords: 4
        }
    );
    let d = decode(
        Architecture::Gfx1030,
        &code(&[0xf40c0202, 0xfa000000, 0xbf810000]),
    )
    .unwrap();
    assert_eq!(
        d[0].instruction,
        Instruction::ScalarPointerLoad {
            dst: 8,
            base: 4,
            offset: 0,
            dwords: 8
        }
    );
    let d = decode(Architecture::Gfx1030, &code(&[0xc80a0002, 0xbf810000])).unwrap();
    assert_eq!(
        d[0].instruction,
        Instruction::InterpolateMove {
            dst: 2,
            parameter: 2,
            attribute: 0,
            component: 0
        }
    );
    let d = decode(
        Architecture::Gfx1030,
        &code(&[0xd5690001, 0x00020005, 0xbf810000]),
    )
    .unwrap();
    assert!(matches!(
        d[0].instruction,
        Instruction::VectorBinaryMixedVop3 {
            dst: 1,
            src0: VectorSource::Scalar(5),
            src1: VectorSource::Register(0),
            ..
        }
    ));
    assert!(
        decode(
            Architecture::Gfx1030,
            &code(&[0xf4080202, 0xfa000041, 0xbf810000])
        )
        .is_err()
    );
    assert!(decode(Architecture::Gfx1030, &code(&[0xc80a0003, 0xbf810000])).is_err());
}

// RDNA2 binary32 inline constants: retain the exact IEEE encoding, not an
// integer cast and not a host-dependent approximation of the constant.
fn phoenix_v13_fp32_inline(selector: u32) -> Option<u32> {
    Some(match selector {
        240 => 0x3f000000,
        241 => 0xbf000000,
        242 => 0x3f800000,
        243 => 0xbf800000,
        244 => 0x40000000,
        245 => 0xc0000000,
        246 => 0x40800000,
        247 => 0xc0800000,
        248 => 0x3e22f983,
        _ => return None,
    })
}
#[cfg(test)]
#[test]
fn phoenix_v13_inline_and_mixed_sources() {
    for (selector, bits) in [(240, 0x3f000000), (241, 0xbf000000), (248, 0x3e22f983)] {
        let code: Vec<u8> = [0x06000000u32 | selector, 0xbf810000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let d = decode(Architecture::Gfx1030, &code).unwrap();
        assert_eq!(d[0].byte_len, 4);
        assert!(
            matches!(d[0].instruction,Instruction::VectorAlu{src0:VectorSource::Immediate(v),..} if v==bits)
        );
    }
    let code: Vec<u8> = [0x361c0281u32, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let d = decode(Architecture::Gfx1030, &code).unwrap();
    assert!(matches!(
        d[0].instruction,
        Instruction::VectorAlu {
            src0: VectorSource::Immediate(1),
            ..
        }
    ));
    assert!(phoenix_v13_fp32_inline(249).is_none());
}

fn phoenix_v14_decode(
    first: u32,
    bytes: &[u8],
) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    // Leave the historical exact waits to their established representations.
    if first & 0xffff_0000 == 0xbf8c_0000 && !matches!(first, 0xbf8c3f70 | 0xbf8cc07f) {
        if first & 0x80 != 0 {
            return Err(unsupported("s_waitcnt", "reserved wait bit"));
        }
        return Ok(Some((
            Instruction::NativeWaitCounts {
                vm: ((first & 15) | ((first >> 10) & 48)) as u8,
                exp: ((first >> 4) & 7) as u8,
                lgkm: ((first >> 8) & 63) as u8,
            },
            4,
        )));
    }
    let image = first & !0x0000_0f00;
    if image == 0xf090_0028 || image == 0xf11c_0008 {
        let second = word(bytes, 8)?;
        let dmask = ((first >> 8) & 15) as u8;
        let dst = ((second >> 8) & 255) as u8;
        let coord = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        let sampler = (((second >> 21) & 31) * 4) as u8;
        let gather = image == 0xf11c_0008;
        let n = if gather { 4 } else { dmask.count_ones() as u16 };
        let addresses = if gather { 2 } else { 4 };
        if second & 0xfc00_0000 != 0
            || dmask == 0
            || (gather && !dmask.is_power_of_two())
            || u16::from(dst) + n > 256
            || u16::from(coord) + addresses > 256
            || resource > 98
            || sampler > 102
        {
            return Err(unsupported(
                "native image",
                "descriptor, coordinate or result span",
            ));
        }
        return Ok(Some((
            if gather {
                Instruction::NativeGather4Lz {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                }
            } else {
                Instruction::NativeSampleArrayL {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                }
            },
            8,
        )));
    }
    if first == 0xe03c_1000 {
        let second = word(bytes, 8)?;
        // OFFEN, immediate byte offset 0, null/inline-zero SOFFSET, no flags.
        if second & 0xffe0_0000 != 0x8000_0000 {
            return Err(unsupported(
                "buffer_load_dwordx3",
                "unsupported offset or flags",
            ));
        }
        let dst = ((second >> 8) & 255) as u8;
        let address = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        if dst > 253 || resource > 102 {
            return Err(unsupported("buffer_load_dwordx3", "register span"));
        }
        return Ok(Some((
            Instruction::NativeBufferLoad3 {
                dst,
                address,
                resource,
            },
            8,
        )));
    }
    if first & 0xffff_fccf == 0xf800_1c0f {
        let second = word(bytes, 8)?;
        let target = ((first >> 4) & 63) as u8;
        if target > 3 || second >> 16 != 0 {
            return Err(unsupported("exp", "compressed MRT encoding"));
        }
        return Ok(Some((
            Instruction::NativeCompressedExport {
                target,
                sources: [second as u8, (second >> 8) as u8],
                done: first & 0x800 != 0,
                valid_mask: first & 0x1000 != 0,
            },
            8,
        )));
    }
    if first & 0xfe01_fe00 == 0x7e00_4e00 {
        let (src, len) = if let Some(bits) = phoenix_v13_fp32_inline(first & 511) {
            (VectorSource::Immediate(bits), 4)
        } else {
            vector_src0(first, bytes, "v_log_f32")?
        };
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported(
                "v_log_f32",
                "DPP log requires separate lowering",
            ));
        }
        return Ok(Some((
            Instruction::NativeLogF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        )));
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v14_native_forms() {
    let d = |words: &[u32]| {
        decode(
            Architecture::Gfx1030,
            &words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(
        d(&[0xbf8c3f71])[0].instruction,
        Instruction::NativeWaitCounts {
            vm: 1,
            exp: 7,
            lgkm: 63
        }
    );
    assert_eq!(
        d(&[0xbf8cc27f])[0].instruction,
        Instruction::NativeWaitCounts {
            vm: 63,
            exp: 7,
            lgkm: 2
        }
    );
    assert_eq!(
        d(&[0xf0900728, 0x00020000])[0].instruction,
        Instruction::NativeSampleArrayL {
            dst: 0,
            coord: 0,
            resource: 8,
            sampler: 0,
            dmask: 7
        }
    );
    assert_eq!(
        d(&[0xf11c0108, 0x00820303])[0].instruction,
        Instruction::NativeGather4Lz {
            dst: 3,
            coord: 3,
            resource: 8,
            sampler: 16,
            dmask: 1
        }
    );
    assert_eq!(
        d(&[0xe03c1000, 0x80000101])[0].instruction,
        Instruction::NativeBufferLoad3 {
            dst: 1,
            address: 1,
            resource: 0
        }
    );
    assert_eq!(
        d(&[0xf8001c0f, 0x00000100])[0].instruction,
        Instruction::NativeCompressedExport {
            target: 0,
            sources: [0, 1],
            done: true,
            valid_mask: true
        }
    );
    assert_eq!(
        d(&[0x7e064f03])[0].instruction,
        Instruction::NativeLogF32 {
            dst: 3,
            src: VectorSource::Register(3)
        }
    );
    assert!(decode(Architecture::Gfx1030, &0xf0900728u32.to_le_bytes()).is_err());
    assert!(decode(Architecture::Gfx1030, &0xbf8c0080u32.to_le_bytes()).is_err());
}

// Observed forms checked against GFX1030 disassembly. Modifier and operand
// restrictions are intentional; do not discard unknown bits.
fn phoenix_v15_decode(
    first: u32,
    bytes: &[u8],
) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    let fp_src = |word0: u32, name: &'static str| -> Result<(VectorSource, u8), DecodeErrorKind> {
        let selector = word0 & 511;
        if let Some(bits) = phoenix_v13_fp32_inline(selector) {
            return Ok((VectorSource::Immediate(bits), 4));
        }
        if matches!(selector, 128..=208) {
            return Err(unsupported(name, "integer inline float selector"));
        }
        let (src, len) = vector_src0(word0, bytes, name)?;
        if matches!(src, VectorSource::Dpp(_)) {
            return Err(unsupported(name, "DPP requires wave semantics"));
        }
        Ok((src, len))
    };
    if first & 0xfe00_0000 == 0x5600_0000 {
        let (src0, len) = fp_src(first, "v_fmac_f32")?;
        return Ok(Some((
            Instruction::NativeFmacF32 {
                dst: ((first >> 17) & 255) as u8,
                src0,
                src1: ((first >> 9) & 255) as u8,
            },
            len,
        )));
    }
    let mode = match first & 0xffff_ff00 {
        0xd5510000 => Some(0),
        0xd5540000 => Some(1),
        0xd5570000 => Some(2),
        _ => None,
    };
    if let Some(mode) = mode {
        let second = word(bytes, 8)?;
        let sels = [second & 511, (second >> 9) & 511, (second >> 18) & 511];
        if second >> 27 != 0 || sels.iter().any(|x| *x < 256) {
            return Err(unsupported(
                "v_min/max/med3_f32",
                "expected three VGPRs and no modifiers",
            ));
        }
        return Ok(Some((
            Instruction::NativeFloatTriple {
                dst: first as u8,
                sources: sels.map(|x| x as u8),
                mode,
            },
            8,
        )));
    }
    if first & 0xfe01_fe00 == 0x7e00_4a00 {
        let (src, len) = fp_src(first, "v_exp_f32")?;
        return Ok(Some((
            Instruction::NativeExpF32 {
                dst: ((first >> 17) & 255) as u8,
                src,
            },
            len,
        )));
    }
    if first == 0xe0381000 {
        let second = word(bytes, 8)?;
        let dst = (second >> 8) as u8;
        let address = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        if second & 0xffe0_0000 != 0x8000_0000 || dst > 252 || resource > 102 {
            return Err(unsupported("buffer_load_dwordx4", "offen operand bounds"));
        }
        return Ok(Some((
            Instruction::NativeBufferLoad4Offset {
                dst,
                address,
                resource,
            },
            8,
        )));
    }
    let form = first & !0xf00;
    if matches!(form, 0xf0201028 | 0xf020100a) {
        let second = word(bytes, 8)?;
        let data = (second >> 8) as u8;
        let addr = second as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        let dmask = ((first >> 8) & 15) as u8;
        if second & 0xffe0_0000 != 0
            || resource > 98
            || dmask == 0
            || u16::from(data) + dmask.count_ones() as u16 > 256
        {
            return Err(unsupported("image_store", "descriptor/data span"));
        }
        let array = form == 0xf0201028;
        let (coords, len) = if array {
            if addr > 253 {
                return Err(unsupported("image_store", "array address span"));
            }
            ([addr, addr + 1, addr + 2], 8)
        } else {
            let extra = word(bytes, 12)?;
            if extra >> 8 != 0 {
                return Err(unsupported("image_store", "NSA padding"));
            }
            ([addr, extra as u8, 0], 12)
        };
        return Ok(Some((
            Instruction::NativeImageStore {
                data,
                coords,
                array,
                resource,
                dmask,
            },
            len,
        )));
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v15_decode_forms() {
    let d = |w: &[u32]| {
        decode(
            Architecture::Gfx1030,
            &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(
        d(&[0x560402ff, 0x3e800000])[0].instruction,
        Instruction::NativeFmacF32 {
            dst: 2,
            src0: VectorSource::Immediate(0x3e800000),
            src1: 1
        }
    );
    assert_eq!(
        d(&[0xd5510014, 0x040a0300])[0].instruction,
        Instruction::NativeFloatTriple {
            dst: 20,
            sources: [0, 1, 2],
            mode: 0
        }
    );
    assert_eq!(
        d(&[0xd5540009, 0x041e0d05])[0].instruction,
        Instruction::NativeFloatTriple {
            dst: 9,
            sources: [5, 6, 7],
            mode: 1
        }
    );
    assert_eq!(
        d(&[0xd5570009, 0x041e0d05])[0].instruction,
        Instruction::NativeFloatTriple {
            dst: 9,
            sources: [5, 6, 7],
            mode: 2
        }
    );
    assert_eq!(
        d(&[0x7e064b03])[0].instruction,
        Instruction::NativeExpF32 {
            dst: 3,
            src: VectorSource::Register(3)
        }
    );
    assert_eq!(
        d(&[0xe0381000, 0x80000400])[0].instruction,
        Instruction::NativeBufferLoad4Offset {
            dst: 4,
            address: 0,
            resource: 0
        }
    );
    // Legacy IDXEN still takes the established route, not the OFFEN extension.
    assert_eq!(
        d(&[0xe0382000, 0x80000400])[0].instruction,
        Instruction::BufferLoad {
            data: 4,
            index: 0,
            resource: 0,
            width: BufferLoadWidth::Dwordx4
        }
    );
    let bad = |w: &[u32]| {
        decode(
            Architecture::Gfx1030,
            &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
        )
        .is_err()
    };
    assert!(bad(&[0xe0381000])); // truncated
    assert!(bad(&[0xe0381000, 0x8000fd00])); // result span exceeds v255
    assert!(bad(&[0xe0381000, 0x801f0400])); // descriptor exceeds normal SGPRs
    assert!(bad(&[0xe0381000, 0x82000400])); // nonzero scalar offset selector
    assert!(bad(&[0xe0383000, 0x80000400])); // combined IDXEN/OFFEN not admitted

    assert_eq!(
        d(&[0xf0201f28, 0x00020004])[0].instruction,
        Instruction::NativeImageStore {
            data: 0,
            coords: [4, 5, 6],
            array: true,
            resource: 8,
            dmask: 15
        }
    );
    let n = d(&[0xf0201f0a, 0x00000812, 0x00000011, 0xbf810000]);
    assert_eq!(n[0].byte_len, 12);
    assert_eq!(n[1].offset, 12);
    assert_eq!(
        n[0].instruction,
        Instruction::NativeImageStore {
            data: 8,
            coords: [18, 17, 0],
            array: false,
            resource: 0,
            dmask: 15
        }
    );
    assert!(decode(Architecture::Gfx1030, &0xf0201f0au32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V15

// Exact observed GFX1030 forms, with register and reserved-bit checks.
// NSA 2D-array addresses have THREE VGPRs, not a contiguous 2D pair.
fn phoenix_v16_decode(
    first: u32,
    bytes: &[u8],
) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    if first & !0xf00 == 0xf020102a {
        let second = word(bytes, 8)?;
        let extra = word(bytes, 12)?;
        let data = (second >> 8) as u8;
        let resource = (((second >> 16) & 31) * 4) as u8;
        let dmask = ((first >> 8) & 15) as u8;
        if second & 0xffe0_0000 != 0
            || extra >> 16 != 0
            || resource > 98
            || dmask == 0
            || u16::from(data) + dmask.count_ones() as u16 > 256
        {
            return Err(unsupported("image_store", "NSA array operands"));
        }
        return Ok(Some((
            Instruction::NativeImageStore {
                data,
                coords: [second as u8, extra as u8, (extra >> 8) as u8],
                array: true,
                resource,
                dmask,
            },
            12,
        )));
    }
    if first & 0xffff_ff00 == 0xd7600000 {
        let second = word(bytes, 8)?;
        let dst = first as u8;
        let src = second & 511;
        let lane = (second >> 9) & 511;
        if dst > 105 || src < 256 || !(128..=191).contains(&lane) || second >> 18 != 0 {
            return Err(unsupported(
                "v_readlane_b32",
                "normal SGPR, VGPR and inline lane 0..63 required",
            ));
        }
        return Ok(Some((
            Instruction::NativeReadLane {
                dst,
                src: src as u8,
                lane: (lane - 128) as u8,
            },
            8,
        )));
    }
    // CMPX updates EXEC, NOT VCC on RDNA2; only the observed inline-zero form.
    if first & 0xfffe_01ff == 0x7da40080 {
        return Ok(Some((
            Instruction::NativeCmpxEqU32 {
                src: ((first >> 9) & 255) as u8,
            },
            4,
        )));
    }
    if first == 0xbefd0380 {
        return Ok(Some((Instruction::NativeNullMove, 4)));
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v16_observed_forms() {
    let d = |w: &[u32]| {
        decode(
            Architecture::Gfx1030,
            &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
        )
        .unwrap()
    };
    let a = d(&[0xf0201f2a, 0x0002040b, 0x00000a0c, 0xbf810000]);
    assert_eq!(a[0].byte_len, 12);
    assert_eq!(a[1].offset, 12);
    assert_eq!(
        a[0].instruction,
        Instruction::NativeImageStore {
            data: 4,
            coords: [11, 12, 10],
            array: true,
            resource: 8,
            dmask: 15
        }
    );
    assert_eq!(
        d(&[0xf0201f2a, 0x00040411, 0x0000160e])[0].instruction,
        Instruction::NativeImageStore {
            data: 4,
            coords: [17, 14, 22],
            array: true,
            resource: 16,
            dmask: 15
        }
    );
    assert_eq!(
        d(&[0xd7600021, 0x00010108])[0].instruction,
        Instruction::NativeReadLane {
            dst: 33,
            src: 8,
            lane: 0
        }
    );
    assert_eq!(
        d(&[0xd7600000, 0x00010908])[0].instruction,
        Instruction::NativeReadLane {
            dst: 0,
            src: 8,
            lane: 4
        }
    );
    assert_eq!(
        d(&[0xd7600000, 0x00017f08])[0].instruction,
        Instruction::NativeReadLane {
            dst: 0,
            src: 8,
            lane: 63
        }
    );
    assert_eq!(
        d(&[0x7da40880])[0].instruction,
        Instruction::NativeCmpxEqU32 { src: 4 }
    );
    assert_eq!(
        d(&[0x7da41c80])[0].instruction,
        Instruction::NativeCmpxEqU32 { src: 14 }
    );
    assert_eq!(d(&[0xbefd0380])[0].instruction, Instruction::NativeNullMove);
    // Each first-failure window in the supplied V15.1 trace, in isolation.
    let windows: &[(&[u32], u8)] = &[
        (&[0xf0201f2a, 0x0002040b, 0x00000a0c], 12),
        (&[0xf0201f2a, 0x0006040f, 0x00000e10], 12),
        (&[0xd7600000, 0x00010108], 8),
        (&[0xf0201f2a, 0x0004040b, 0x00000a0c], 12),
        (&[0xf0201f2a, 0x0004040f, 0x00000e10], 12),
        (&[0xd7600001, 0x00010108], 8),
        (&[0xf0201f2a, 0x0002040c, 0x00000a0d], 12),
        (&[0xf0201f2a, 0x00040411, 0x00001610], 12),
        (&[0xd7600002, 0x00010108], 8),
        (&[0xf0201f2a, 0x0002040a, 0x0000140b], 12),
        (&[0xf0201f2a, 0x00040411, 0x0000160e], 12),
        (&[0xbefd0380], 4),
        (&[0xd7600000, 0x00010908], 8),
        (&[0xd7600021, 0x00010108], 8),
        (&[0xd7600000, 0x00010908], 8),
        (&[0xd760001c, 0x00010108], 8),
        (&[0x7da40880], 4),
        (&[0x7da41c80], 4),
        (&[0x7da40880], 4),
        (&[0x7da40a80], 4),
    ];
    for &(words, len) in windows {
        let raw: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
        let item = decode_at(Architecture::Gfx1030, &raw, 0).unwrap();
        assert_eq!(item.byte_len, len);
    }
    let bad = |w: &[u32]| {
        decode(
            Architecture::Gfx1030,
            &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
        )
        .is_err()
    };
    assert!(bad(&[0xf0201f2a, 0x0002040b]));
    assert!(bad(&[0xf0201f2a, 0x0002040b, 0x10000]));
    assert!(bad(&[0xd7600000]));
    assert!(bad(&[0xd760006a, 0x00010108]));
}

// PHOENIX_FIRST_LIGHT_V16

// V17: preserve scalar register classes and immediate VCC selection. The
// older VGPR-only forms remain authoritative for everything else.
fn phoenix_v17_decode(
    first: u32,
    bytes: &[u8],
) -> Result<Option<(Instruction, u8)>, DecodeErrorKind> {
    if first & 0xffff_ff00 == 0xd5030000 {
        let second = word(bytes, 8)?;
        let x = second & 511;
        let y = (second >> 9) & 511;
        if x <= 105 && y <= 105 && matches!(second >> 18, 0 | 128) {
            return Ok(Some((
                Instruction::NativeScalarAddF32 {
                    dst: first as u8,
                    src0: x as u8,
                    src1: y as u8,
                },
                8,
            )));
        }
    }
    if first & 0xffff_ff00 == 0xd5010000 {
        let second = word(bytes, 8)?;
        let x = second & 511;
        let y = (second >> 9) & 511;
        if second >> 18 == 106 {
            let imm = |v: u32| match v {
                128..=192 => Some(v - 128),
                193..=208 => Some(192u32.wrapping_sub(v)),
                _ => phoenix_v13_fp32_inline(v),
            };
            if let (Some(src0), Some(src1)) = (imm(x), imm(y)) {
                return Ok(Some((
                    Instruction::NativeCndmaskImmediate {
                        dst: first as u8,
                        src0,
                        src1,
                    },
                    8,
                )));
            }
        }
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v17_observed_vop3() {
    let words: &[(u32, u32)] = &[
        (0xd5030007, 0x00000002),
        (0xd503000a, 0x00000203),
        (0xd5030007, 0x00000404),
        (0xd5030000, 0x00000806),
        (0xd5030001, 0x00000200),
        (0xd503000a, 0x00004223),
        (0xd5030003, 0x00000200),
        (0xd5030000, 0x0000381e),
        (0xd5010001, 0x01a90280),
        (0xd5010001, 0x01a90280),
    ];
    for &(a, b) in words {
        let raw: Vec<u8> = [a, b, 0xbf810000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let d = decode(Architecture::Gfx1030, &raw).unwrap();
        assert_eq!(d[0].byte_len, 8);
        assert_eq!(d[1].offset, 8);
        if a & 0xffff_ff00 == 0xd5030000 {
            assert_eq!(
                d[0].instruction,
                Instruction::NativeScalarAddF32 {
                    dst: a as u8,
                    src0: (b & 511) as u8,
                    src1: ((b >> 9) & 511) as u8
                }
            );
        } else {
            assert_eq!(
                d[0].instruction,
                Instruction::NativeCndmaskImmediate {
                    dst: 1,
                    src0: 0,
                    src1: 1
                }
            );
        }
    }
    for (a, b) in [
        (0xd5030107u32, 2u32),
        (0xd5030007, 0x80000002),
        (0xd5010001, 0x01ad0280),
    ] {
        let raw: Vec<u8> = [a, b].into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(phoenix_v17_decode(a, &raw).unwrap().is_none());
    }
    let d = decode(Architecture::Gfx1030, &0x7d840c80u32.to_le_bytes()).unwrap();
    assert!(matches!(
        d[0].instruction,
        Instruction::VectorCompare {
            src0: VectorSource::Immediate(0),
            src1: 6,
            ..
        }
    ));
    assert!(phoenix_v17_decode(0xd5030007, &0xd5030007u32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V17

#[cfg(test)]
#[test]
fn phoenix_v50_wide_smem_and_fma_decode() {
    let code = |ws: &[u32]| ws.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>();
    for (opcode, count) in [(0xf42c0000u32, 8), (0xf4300008, 16)] {
        let d = decode(
            Architecture::Gfx1030,
            &code(&[opcode, 0xfa000040, 0xbf810000]),
        )
        .unwrap();
        assert!(
            matches!(d[0].instruction,Instruction::ScalarBufferLoad{dwords,offset:64,..} if dwords==count)
        );
        assert_eq!(d[1].offset, 8);
    }
    let d = decode(
        Architecture::Gfx1030,
        &code(&[
            0xd54b0108,
            0x20000000 | 256 | (257 << 9) | (258 << 18),
            0xbf810000,
        ]),
    )
    .unwrap();
    assert_eq!(
        d[0].instruction,
        Instruction::NativeFmaF32 {
            dst: 8,
            sources: [
                VectorSource::Register(0),
                VectorSource::Register(1),
                VectorSource::Register(2)
            ],
            abs: 1,
            neg: 1
        }
    );
    let literal = decode(
        Architecture::Gfx1030,
        &code(&[
            0xd54b0008,
            256 | (1 << 9) | (255 << 18),
            0x3f800000,
            0xbf810000,
        ]),
    )
    .unwrap();
    assert_eq!(literal[0].byte_len, 12);
    assert_eq!(literal[1].offset, 12);
    assert!(decode(Architecture::Gfx1030, &code(&[0xf4300001, 0xfa000000])).is_err());
    assert!(decode(Architecture::Gfx1030, &code(&[0xd54b8000, 0])).is_err());
    assert!(decode(Architecture::Gfx1030, &code(&[0xd54b0000])).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_pair_and_mixed_decode() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    for (w, dst) in [
        (0xbe8e047eu32, 14),
        (0xbe84047e, 4),
        (0xbe94047e, 20),
        (0xbea0047e, 32),
        (0xbeb0047e, 48),
    ] {
        let d = decode_at(Architecture::Gfx1030, &raw(&[w]), 0).unwrap();
        assert_eq!(
            d.instruction,
            Instruction::NativeMaskPair {
                dst,
                src: 126,
                wqm: false
            }
        );
    }
    assert_eq!(
        decode_at(Architecture::Gfx1030, &raw(&[0xbefe0a7e]), 0)
            .unwrap()
            .instruction,
        Instruction::NativeMaskPair {
            dst: 126,
            src: 126,
            wqm: true
        }
    );
    assert!(decode_at(Architecture::Gfx1030, &raw(&[0xbe8f047e]), 0).is_err());
    assert!(matches!(
        decode_at(Architecture::Gfx1030, &raw(&[0xf4300100, 0xfa000000]), 0)
            .unwrap()
            .instruction,
        Instruction::ScalarBufferLoad {
            dst: 4,
            dwords: 16,
            ..
        }
    ));
    assert!(decode_at(Architecture::Gfx1030, &raw(&[0xf4300080, 0xfa000000]), 0).is_err());
    let d = decode_at(
        Architecture::Gfx1030,
        &raw(&[0xd5510108, 256 | (1 << 9) | (242 << 18)]),
        0,
    )
    .unwrap();
    assert_eq!(
        d.instruction,
        Instruction::NativeFloatTripleMixed {
            dst: 8,
            sources: [
                VectorSource::Register(0),
                VectorSource::Scalar(1),
                VectorSource::Immediate(0x3f800000)
            ],
            mode: 0,
            abs: 1,
            neg: 0
        }
    );
}

#[cfg(test)]
#[test]
fn phoenix_v53_pair_logic_decode() {
    let make = |opcode: u32, dst: u8, a: u8, b: u8| {
        opcode | (u32::from(dst) << 16) | (u32::from(b) << 8) | u32::from(a)
    };
    for (op, base) in [
        (0, 0x87800000),
        (1, 0x88800000),
        (2, 0x89800000),
        (3, 0x8a800000),
    ] {
        let word = make(base, 126, 126, 14);
        let d = decode_at(Architecture::Gfx1030, &word.to_le_bytes(), 0).unwrap();
        assert_eq!(
            d.instruction,
            Instruction::NativeMaskLogic {
                dst: 126,
                src0: 126,
                src1: 14,
                op
            }
        );
        assert_eq!(d.byte_len, 4);
        assert!(
            decode_at(
                Architecture::Gfx1030,
                &make(base, 126, 126, 15).to_le_bytes(),
                0
            )
            .is_err()
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v55_operand_forms() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let d = |w: &[u32]| decode(Architecture::Gfx1030, &raw(w)).unwrap();
    let n = d(&[0xf0800f08, 0x00c01302, 0xbf810000]);
    assert_eq!(
        n[0].instruction,
        Instruction::NativeImageSample2d {
            dst: 19,
            coords: [2, 3],
            resource: 0,
            sampler: 24,
            dmask: 15
        }
    );
    assert_eq!(n[1].offset, 8);
    let n = d(&[0xf0800f0a, 0x00681304, 7, 0xbf810000]);
    assert_eq!(
        n[0].instruction,
        Instruction::NativeImageSample2d {
            dst: 19,
            coords: [4, 7],
            resource: 32,
            sampler: 12,
            dmask: 15
        }
    );
    assert_eq!(n[1].offset, 12);
    assert_eq!(
        d(&[0x7da40d09])[0].instruction,
        Instruction::NativeCmpxEqU32Mixed {
            src0: VectorSource::Register(9),
            src1: 6
        }
    );
    assert_eq!(
        d(&[0xf4080314, 0, 0xbf810000])[0].instruction,
        Instruction::NativeScalarPointerLoadReg {
            dst: 12,
            base: 40,
            offset: 0,
            soffset: 0,
            dwords: 4
        }
    );
    assert_eq!(
        d(&[0xf4080a14, 0x02000000])[0].instruction,
        Instruction::NativeScalarPointerLoadReg {
            dst: 40,
            base: 40,
            offset: 0,
            soffset: 1,
            dwords: 4
        }
    );
    for w in [
        &[0xf0800f0a, 0x00681304][..],
        &[0xf0800f0a, 0x00681304, 0x107],
        &[0xf0800f08, 0x00c013ff],
        &[0xf4080314],
        &[0xf4080314, 1],
    ] {
        assert!(decode(Architecture::Gfx1030, &raw(w)).is_err(), "{w:x?}");
    }
}

#[cfg(test)]
#[test]
fn phoenix_v58_descriptor_transport_decode() {
    let raw = 0xbf808208u32.to_le_bytes();
    let n = decode(Architecture::Gfx1030, &raw).unwrap();
    assert_eq!(n[0].instruction, Instruction::ScalarNop { cycles: 0x8208 });
    assert!(decode(Architecture::Gfx1030, &0xbf808209u32.to_le_bytes()).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_legacy_decode() {
    let raw = |w: &[u32]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let n = decode(
        Architecture::Gfx1030,
        &raw(&[0xd5070002, 0x00000602, 0xbf810000]),
    )
    .unwrap();
    assert!(matches!(
        n[0].instruction,
        Instruction::VectorFloatAluVop3 {
            dst: 2,
            src0: VectorSource::Scalar(2),
            src1: VectorSource::Scalar(3),
            abs: 0,
            neg: 0,
            ..
        }
    ));
    assert_eq!(n[1].offset, 8);
    assert!(decode(Architecture::Gfx1030, &raw(&[0xd5070002, 0x00040602])).is_err());
}

// PHOENIX_V59_RCP: GFX10 VOP1 opcode 42 (v_rcp_f32).
#[cfg(test)]
#[test]
fn phoenix_v59_rcp_decode() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let n = decode(Architecture::Gfx1030, &raw(&[0x7e185404, 0xbf810000])).unwrap();
    assert_eq!(
        n[0].instruction,
        Instruction::NativeRcpF32 {
            dst: 12,
            src: VectorSource::Scalar(4)
        }
    );
    assert_eq!(n[1].offset, 4);
    let n = decode(Architecture::Gfx1030, &raw(&[0x7e185504])).unwrap();
    assert_eq!(
        n[0].instruction,
        Instruction::NativeRcpF32 {
            dst: 12,
            src: VectorSource::Register(4)
        }
    );
    let n = decode(
        Architecture::Gfx1030,
        &raw(&[0x7e1854ff, 0x40000000, 0xbf810000]),
    )
    .unwrap();
    assert_eq!(n[0].byte_len, 8);
    assert_eq!(n[1].offset, 8);
    assert!(decode(Architecture::Gfx1030, &raw(&[0x7e1854ff])).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_masks_decode() {
    let raw = |w: &[u32]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let n = decode(
        Architecture::Gfx1030,
        &raw(&[0x7c020e80, 0x7c080cf2, 0xd5010008, 0x01a900f2, 0xbf810000]),
    )
    .unwrap();
    assert!(matches!(
        n[0].instruction,
        Instruction::VectorCompare {
            src0: VectorSource::Immediate(0),
            src1: 7,
            ..
        }
    ));
    assert!(matches!(
        n[1].instruction,
        Instruction::VectorCompare {
            src0: VectorSource::Immediate(0x3f800000),
            src1: 6,
            ..
        }
    ));
    assert_eq!(
        n[2].instruction,
        Instruction::NativeCndmaskImmediate {
            dst: 8,
            src0: 0x3f800000,
            src1: 0
        }
    );
    assert_eq!(n[3].offset, 16);
}

#[cfg(test)]
#[test]
fn phoenix_v62_mixed_f32_decode() {
    let raw = |w: &[u32]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let n = decode(
        Architecture::Gfx1030,
        &raw(&[0xd5040205, 0x000208f2, 0xbf810000]),
    )
    .unwrap();
    assert_eq!(
        n[0].instruction,
        Instruction::NativeBinaryF32Vop3 {
            op: VectorAluVop3Op::SubF32,
            dst: 5,
            src0: VectorSource::Immediate(0x3f800000),
            src1: VectorSource::Register(4),
            abs: 2,
            neg: 0
        }
    );
    assert_eq!(n[1].offset, 8);
    let n = decode(
        Architecture::Gfx1030,
        &raw(&[0xd5040007, 0x00002080, 0xbf810000]),
    )
    .unwrap();
    assert!(matches!(
        n[0].instruction,
        Instruction::NativeBinaryF32Vop3 {
            src0: VectorSource::Immediate(0),
            src1: VectorSource::Scalar(16),
            ..
        }
    ));
    assert!(decode(Architecture::Gfx1030, &raw(&[0xd5048007, 0x00002080])).is_err());
    assert!(decode(Architecture::Gfx1030, &raw(&[0xd5040007, 0x08002080])).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v63_mixed_bfi_literal() {
    let raw: Vec<u8> = [0xd54a0006u32, 0x0411e4ff, 0x7fffffff, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let d = decode(Architecture::Gfx1030, &raw).unwrap();
    assert!(matches!(
        d[0].instruction,
        Instruction::VectorIntegerMixedVop3 {
            op: VectorIntegerTernaryVop3Op::BfiB32,
            dst: 6,
            src0: VectorSource::Immediate(0x7fffffff),
            ..
        }
    ));
    assert_eq!(d[0].byte_len, 12);
    assert_eq!(d[1].offset, 12);
    assert!(decode(Architecture::Gfx1030, &raw[..8]).is_err());
}
