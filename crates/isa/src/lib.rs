//! Typed operands and instruction forms for the bounded gfx1030 compute and graphics subsets.

use std::fmt;

pub mod meta;

pub mod primitive;

mod rdna2;

pub mod semantics;

#[rustfmt::skip]
mod rdna2_meta;

#[rustfmt::skip]
mod semantics_gen;

pub use rdna2::{
    BUFFER_ATOMIC_ADD, BUFFER_ATOMIC_CMPSWAP, BUFFER_LOAD_DWORD, BUFFER_LOAD_DWORDX2,
    BUFFER_LOAD_DWORDX4, BUFFER_STORE_DWORD, BUFFER_STORE_DWORDX2, BUFFER_STORE_DWORDX4, EXP,
    FLAT_LOAD_DWORD, FLAT_LOAD_DWORDX4, FLAT_STORE_DWORD, FLAT_STORE_DWORDX4, GLOBAL_LOAD_DWORD,
    GLOBAL_LOAD_DWORDX4, GLOBAL_STORE_DWORD, GLOBAL_STORE_DWORDX4, IMAGE_SAMPLE_LZ, S_BRANCH,
    S_CBRANCH_EXECZ, S_CBRANCH_SCC0, S_CBRANCH_VCCZ, S_ENDPGM, S_MOV_B32, S_WAITCNT,
    S_WAITCNT_VSCNT, SCRATCH_LOAD_DWORD, SCRATCH_LOAD_DWORDX2, SCRATCH_LOAD_DWORDX3,
    SCRATCH_LOAD_DWORDX4, SCRATCH_LOAD_SBYTE, SCRATCH_LOAD_SSHORT, SCRATCH_LOAD_UBYTE,
    SCRATCH_LOAD_USHORT, SCRATCH_STORE_BYTE, SCRATCH_STORE_DWORD, SCRATCH_STORE_DWORDX2,
    SCRATCH_STORE_DWORDX3, SCRATCH_STORE_DWORDX4, SCRATCH_STORE_SHORT, V_ADD_F32, V_ADD_NC_U32,
    V_AND_B32, V_ASHRREV_I32, V_CMP_EQ_I32, V_CMP_EQ_U32, V_CMP_GE_I32, V_CMP_GE_U32, V_CMP_GT_I32,
    V_CMP_GT_U32, V_CMP_LE_I32, V_CMP_LE_U32, V_CMP_LT_I32, V_CMP_LT_U32, V_CMP_NE_I32,
    V_CMP_NE_U32, V_INTERP_P1_F32, V_INTERP_P2_F32, V_LSHLREV_B32, V_LSHRREV_B32, V_MOV_B32,
    V_MUL_F32, V_OR_B32, V_XOR_B32,
};

pub use semantics_gen::{
    DataShareOp, ImageSampleOp, ScalarAluOp, ScalarBitTestOp, ScalarCompareOp,
    ScalarImmediateCompareOp, ScalarImmediateOp, ScalarUnaryOp, SoppControlOp, VectorAluOp,
    VectorAluVop3Op, VectorBinaryVop3Op, VectorCarryVop3Op, VectorCndmaskVop3Op, VectorCompareOp,
    VectorCompareVop3Op, VectorCompareVop3PairOp, VectorF16TernaryVop3Op, VectorF16Vop3Op,
    VectorFloatAluVop3Op, VectorIntegerTernaryVop3Op, VectorLdexpF16Vop3Op, VectorPackF16Vop3Op,
    VectorPackedOp, VectorSwapOp, VectorTernaryVop3Op, VectorUnaryOp, VectorUnaryVop3Op,
};

impl VectorAluOp {
    /// Whether this encoding takes a per-lane VCC_LO bit.
    pub fn reads_vcc(self) -> bool {
        self.semantics().carry_in == semantics::CarryIn::Vcc
    }

    /// Whether this encoding replaces the Wave32 VCC_LO mask.
    pub fn writes_vcc(self) -> bool {
        self.semantics().vcc == semantics::MaskEffect::LaneMask
    }
}

/// SGPR index of `vcc_lo`, the Wave32 vector condition code.
pub const VCC_LO: u8 = 106;

/// Selects the instruction encoding independently of the container and execution ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Architecture {
    /// LLVM's gfx1030 target for AMD RDNA 2.
    Gfx1030,
}

/// A generated first-word opcode pattern and its base length, before literal extensions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Opcode {
    mask: u32,
    bits: u32,
    bytes: u8,
}

impl Opcode {
    /// Checks the format and opcode bits. The decoder must still validate operands.
    pub fn matches(self, word: u32) -> bool {
        word & self.mask == self.bits
    }

    /// Returns the base instruction size in bytes.
    pub fn byte_len(self) -> u8 {
        self.bytes
    }
}

/// A `DPP_CTRL [48:40]` value decoded into the operation it selects.
///
/// Table 91 of the AMD RDNA 2 ISA guide describes the quad, shift, rotate and
/// mirror controls. LLVM's public AMDGPU modifier syntax documentation and
/// gfx1030 assembler establish the row-share and row-xmask controls. Other
/// values are outside this decoder's supported subset, including the wave
/// controls at `130-13F` and earlier-target row broadcasts at `142-143`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dpp16Control {
    /// `DPP_QUAD_PERM`, `000-0FF`: lane `n` of a four-lane group reads the lane
    /// its two-bit selector names, so each entry is `0..=3`.
    QuadPerm([u8; 4]),
    /// `DPP_ROW_SL`, `101-10F`: the row shifts left by 1-15 lanes, so lane `n`
    /// reads lane `n + amount`.
    RowShiftLeft(u8),
    /// `DPP_ROW_SR`, `111-11F`: the row shifts right by 1-15 lanes, so lane `n`
    /// reads lane `n - amount`.
    RowShiftRight(u8),
    /// `DPP_ROW_RR`, `121-12F`: the row rotates right by 1-15 lanes, wrapping
    /// the source lane within the same 16-lane row.
    RowRotateRight(u8),
    /// `DPP_ROW_MIRROR`, `140`: lane `n` reads lane `15 - (n & 0xf)`.
    RowMirror,
    /// `DPP_ROW_HALF_MIRROR`, `141`: lane `n` reads lane `7 - (n & 7)`.
    RowHalfMirror,
    /// `row_share`, `150-15F`: every lane of the row reads the named lane
    /// (LLVM AMDGPU modifier syntax and gfx1030 assembler).
    RowShare(u8),
    /// `row_xmask`, `160-16F`: lane `n` reads lane `n ^ amount` within its row
    /// (LLVM AMDGPU modifier syntax and gfx1030 assembler).
    RowXMask(u8),
}

impl Dpp16Control {
    /// Decodes a 9-bit `DPP_CTRL` field, returning `None` for the values
    /// outside this supported gfx1030 subset: `100`, `110`, `120`, `130-13F`,
    /// `142-14F` and `170-1FF`.
    pub fn decode(control: u16) -> Option<Self> {
        match control {
            0x000..=0x0ff => Some(Self::QuadPerm([
                (control & 0x3) as u8,
                ((control >> 2) & 0x3) as u8,
                ((control >> 4) & 0x3) as u8,
                ((control >> 6) & 0x3) as u8,
            ])),
            0x101..=0x10f => Some(Self::RowShiftLeft((control & 0xf) as u8)),
            0x111..=0x11f => Some(Self::RowShiftRight((control - 0x110) as u8)),
            0x121..=0x12f => Some(Self::RowRotateRight((control - 0x120) as u8)),
            0x140 => Some(Self::RowMirror),
            0x141 => Some(Self::RowHalfMirror),
            0x150..=0x15f => Some(Self::RowShare((control - 0x150) as u8)),
            0x160..=0x16f => Some(Self::RowXMask((control - 0x160) as u8)),
            _ => None,
        }
    }
}

impl fmt::Display for Dpp16Control {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuadPerm(selectors) => write!(
                formatter,
                "quad_perm:[{},{},{},{}]",
                selectors[0], selectors[1], selectors[2], selectors[3]
            ),
            Self::RowShiftLeft(amount) => write!(formatter, "row_shl:{amount}"),
            Self::RowShiftRight(amount) => write!(formatter, "row_shr:{amount}"),
            Self::RowRotateRight(amount) => write!(formatter, "row_rrc:{amount}"),
            Self::RowMirror => formatter.write_str("row_mirror"),
            Self::RowHalfMirror => formatter.write_str("row_half_mirror"),
            Self::RowShare(amount) => write!(formatter, "row_share:{amount}"),
            Self::RowXMask(amount) => write!(formatter, "row_xmask:{amount}"),
        }
    }
}

/// The DPP form that selected the control dword, and the fields that form
/// carries. Field positions are AMD RDNA 2 ISA guide Tables 90 and 92, which
/// the pinned `rdna2.jsonl` records as the `VOP1_VOP_DPP16`, `VOP1_VOP_DPP8`,
/// `VOP2_VOP_DPP16` and `VOP2_VOP_DPP8` encodings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DppKind {
    /// Data parallel primitives over 16 lanes, guide 13.3.9.
    Dpp16 {
        /// `DPP_CTRL [48:40]`, checked against the supported controls.
        control: Dpp16Control,
        /// `FI [50]`: read VGPRs for inactive lanes instead of reading zero.
        fetch_inactive: bool,
        /// `BC [51]`: write a destination whose source lane is out of range.
        bound_control: bool,
        /// `ROW_MASK [63:60]`, one bit per 16-lane row of the destination.
        row_mask: u8,
        /// `BANK_MASK [59:56]`, one bit per four-lane bank of the destination.
        bank_mask: u8,
    },
    /// Data parallel primitives over groups of 8 lanes, guide 13.3.10.
    Dpp8 {
        /// `LANE_SEL0` to `LANE_SEL7`, each `0..=7` and indexed by destination
        /// lane within the eight-lane group.
        lane_select: [u8; 8],
        /// Selector 234 fetches inactive lanes; selector 233 reads zero for them.
        fetch_inactive: bool,
    },
}

/// A VGPR source read from a lane selected by its DPP control.
///
/// The instruction still reads `register`; `kind` says which lane supplies it
/// and which destination lanes are written back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DppSource {
    /// The VGPR every source lane reads, `SRC0 [39:32]` of the control dword.
    pub register: u8,
    /// The DPP form and its control fields.
    pub kind: DppKind,
}

impl DppSource {
    fn fmt_modifiers(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            DppKind::Dpp16 {
                control,
                fetch_inactive,
                bound_control,
                row_mask,
                bank_mask,
            } => {
                write!(
                    formatter,
                    " {control} row_mask:{row_mask:#x} bank_mask:{bank_mask:#x}"
                )?;
                if bound_control {
                    formatter.write_str(" bound_ctrl:1")?;
                }
                if fetch_inactive {
                    formatter.write_str(" fi:1")?;
                }
                Ok(())
            }
            DppKind::Dpp8 {
                lane_select,
                fetch_inactive,
            } => {
                write!(
                    formatter,
                    " dpp8:[{},{},{},{},{},{},{},{}]",
                    lane_select[0],
                    lane_select[1],
                    lane_select[2],
                    lane_select[3],
                    lane_select[4],
                    lane_select[5],
                    lane_select[6],
                    lane_select[7]
                )?;
                if fetch_inactive {
                    formatter.write_str(" fi:1")?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for DppSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "v{}", self.register)?;
        self.fmt_modifiers(formatter)
    }
}

/// A 32-bit source for an unmodified vector move.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorSource {
    /// VGPR index.
    Register(u8),
    /// Normal SGPR index (s0-s105) or `vcc_lo` (106), read as a wave-uniform value.
    Scalar(u8),
    /// Inline integer or literal word, represented by its bits.
    Immediate(u32),
    /// VGPR read through a DPP control dword that follows the instruction.
    Dpp(DppSource),
}

impl fmt::Display for VectorSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(register) => write!(formatter, "v{register}"),
            Self::Scalar(VCC_LO) => formatter.write_str("vcc_lo"),
            Self::Scalar(register) => write!(formatter, "s{register}"),
            Self::Immediate(value) => write!(formatter, "0x{value:x}"),
            Self::Dpp(source) => write!(formatter, "{source}"),
        }
    }
}

/// Condition operand of a VOP3 conditional select.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CndmaskCondition {
    /// Per-lane `vcc_lo` mask (SRC2 encoding 0 or selector 106).
    VccLo,
    /// Even SGPR pair holding a uniform 64-bit condition mask
    /// (nonzero selects src1 on every lane). EXEC (126) is the full mask.
    ScalarPair(u8),
}

/// A scalar 32-bit source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarSource {
    /// A normal SGPR index.
    Register(u8),
    /// Inline integer or literal word, represented by its bits.
    Immediate(u32),
}

impl fmt::Display for ScalarSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Register(register) => write!(formatter, "s{register}"),
            Self::Immediate(value) => match value as i32 {
                integer @ -16..=64 => write!(formatter, "{integer}"),
                _ => write!(formatter, "0x{value:x}"),
            },
        }
    }
}

/// Relation tested by a SOPC or VOPC compare; S0 (SSRC0 or SRC0) is on
/// the left.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareRelation {
    /// S0 < S1 (opcode offset 1).
    Less,
    /// S0 == S1 (offset 2).
    Equal,
    /// S0 <= S1 (offset 3).
    LessOrEqual,
    /// S0 > S1 (offset 4).
    Greater,
    /// S0 != S1 (offset 5).
    NotEqual,
    /// S0 >= S1 (offset 6).
    GreaterOrEqual,
    /// Never holds (VOPC F, offset 0).
    False,
    /// Always holds (VOPC T, offset 7; `V_CMP_TRU_F32`, offset 15).
    True,
    // ---- VOPC binary32 compares (#786): float-only relations (Table 61) ----
    // For float forms `Less`..`GreaterOrEqual` are false on unordered inputs;
    // `NotEqual` is the guide's LG, `S0 < S1 || S0 > S1`.
    /// Neither operand is a NaN (`V_CMP_O_F32`, offset 7).
    Ordered,
    /// Either operand is a NaN (`V_CMP_U_F32`, offset 8).
    Unordered,
    /// `!(S0 >= S1)` (offset 9).
    NotGreaterOrEqual,
    /// `!(S0 <> S1)` (offset 10).
    NotLessOrGreater,
    /// `!(S0 > S1)` (offset 11).
    NotGreater,
    /// `!(S0 <= S1)` (offset 12).
    NotLessOrEqual,
    /// `!(S0 == S1)`: true on unordered operands (offset 13).
    NotEqualOrUnordered,
    /// `!(S0 < S1)` (offset 14).
    NotLess,
}

/// Output targeted by a supported uncompressed four-component export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportTarget {
    /// Vertex clip position.
    Position0,
    /// Vertex parameter slot 0-7 in Xenora's bounded multi-varying contract.
    Parameter(u8),
    /// Pixel color attachment 0-3 in Xenora's bounded multi-render-target
    /// contract. VM is required; `done` distinguishes the final pixel export.
    RenderTarget { index: u8, done: bool },
    /// Pixel depth output in Xenora's bounded export contract. VM is required;
    /// the X source component carries the depth value.
    Depth { done: bool },
}

/// Phase of a pixel parameter interpolation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterpolationPhase {
    /// Initialize the destination with the base and I-coordinate terms.
    First,
    /// Add the J-coordinate term to the destination.
    Second,
}

/// VOP3P per-half source selection and clamp fields (guide 13.3.6 Table 86).
///
/// The low-result-half selectors live in bits 11-13 and select the low or high
/// 16-bit operand bits of SRC0, SRC1 and SRC2 respectively. The high-result-half
/// selectors live in bit 14 (SRC0), bit 60 (SRC1) and bit 59 (SRC2). A set bit
/// selects the high 16 bits. `clamp` is bit 15.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackedSelect {
    /// Low-half source selectors: bit 0 = SRC0, bit 1 = SRC1, bit 2 = SRC2.
    pub low: u8,
    /// High-half source selectors: bit 0 = SRC0, bit 1 = SRC1, bit 2 = SRC2.
    pub high: u8,
    /// Clamp the result: saturate integers, or clamp binary16 to [0.0, 1.0].
    pub clamp: bool,
}

impl PackedSelect {
    /// The default element-wise pairing: low result half reads low source bits,
    /// high result half reads high source bits, no clamp.
    pub const DEFAULT: Self = Self {
        low: 0,
        high: 0b111,
        clamp: false,
    };

    /// Whether `source` reads its high 16 bits for the low or high result half.
    pub const fn selects(self, source: usize, high_half: bool) -> bool {
        let mask = if high_half { self.high } else { self.low };
        mask & (1 << source) != 0
    }

    /// Whether this is the default element-wise pairing without clamp.
    pub const fn is_default(self) -> bool {
        self.low == 0 && self.high == 0b111 && !self.clamp
    }
}

/// Instruction forms accepted by the gfx1030 decoder.
/// Vector operations use VGPR indices and scalar operations use SGPR indices.
/// The buffer `resource` is the first SGPR of its four-word descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum Instruction {
    // PHOENIX_NATIVE_BATCH_V9: preserve instruction boundaries for no-ops.
    /// Scalar delay/no-op. No architectural register or memory writes.
    ScalarNop { cycles: u16 },
    /// Vector no-op, including VOP3 encodings carrying an unused literal.
    VectorNop,
    // PHOENIX_NATIVE_BATCH_V10: instruction-cache hint, not a register write.
    InstructionPrefetch { hint: u16 },
    /// Indexed buffer read into a VGPR, zero- or sign-extended for sub-dword widths.
    BufferLoad {
        data: u8,
        index: u8,
        resource: u8,
        width: BufferLoadWidth,
    },
    /// Indexed buffer write from a VGPR, preserving unwritten bytes of the lane word.
    BufferStore {
        data: u8,
        index: u8,
        resource: u8,
        width: BufferStoreWidth,
    },
    /// Typed-buffer formatted read in the tightly packed 32-bit synthetic subset.
    TypedBufferLoad {
        data: u8,
        index: u8,
        resource: u8,
        width: TypedBufferWidth,
        format: TypedBufferFormat,
    },
    /// Typed-buffer formatted write in the tightly packed 32-bit synthetic subset.
    TypedBufferStore {
        data: u8,
        index: u8,
        resource: u8,
        width: TypedBufferWidth,
        format: TypedBufferFormat,
    },
    /// Indexed wrapping unsigned buffer add. `data` is the addend and, when
    /// `returning`, also receives the previous memory value.
    BufferAtomicAdd {
        data: u8,
        index: u8,
        resource: u8,
        returning: bool,
    },
    /// Indexed buffer compare-and-swap. `data` is the replacement and
    /// `data + 1` the comparand; when `returning`, `data` receives the old value.
    BufferAtomicCmpSwap {
        data: u8,
        index: u8,
        resource: u8,
        returning: bool,
    },
    /// Flat 32-bit read through the per-lane 64-bit address pair `addr`.
    FlatLoadDword { data: u8, addr: u8 },
    /// Flat 128-bit read of four consecutive dwords into consecutive VGPRs.
    FlatLoadDwordx4 { data: u8, addr: u8 },
    /// Flat 32-bit write through the per-lane 64-bit address pair `addr`.
    FlatStoreDword { data: u8, addr: u8 },
    /// Flat 128-bit write of four consecutive dwords from consecutive VGPRs.
    FlatStoreDwordx4 { data: u8, addr: u8 },
    /// Scratch unsigned 8-bit read, zero-extended into `data`.
    ScratchLoadUbyte { data: u8, addr: u8, imm: i16 },
    /// Scratch signed 8-bit read, sign-extended into `data`.
    ScratchLoadSbyte { data: u8, addr: u8, imm: i16 },
    /// Scratch unsigned 16-bit read, zero-extended into `data`.
    ScratchLoadUshort { data: u8, addr: u8, imm: i16 },
    /// Scratch signed 16-bit read, sign-extended into `data`.
    ScratchLoadSshort { data: u8, addr: u8, imm: i16 },
    /// Scratch 32-bit read at the per-lane 32-bit private-memory offset `addr`.
    ScratchLoadDword { data: u8, addr: u8, imm: i16 },
    /// Scratch 64-bit read of two consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx2 { data: u8, addr: u8, imm: i16 },
    /// Scratch 96-bit read of three consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx3 { data: u8, addr: u8, imm: i16 },
    /// Scratch 128-bit read of four consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx4 { data: u8, addr: u8, imm: i16 },
    /// Scratch 8-bit write of the low byte of `data`.
    ScratchStoreByte { data: u8, addr: u8, imm: i16 },
    /// Scratch 16-bit write of the low halfword of `data`.
    ScratchStoreShort { data: u8, addr: u8, imm: i16 },
    /// Scratch 32-bit write at the per-lane 32-bit private-memory offset `addr`.
    ScratchStoreDword { data: u8, addr: u8, imm: i16 },
    /// Scratch 64-bit write of two consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx2 { data: u8, addr: u8, imm: i16 },
    /// Scratch 96-bit write of three consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx3 { data: u8, addr: u8, imm: i16 },
    /// Scratch 128-bit write of four consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx4 { data: u8, addr: u8, imm: i16 },
    /// Global 32-bit read through the per-lane 64-bit address pair `addr`.
    GlobalLoadDword { data: u8, addr: u8 },
    /// Global 128-bit read of four consecutive dwords into consecutive VGPRs.
    GlobalLoadDwordx4 { data: u8, addr: u8 },
    /// Global 32-bit write through the per-lane 64-bit address pair `addr`.
    GlobalStoreDword { data: u8, addr: u8 },
    /// Global 128-bit write of four consecutive dwords from consecutive VGPRs.
    GlobalStoreDwordx4 { data: u8, addr: u8 },
    /// `s_waitcnt vmcnt(0)`.
    WaitLoad,
    /// SMEM `s_buffer_load_dword`, `_x2` and `_x4`: `dwords` consecutive words
    /// into SGPRs from `dst`, at a byte offset from a buffer descriptor.
    ScalarBufferLoad {
        dst: u8,
        resource: u8,
        /// Unsigned 20-bit immediate byte offset.
        offset: u32,
        /// SGPR holding a further unsigned byte offset; `None` encodes `null`.
        soffset: Option<u8>,
        dwords: u8,
    },
    /// `s_waitcnt lgkmcnt(0)`.
    WaitScalarLoad,
    /// `s_waitcnt_vscnt null, 0`.
    WaitStore,
    /// VOP1 unmodified 32-bit vector move.
    MoveB32 { dst: u8, src: VectorSource },
    /// VOP1 unary integer operation with a single VGPR result.
    VectorUnary {
        op: VectorUnaryOp,
        dst: u8,
        src: VectorSource,
    },
    /// VOP1 register swap. Both operands are inputs and outputs.
    VectorSwap { op: VectorSwapOp, dst: u8, src: u8 },
    /// VOP3 encoding of a registry VOP1 unary operation (operand rule
    /// `vop3_unary_vgpr`): one VGPR source, unused SRC1/SRC2 inline zero and
    /// no input or output modifiers.
    VectorUnaryVop3 {
        op: VectorUnaryVop3Op,
        dst: u8,
        src: u8,
    },
    /// Native VOP3 three-input integer operation: three VGPR sources and no
    /// input or output modifiers.
    // PHOENIX_FIRST_LIGHT_V11: explicit mixed-class integer operands.
    VectorIntegerMixedVop3 {
        op: VectorIntegerTernaryVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        src2: VectorSource,
    },
    VectorIntegerTernaryVop3 {
        op: VectorIntegerTernaryVop3Op,
        dst: u8,
        src0: u8,
        src1: u8,
        src2: u8,
    },
    /// VOP3 encoding of a registry VOP2 integer operation (operand rule
    /// `vop3_vgpr2`): two VGPR sources and no input or output modifiers.
    VectorAluVop3 {
        op: VectorAluVop3Op,
        dst: u8,
        src0: u8,
        src1: u8,
    },
    /// VOP3 standalone two-VGPR integer binary operation (operand rule
    /// `vop3_int2_vgpr`): two VGPR sources, unused SRC2 zero and no modifiers.
    // PHOENIX_FIRST_LIGHT_V12: typed operands, raw SMEM pointer and VINTRP selector.
    VectorBinaryMixedVop3 { op: VectorBinaryVop3Op, dst: u8, src0: VectorSource, src1: VectorSource },
    ScalarPointerLoad { dst: u8, base: u8, offset: u32, dwords: u8 },
    InterpolateMove { dst: u8, parameter: u8, attribute: u8, component: u8 },
    // PHOENIX_FIRST_LIGHT_V14: preserve native operands instead of collapsing
    // them into incompatible fixture instructions.
    // PHOENIX_FIRST_LIGHT_V15: distinguish offset, NSA and arithmetic semantics.
    NativeScalarAddF32 { dst: u8, src0: u8, src1: u8 },
    NativeCndmaskImmediate { dst: u8, src0: u32, src1: u32 },
    NativeReadLane { dst: u8, src: u8, lane: u8 },
    NativeCmpxEqU32 { src: u8 },
    // PHOENIX_V55_OPERANDS: preserve the second operand, NSA coordinates and scalar offset.
    NativeCmpxEqU32Mixed { src0: VectorSource, src1: u8 },
    // V77-D: VOP1 v_cmpx_*_f32 (opcodes 16-30 in bits 25-17): float
    // compare writing EXEC, src1 a raw VGPR number.
    NativeCmpxF32 { op: VectorCompareOp, src0: VectorSource, src1: u8 },
    NativeImageSample2d { dst: u8, coords: [u8;2], resource: u8, sampler: u8, dmask: u8 },
    /// MIMG implicit-LOD sample, DIM_2D_ARRAY with NSA2 addressing:
    /// three VGPR coordinates (u, v, array slice).
    NativeImageSample2dArray { dst: u8, coords: [u8;3], resource: u8, sampler: u8, dmask: u8 },
    NativeScalarPointerLoadReg { dst: u8, base: u8, offset: u32, soffset: u8, dwords: u8 },
    NativeNullMove,
    NativeFmacF32 { dst: u8, src0: VectorSource, src1: VectorSource, abs: u8, neg: u8, omod: u8, clamp: bool },
    // PHOENIX_V50_SHADER_RESOURCE_RECOVERY: VOP3 FP32 FMA, distinct addend.
    NativeFmaF32 { dst: u8, sources: [VectorSource;3], abs: u8, neg: u8, omod: u8, clamp: bool },
    // PHOENIX_V62_MIXED_F32
    NativeBinaryF32Vop3 { op: VectorAluVop3Op, dst: u8, src0: VectorSource, src1: VectorSource, abs: u8, neg: u8, omod: u8, clamp: bool },
    // PHOENIX_V51_MASK_RESOURCE
    NativeMaskPair { dst: u8, src: u8, wqm: bool },
    // PHOENIX_V53_EXEC_RESTORE
    NativeMaskLogic { dst:u8, src0:u8, src1:u8, op:u8 },
    NativeFloatTripleMixed { dst: u8, sources: [VectorSource;3], mode: u8, abs: u8, neg: u8 },
    NativeFloatTriple { dst: u8, sources: [u8;3], mode: u8 },
    NativeExpF32 { dst: u8, src: VectorSource },
    NativeBufferLoad4Offset { dst: u8, address: u8, resource: u8 },
    NativeImageStore { data: u8, coords: [u8;3], array: bool, resource: u8, dmask: u8 },
    NativeWaitCounts { vm: u8, exp: u8, lgkm: u8 },
    NativeSampleArrayL { dst: u8, coord: u8, resource: u8, sampler: u8, dmask: u8 },
    NativeGather4Lz { dst: u8, coord: u8, resource: u8, sampler: u8, dmask: u8 },
    NativeBufferLoad3 { dst: u8, address: u8, resource: u8 },
    NativeCompressedExport { target: u8, sources: [u8;2], done: bool, valid_mask: bool },
    NativeLogF32 { dst: u8, src: VectorSource },
    NativeRcpF32 { dst: u8, src: VectorSource }, // PHOENIX_V59_RCP
    // PHOENIX_V70_SQRT: GFX10 VOP1 opcode 51 (bits 9-16), v_sqrt_f32
    // (LLVM V_SQRT_F32 = 0x33). Mirrors the NativeRcpF32 contract.
    NativeSqrtF32 { dst: u8, src: VectorSource },
    // V77-D: GFX10 VOP1 v_cos_f32 (opcode 54) / v_sin_f32 (opcode 53).
    // Mirrors the NativeRcpF32 contract (argument in radians).
    NativeCosF32 { dst: u8, src: VectorSource },
    NativeSinF32 { dst: u8, src: VectorSource },
    // PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2, v_readfirstlane_b32.
    // Destination SGPR receives the source value of lane 0 of the wave.
    NativeReadFirstLane { dst: u8, src: VectorSource },
    // PHOENIX_V70_CMP_MIXED: VOP3A compare with scalar/vector mixed sources
    // writing a mask pair to sdst (the guest cmp_e64 form the VGPR-only
    // VectorCompareVop3 path rejects). abs/neg are the packed per-source
    // modifier bits (bit0 = SRC0, bit1 = SRC1).
    NativeCmpVop3Mixed { op: VectorCompareVop3Op, sdst: u8, src0: VectorSource, src1: VectorSource, abs: u8, neg: u8 },
    VectorBinaryVop3 {
        op: VectorBinaryVop3Op,
        dst: u8,
        src0: u8,
        src1: u8,
    },
    /// VOP3A conditional select with an explicit condition in SRC2:
    /// either the vcc_lo lane mask or an even SGPR pair holding a
    /// uniform 64-bit condition mask. Sources use the full VOP3
    /// selector space (VGPR, normal SGPR, and float inline constants);
    /// all modifiers are clear.
    VectorCndmaskVop3 {
        op: VectorCndmaskVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        cond: CndmaskCondition,
    },
    /// VOP3_SDST carry arithmetic with vcc_lo as both the explicit carry-out
    /// destination and the SRC2 carry-in mask. Numeric sources are VGPRs.
    VectorCarryVop3 {
        op: VectorCarryVop3Op,
        dst: u8,
        sdst: u8,
        src0: u8,
        src1: u8,
    },
    /// VOP3 encoding of a binary32 ALU operation with per-source ABS/NEG
    /// modifiers. Sources use the narrowed float domain: VGPR, s0-s105,
    /// `vcc_lo` or one literal word.
    VectorFloatAluVop3 {
        op: VectorFloatAluVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        abs: u8,
        neg: u8,
        // PHOENIX_V71_OMOD: output modifiers (see NativeBinaryF32Vop3).
        omod: u8,
        clamp: bool,
    },
    /// VOP3 binary16 arithmetic with the default modifier fields
    /// (`V_ADD_F16`, `V_SUB_F16`, `V_SUBREV_F16`, `V_MUL_F16` in their `_e64`
    /// encodings).
    VectorF16AluVop3 {
        op: VectorF16Vop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
    },
    /// VOP3 binary16 multiply by a power-of-two exponent.
    VectorLdexpF16Vop3 {
        op: VectorLdexpF16Vop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
    },
    /// VOP3 bitwise pack of two binary16 low halves into one dword.
    VectorPackF16Vop3 {
        op: VectorPackF16Vop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
    },
    /// VOP3 three-input binary16 fused multiply-add with default modifiers.
    VectorF16TernaryVop3 {
        op: VectorF16TernaryVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        src2: VectorSource,
    },
    /// VOP3 three-input binary32 operation with per-source ABS/NEG modifiers.
    VectorTernaryVop3 {
        op: VectorTernaryVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        src2: VectorSource,
        abs: u8,
        neg: u8,
    },
    /// VOP3P packed 16-bit operation with two VGPR sources: `V_PK_ADD_*`,
    /// `V_PK_SUB_*`, `V_PK_MUL_LO_U16`, `V_PK_MIN_*`, `V_PK_MAX_*` and the
    /// three reversed shifts. Every modifier field is at its default and the
    /// unused SRC2 field selects inline integer zero (guide 13.3.6).
    VectorPackedVop3 {
        op: VectorPackedOp,
        dst: u8,
        src0: u8,
        src1: u8,
        select: PackedSelect,
    },
    /// VOP3P packed 16-bit multiply-add with three VGPR sources
    /// (`V_PK_MAD_I16`, `V_PK_MAD_U16`): per half `S0 * S1 + S2`.
    VectorPackedMadVop3 {
        op: VectorPackedOp,
        dst: u8,
        src0: u8,
        src1: u8,
        src2: u8,
        select: PackedSelect,
    },
    /// VOP3P integer dot product with three VGPR sources
    /// (`V_DOT2_*`, `V_DOT4_*`, `V_DOT8_*`): the lanes of S0 and S1 are
    /// multiplied pairwise, summed and added to the 32-bit accumulator S2
    /// (guide 12.10, printed pages 164-165).
    VectorPackedDotVop3 {
        op: VectorPackedOp,
        dst: u8,
        src0: u8,
        src1: u8,
        src2: u8,
    },
    /// VOP3P packed binary16 form with two VGPR sources (`V_PK_ADD_F16`,
    /// `V_PK_MUL_F16`, `V_PK_MIN_F16`, `V_PK_MAX_F16`). `low_neg` and
    /// `high_neg` carry the per-source NEG and NEG_HI bits for the low and high
    /// result halves (guide 12.10 and 13.3.6).
    VectorPackedFloatVop3 {
        op: VectorPackedOp,
        dst: u8,
        src0: u8,
        src1: u8,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    /// VOP3P packed binary16 fused multiply-add (`V_PK_FMA_F16`) with three
    /// VGPR sources and the same per-half NEG transport.
    VectorPackedFloatTernaryVop3 {
        op: VectorPackedOp,
        dst: u8,
        src0: u8,
        src1: u8,
        src2: u8,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    /// SOP1 32-bit unary integer operation. The move also allows an explicit
    /// VCC or EXEC half destination. Some unary operations write SCC.
    ScalarUnary {
        op: ScalarUnaryOp,
        dst: u8,
        src: ScalarSource,
    },
    /// SOP2 32-bit integer operation writing a normal SGPR (s0-s105) and, for
    /// most operations, SCC; `s_cselect_b32` also reads SCC.
    ScalarAlu {
        op: ScalarAluOp,
        dst: u8,
        src0: ScalarSource,
        src1: ScalarSource,
    },
    /// SOP2 64-bit conditional select: even SGPR pair destination receives
    /// src0 pair when SCC is set, else src1 pair. Sources are even SGPR
    /// pairs (Register even, including EXEC 126) or one-dword immediates
    /// (high half zero); literal 64-bit sources are not modeled.
    ScalarCselectB64 {
        dst: u8,
        src0: ScalarSource,
        src1: ScalarSource,
    },
    /// SOPC integer compare writing only SCC (32-bit general scalar sources, or 64-bit SGPR pairs).
    ScalarCompare {
        op: ScalarCompareOp,
        src0: ScalarSource,
        src1: ScalarSource,
    },
    /// SOPC bit test writing only SCC (s0-s105 or even SGPR pair for 64-bit `src0`, s0-s105 `src1`).
    ScalarBitTest {
        op: ScalarBitTestOp,
        src0: u8,
        src1: u8,
    },
    /// SOPK 32-bit integer operation on SDST (s0-s105, never s0-s7) and the
    /// 16-bit immediate `simm16`; `s_addk_i32` also writes SCC and
    /// `s_cmovk_i32` reads it.
    ScalarImmediate {
        op: ScalarImmediateOp,
        dst: u8,
        simm16: u16,
    },
    /// SOPK 32-bit integer compare of `src` (s0-s105) with the 16-bit
    /// immediate, writing only SCC.
    ScalarImmediateCompare {
        op: ScalarImmediateCompareOp,
        src: u8,
        simm16: u16,
    },
    /// VOPC integer compare writing a Wave32 mask to `vcc_lo`.
    /// For 64-bit forms register operands name pair bases and the immediate
    /// contains the low word of a sign-extended inline integer.
    VectorCompare {
        op: VectorCompareOp,
        src0: VectorSource,
        src1: u8,
    },
    /// VOP3A 32-bit compare writing a Wave32 mask to s0-s105 or `vcc_lo`.
    /// Both sources are VGPR indices. `abs` and `neg` carry the input modifier
    /// bits for SRC0 and SRC1 in bits 0 and 1 respectively; integer encodings
    /// require both masks to be zero.
    VectorCompareVop3 {
        op: VectorCompareVop3Op,
        sdst: u8,
        src0: u8,
        src1: u8,
        abs: u8,
        neg: u8,
    },
    /// VOP3A 64-bit integer compare writing a Wave32 mask to s0-s105 or
    /// `vcc_lo`. Both sources are VGPR pair bases; neither may be v255.
    VectorCompareVop3Pair {
        op: VectorCompareVop3PairOp,
        sdst: u8,
        src0: u8,
        src1: u8,
    },
    /// VOP2 32-bit per-lane integer operation from the semantic registry.
    /// `src0` is a VGPR, `s0-s105`, `vcc_lo`, an inline integer or a literal;
    /// `src1` is a VGPR. Inactive lanes keep `dst`.
    VectorAlu {
        op: VectorAluOp,
        dst: u8,
        src0: VectorSource,
        src1: u8,
    },
    /// DS indexed dword write. `offset` is the combined 16-bit byte offset.
    DataShareWrite { addr: u8, data0: u8, offset: u16 },
    /// Gather a word within the wave using a 16-bit swizzle control.
    DataShareSwizzle { dst: u8, data: u8, pattern: u16 },
    /// DS scatter or gather within the Wave32 wave, with a byte selector.
    DataSharePermute {
        dst: u8,
        addr: u8,
        data0: u8,
        offset: u16,
        scatter: bool,
    },
    /// DS dword write addressed by the lane ID and low 16 bits of M0.
    DataShareWriteAddTid { data0: u8, offset: u16 },
    /// DS dword read addressed by the lane ID and low 16 bits of M0.
    DataShareReadAddTid { dst: u8, offset: u16 },
    /// DS indexed narrow write. `offset` is the combined 16-bit byte offset.
    DataShareWriteNarrow {
        addr: u8,
        data0: u8,
        offset: u16,
        width: DataShareWriteWidth,
    },
    /// Store a byte or halfword starting at DATA0 bit 16.
    DataShareWriteD16High {
        addr: u8,
        data0: u8,
        offset: u16,
        width: DataShareWriteWidth,
    },
    /// Store a contiguous run of LDS dwords from consecutive VGPRs.
    DataShareWriteWide {
        addr: u8,
        data0: u8,
        offset: u16,
        width: DataShareWideWidth,
    },
    /// DS indexed pair of dword writes at two separately scaled offsets.
    DataShareWrite2 {
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// Store two separately addressed LDS qwords from two consecutive VGPR pairs.
    DataShareWrite2Wide {
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// DS indexed dword read. `offset` is the combined 16-bit byte offset.
    DataShareRead { dst: u8, addr: u8, offset: u16 },
    /// DS indexed narrow read. `offset` is the combined 16-bit byte offset.
    /// The loaded value is zero- or sign-extended to 32 bits per `width`.
    DataShareReadNarrow {
        dst: u8,
        addr: u8,
        offset: u16,
        width: DataShareReadWidth,
    },
    /// Load into one half of VDST and preserve the other half.
    DataShareReadD16 {
        dst: u8,
        addr: u8,
        offset: u16,
        width: DataShareD16ReadWidth,
        high: bool,
    },
    /// Load contiguous LDS dwords into consecutive VGPRs.
    DataShareReadWide {
        dst: u8,
        addr: u8,
        offset: u16,
        width: DataShareWideWidth,
    },
    /// DS indexed pair of dword reads into `dst` and `dst + 1`.
    DataShareRead2 {
        dst: u8,
        addr: u8,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// Read two separately addressed LDS qwords into four consecutive VGPRs.
    DataShareRead2Wide {
        dst: u8,
        addr: u8,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// DS indexed wrapping unsigned dword add without a return value.
    DataShareAtomicAdd { addr: u8, data0: u8, offset: u16 },
    /// DS indexed wrapping unsigned dword add returning the previous memory value.
    DataShareAtomicAddReturn {
        dst: u8,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed binary32 add, optionally returning the original memory bits.
    DataShareAtomicAddF32 {
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed dword AND, OR or XOR, optionally returning the prior word.
    DataShareAtomicBitwise {
        op: DataShareBitwiseOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed dword minimum or maximum, optionally returning the prior word.
    DataShareAtomicMinMax {
        op: DataShareMinMaxOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed dword subtract, reverse subtract, bounded increment or decrement.
    DataShareAtomicArithmetic {
        op: DataShareArithmeticOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed dword masked OR, compare-store or exchange.
    DataShareAtomicExchange {
        op: DataShareExchangeOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        data1: Option<u8>,
        offset: u16,
    },
    /// Exchange two independently addressed LDS words and return their prior values.
    DataShareAtomicExchange2 {
        dst: u8,
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// Synchronize the waves of the synthetic threadgroup.
    Barrier,
    /// SOPP jump to a stream byte offset when SCC is clear.
    BranchSccZero { target: usize },
    BranchSccNonzero { target: usize },
    /// SOPP jump when the Wave32 execution mask is empty.
    BranchExecZero { target: usize },
    /// SOPP jump when the Wave32 execution mask is nonempty.
    BranchExecNonzero { target: usize },
    /// SOPP jump when the Wave32 vector condition mask is empty.
    BranchVccZero { target: usize },
    /// PHOENIX_V70_CMP_MIXED: `s_cbranch_vccnz` (SOPP opcode 7).
    BranchVccNonzero { target: usize },
    /// SOPP unconditional jump to a stream byte offset.
    Branch { target: usize },
    /// Full, uncompressed four-component graphics export.
    Export {
        target: ExportTarget,
        sources: [u8; 4],
    },
    /// Parameter interpolation with a source barycentric coordinate and an attribute component.
    Interpolate {
        phase: InterpolationPhase,
        dst: u8,
        coordinate: u8,
        attribute: u8,
        component: u8,
    },
    /// MIMG image_load 2D RGBA8 typed texel read at the resource base level.
    ImageLoad {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Two contiguous integer coordinate VGPRs [coord..coord+1] containing (x, y).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// Data mask selecting R, G, B and A components as in image_sample_lz.
        dmask: u8,
        /// PHOENIX_V70_DIM5_ARRAY: third coordinate VGPR (array index) for
        /// DIM=5 (SQ_RSRC_IMG_2D_ARRAY) loads; `None` for plain 2D.
        array_coord: Option<u8>,
        /// PHOENIX_V70_DIM5_ARRAY: TFE bit set; one fail-flag VGPR follows
        /// the data destinations at dst+popcount(dmask) (AMD ISA: written
        /// on fetch NACK; executors model it as out-of-bounds ? 1 : 0).
        tfe: bool,
    },
    /// MIMG image_load_mip 2D RGBA8 typed texel read at an explicit integer mip.
    ImageLoadMip {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Three contiguous integer coordinate VGPRs [coord..coord+2] containing (x, y, mip).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// Data mask selecting R, G, B and A components as in image_sample_lz.
        dmask: u8,
    },
    /// MIMG image_store 2D RGBA8 typed texel write at the resource base level.
    ImageStore {
        /// First source VGPR of the DMASK-selected components.
        data: u8,
        /// Two contiguous integer coordinate VGPRs [coord..coord+1] containing (x, y).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// Data mask selecting R, G, B and A components.
        dmask: u8,
    },
    /// MIMG image_store_mip 2D RGBA8 typed texel write at an explicit integer mip.
    ImageStoreMip {
        /// First source VGPR of the DMASK-selected components.
        data: u8,
        /// Three contiguous integer coordinate VGPRs [coord..coord+2] containing (x, y, mip).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// Data mask selecting R, G, B and A components.
        dmask: u8,
    },
    /// MIMG image_get_resinfo 2D resource dimension query at an integer mip.
    ImageGetResInfo {
        /// First destination VGPR of four integer results: width, height, depth and mip count.
        dst: u8,
        /// Integer mip-level VGPR.
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// Data mask; the bounded form accepts only 0xf.
        dmask: u8,
    },
    /// MIMG image_sample_lz 2D RGBA8 texture sample with level of detail zero.
    ImageSampleLz {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Two contiguous coordinate VGPRs [coord..coord+1] containing (u, v).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// First SGPR of the four-word sampler descriptor s[sampler..sampler+3].
        sampler: u8,
        /// Data mask (guide Table 41, printed page 69): bit 0 = red, bit 1 =
        /// green, bit 2 = blue, bit 3 = alpha. The selected components are
        /// written to consecutive VGPRs starting at `dst`.
        dmask: u8,
    },
    /// MIMG image_sample_l 2D RGBA8 texture sample with an explicit level of
    /// detail read from the address tuple.
    ImageSampleL {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Three contiguous coordinate VGPRs [coord..coord+2] containing
        /// (u, v, lod).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// First SGPR of the four-word sampler descriptor s[sampler..sampler+3].
        sampler: u8,
        /// Data mask as for [`Self::ImageSampleLz`].
        dmask: u8,
    },
    /// MIMG image_sample_b 2D RGBA8 texture sample with an LOD bias read from
    /// the address tuple.
    ImageSampleB {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Three contiguous address VGPRs [coord..coord+2] containing
        /// (bias, u, v) in the bounded non-NSA form.
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// First SGPR of the four-word sampler descriptor s[sampler..sampler+3].
        sampler: u8,
        /// Data mask as for [`Self::ImageSampleLz`].
        dmask: u8,
    },
    /// MIMG image_sample_d 2D RGBA8 texture sample with explicit derivatives
    /// read from the address tuple.
    ImageSampleD {
        /// First destination VGPR of the DMASK-selected components.
        dst: u8,
        /// Six contiguous address VGPRs [coord..coord+5] containing
        /// (dudx, dvdx, dudy, dvdy, u, v) in the bounded non-NSA form.
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// First SGPR of the four-word sampler descriptor s[sampler..sampler+3].
        sampler: u8,
        /// Data mask as for [`Self::ImageSampleLz`].
        dmask: u8,
    },
    /// MIMG image_gather4 2D RGBA8 single-component 2x2 gather.
    ImageGather4 {
        /// First destination VGPR of the four gather results.
        dst: u8,
        /// Two contiguous coordinate VGPRs [coord..coord+1] containing (u, v).
        coord: u8,
        /// First SGPR of the eight-word resource descriptor s[resource..resource+7].
        resource: u8,
        /// First SGPR of the four-word sampler descriptor s[sampler..sampler+3].
        sampler: u8,
        /// Exactly one R/G/B/A bit selecting the gathered component.
        dmask: u8,
    },
    /// Terminates the wave and waits for outstanding memory operations.
    EndProgram,
}

/// Formats an SGPR destination with LLVM's names for special registers.
struct ScalarDestination(u8);

impl fmt::Display for ScalarDestination {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            106 => formatter.write_str("vcc_lo"),
            107 => formatter.write_str("vcc_hi"),
            124 => formatter.write_str("m0"),
            126 => formatter.write_str("exec_lo"),
            127 => formatter.write_str("exec_hi"),
            register => write!(formatter, "s{register}"),
        }
    }
}

/// Appends the LLVM-style VOP3P modifiers in their canonical order:
/// `op_sel:[...] op_sel_hi:[...] neg_lo:[...] neg_hi:[...] clamp`.
fn write_packed_modifiers(
    formatter: &mut fmt::Formatter<'_>,
    select: PackedSelect,
    low_neg: u8,
    high_neg: u8,
    sources: usize,
) -> fmt::Result {
    let mask = (1u8 << sources) - 1;
    let list = |mask: u8| {
        let mut text = String::new();
        for source in 0..sources {
            if source > 0 {
                text.push(',');
            }
            text.push(if mask & (1 << source) != 0 { '1' } else { '0' });
        }
        text
    };
    if select.low != 0 {
        write!(formatter, " op_sel:[{}]", list(select.low))?;
    }
    if select.high & mask != mask {
        write!(formatter, " op_sel_hi:[{}]", list(select.high))?;
    }
    if low_neg != 0 {
        write!(formatter, " neg_lo:[{}]", list(low_neg))?;
    }
    if high_neg != 0 {
        write!(formatter, " neg_hi:[{}]", list(high_neg))?;
    }
    if select.clamp {
        formatter.write_str(" clamp")?;
    }
    Ok(())
}

impl Instruction {
    /// Returns the mnemonic for the exact encoding family represented.
    pub fn mnemonic(self) -> &'static str {
        match self {
            Self::BufferLoad { width, .. } => match width {
                BufferLoadWidth::U8 => "buffer_load_ubyte",
                BufferLoadWidth::S8 => "buffer_load_sbyte",
                BufferLoadWidth::U16 => "buffer_load_ushort",
                BufferLoadWidth::S16 => "buffer_load_sshort",
                BufferLoadWidth::Dword => "buffer_load_dword",
                BufferLoadWidth::Dwordx2 => "buffer_load_dwordx2",
                BufferLoadWidth::Dwordx4 => "buffer_load_dwordx4",
            },
            Self::BufferStore { width, .. } => match width {
                BufferStoreWidth::Byte => "buffer_store_byte",
                BufferStoreWidth::Short => "buffer_store_short",
                BufferStoreWidth::Dword => "buffer_store_dword",
                BufferStoreWidth::Dwordx2 => "buffer_store_dwordx2",
                BufferStoreWidth::Dwordx4 => "buffer_store_dwordx4",
            },
            Self::TypedBufferLoad { width, .. } => match width {
                TypedBufferWidth::X => "tbuffer_load_format_x",
                TypedBufferWidth::XY => "tbuffer_load_format_xy",
                TypedBufferWidth::XYZW => "tbuffer_load_format_xyzw",
            },
            Self::TypedBufferStore { width, .. } => match width {
                TypedBufferWidth::X => "tbuffer_store_format_x",
                TypedBufferWidth::XY => "tbuffer_store_format_xy",
                TypedBufferWidth::XYZW => "tbuffer_store_format_xyzw",
            },
            Self::BufferAtomicAdd { .. } => "buffer_atomic_add",
            Self::BufferAtomicCmpSwap { .. } => "buffer_atomic_cmpswap",
            Self::FlatLoadDword { .. } => "flat_load_dword",
            Self::FlatLoadDwordx4 { .. } => "flat_load_dwordx4",
            Self::FlatStoreDword { .. } => "flat_store_dword",
            Self::FlatStoreDwordx4 { .. } => "flat_store_dwordx4",
            Self::ScratchLoadUbyte { .. } => "scratch_load_ubyte",
            Self::ScratchLoadSbyte { .. } => "scratch_load_sbyte",
            Self::ScratchLoadUshort { .. } => "scratch_load_ushort",
            Self::ScratchLoadSshort { .. } => "scratch_load_sshort",
            Self::ScratchLoadDword { .. } => "scratch_load_dword",
            Self::ScratchLoadDwordx2 { .. } => "scratch_load_dwordx2",
            Self::ScratchLoadDwordx3 { .. } => "scratch_load_dwordx3",
            Self::ScratchLoadDwordx4 { .. } => "scratch_load_dwordx4",
            Self::ScratchStoreByte { .. } => "scratch_store_byte",
            Self::ScratchStoreShort { .. } => "scratch_store_short",
            Self::ScratchStoreDword { .. } => "scratch_store_dword",
            Self::ScratchStoreDwordx2 { .. } => "scratch_store_dwordx2",
            Self::ScratchStoreDwordx3 { .. } => "scratch_store_dwordx3",
            Self::ScratchStoreDwordx4 { .. } => "scratch_store_dwordx4",
            Self::GlobalLoadDword { .. } => "global_load_dword",
            Self::GlobalLoadDwordx4 { .. } => "global_load_dwordx4",
            Self::GlobalStoreDword { .. } => "global_store_dword",
            Self::GlobalStoreDwordx4 { .. } => "global_store_dwordx4",
            Self::WaitLoad | Self::WaitScalarLoad => "s_waitcnt",
            Self::ScalarBufferLoad { dwords: 1, .. } => "s_buffer_load_dword",
            Self::ScalarBufferLoad { dwords: 2, .. } => "s_buffer_load_dwordx2",
            Self::ScalarBufferLoad { dwords: 8, .. } => "s_buffer_load_dwordx8",
            Self::ScalarBufferLoad { dwords: 16, .. } => "s_buffer_load_dwordx16",
            Self::ScalarBufferLoad { .. } => "s_buffer_load_dwordx4",
            Self::WaitStore => "s_waitcnt_vscnt",
            Self::MoveB32 { .. } => "v_mov_b32_e32",
            Self::VectorUnary { op, .. } => op.assembly_name(),
            Self::VectorSwap { op, .. } => op.assembly_name(),
            Self::VectorUnaryVop3 { op, .. } => op.assembly_name(),
            Self::VectorIntegerTernaryVop3 { op, .. } | Self::VectorIntegerMixedVop3 { op, .. } => op.assembly_name(),
            Self::VectorAluVop3 { op, .. } => op.assembly_name(),
            Self::VectorBinaryVop3 { op, .. } | Self::VectorBinaryMixedVop3 { op, .. } => op.assembly_name(),
            Self::NativeScalarAddF32 { .. } => "v_add_f32_e64",
            Self::NativeCndmaskImmediate { .. } => "v_cndmask_b32_e64",
            Self::NativeReadLane { .. } => "v_readlane_b32",
            Self::NativeCmpxEqU32 { .. } => "v_cmpx_eq_u32_e32",
            Self::NativeCmpxEqU32Mixed { .. } => "v_cmpx_eq_u32_e32",
            Self::NativeCmpxF32 { .. } => "v_cmpx_f32_e32",
            Self::NativeImageSample2d { .. } => "image_sample",
            Self::NativeImageSample2dArray { .. } => "image_sample_2darray",
            Self::NativeScalarPointerLoadReg { dwords: 1, .. } => "s_load_dword",
            Self::NativeScalarPointerLoadReg { dwords: 2, .. } => "s_load_dwordx2",
            Self::NativeScalarPointerLoadReg { dwords: 4, .. } => "s_load_dwordx4",
            Self::NativeScalarPointerLoadReg { dwords: 8, .. } => "s_load_dwordx8",
            Self::NativeScalarPointerLoadReg { .. } => "s_load_dwordx16",
            Self::NativeNullMove => "s_mov_b32",
            Self::NativeFmacF32 { .. } => "v_fmac_f32_e32",
            Self::NativeFmaF32 { .. } => "v_fma_f32_e64",
            Self::NativeBinaryF32Vop3 { op, .. } => op.assembly_name(),
            Self::NativeMaskPair { wqm:false,.. } => "s_mov_b64",
            Self::NativeMaskLogic { op:0,.. } => "s_and_b64",
            Self::NativeMaskLogic { op:1,.. } => "s_or_b64",
            Self::NativeMaskLogic { op:2,.. } => "s_xor_b64",
            Self::NativeMaskLogic { op:3,.. } => "s_andn2_b64",
            Self::NativeMaskLogic { .. } => "invalid_mask_logic",
            Self::NativeMaskPair { wqm:true,.. } => "s_wqm_b64",
            Self::NativeFloatTripleMixed { mode:0,.. } => "v_min3_f32",
            Self::NativeFloatTripleMixed { mode:1,.. } => "v_max3_f32",
            Self::NativeFloatTripleMixed { .. } => "v_med3_f32",
            Self::NativeFloatTriple { mode: 0, .. } => "v_min3_f32",
            Self::NativeFloatTriple { mode: 1, .. } => "v_max3_f32",
            Self::NativeFloatTriple { .. } => "v_med3_f32",
            Self::NativeExpF32 { .. } => "v_exp_f32_e32",
            Self::NativeBufferLoad4Offset { .. } => "buffer_load_dwordx4",
            Self::NativeImageStore { .. } => "image_store",
            Self::NativeWaitCounts { .. } => "s_waitcnt",
            Self::NativeSampleArrayL { .. } => "image_sample_l",
            Self::NativeGather4Lz { .. } => "image_gather4_lz",
            Self::NativeBufferLoad3 { .. } => "buffer_load_dwordx3",
            Self::NativeCompressedExport { .. } => "exp",
            Self::NativeLogF32 { .. } => "v_log_f32_e32",
            Self::NativeRcpF32 { .. } => "v_rcp_f32_e32",
            Self::NativeSqrtF32 { .. } => "v_sqrt_f32_e32",
            Self::NativeCosF32 { .. } => "v_cos_f32_e32",
            Self::NativeSinF32 { .. } => "v_sin_f32_e32",
            Self::NativeReadFirstLane { .. } => "v_readfirstlane_b32_e32",
            Self::NativeCmpVop3Mixed { op, .. } => op.assembly_name(),
            Self::ScalarPointerLoad { dwords: 1, .. } => "s_load_dword",
            Self::ScalarPointerLoad { dwords: 2, .. } => "s_load_dwordx2",
            Self::ScalarPointerLoad { dwords: 4, .. } => "s_load_dwordx4",
            Self::ScalarPointerLoad { dwords: 8, .. } => "s_load_dwordx8",
            Self::ScalarPointerLoad { .. } => "s_load_dwordx16",
            Self::InterpolateMove { .. } => "v_interp_mov_f32_e32",
            Self::VectorCndmaskVop3 { op, .. } => op.assembly_name(),
            Self::VectorCarryVop3 { op, .. } => op.assembly_name(),
            Self::VectorFloatAluVop3 { op, .. } => op.assembly_name(),
            Self::VectorF16AluVop3 { op, .. } => op.assembly_name(),
            Self::VectorF16TernaryVop3 { op, .. } => op.assembly_name(),
            Self::VectorPackF16Vop3 { op, .. } => op.mnemonic(),
            Self::VectorLdexpF16Vop3 { .. } => "v_ldexp_f16_e64",
            Self::VectorTernaryVop3 { op, .. } => op.assembly_name(),
            Self::VectorPackedVop3 { op, .. }
            | Self::VectorPackedMadVop3 { op, .. }
            | Self::VectorPackedDotVop3 { op, .. }
            | Self::VectorPackedFloatVop3 { op, .. }
            | Self::VectorPackedFloatTernaryVop3 { op, .. } => op.assembly_name(),
            Self::ScalarUnary { op, .. } => op.mnemonic(),
            Self::ScalarAlu { op, .. } => op.mnemonic(),
            Self::ScalarCselectB64 { .. } => "s_cselect_b64",
            Self::ScalarCompare { op, .. } => op.mnemonic(),
            Self::ScalarBitTest { op, .. } => op.mnemonic(),
            Self::ScalarImmediate { op, .. } => op.mnemonic(),
            Self::ScalarImmediateCompare { op, .. } => op.mnemonic(),
            Self::VectorCompare { op, .. } => op.assembly_name(),
            Self::VectorCompareVop3 { op, .. } => op.assembly_name(),
            Self::VectorCompareVop3Pair { op, .. } => op.assembly_name(),
            Self::VectorAlu { op, .. } => op.assembly_name(),
            Self::DataShareWrite { .. } => "ds_write_b32",
            Self::DataShareWriteAddTid { .. } => "ds_write_addtid_b32",
            Self::DataShareSwizzle { .. } => "ds_swizzle_b32",
            Self::DataSharePermute { scatter: true, .. } => "ds_permute_b32",
            Self::DataSharePermute { scatter: false, .. } => "ds_bpermute_b32",
            Self::DataShareReadAddTid { .. } => "ds_read_addtid_b32",
            Self::DataShareWriteNarrow {
                width: DataShareWriteWidth::Byte,
                ..
            } => "ds_write_b8",
            Self::DataShareWriteNarrow {
                width: DataShareWriteWidth::Halfword,
                ..
            } => "ds_write_b16",
            Self::DataShareWriteD16High { width, .. } => match width {
                DataShareWriteWidth::Byte => "ds_write_b8_d16_hi",
                DataShareWriteWidth::Halfword => "ds_write_b16_d16_hi",
            },
            Self::DataShareWriteWide { width, .. } => match width {
                DataShareWideWidth::B64 => "ds_write_b64",
                DataShareWideWidth::B96 => "ds_write_b96",
                DataShareWideWidth::B128 => "ds_write_b128",
            },
            Self::DataShareWrite2Wide { stride, .. } => match stride {
                DataSharePairStride::Dword => "ds_write2_b64",
                DataSharePairStride::St64 => "ds_write2st64_b64",
            },
            Self::DataShareWrite2 { stride, .. } => match stride {
                DataSharePairStride::Dword => "ds_write2_b32",
                DataSharePairStride::St64 => "ds_write2st64_b32",
            },
            Self::DataShareRead { .. } => "ds_read_b32",
            Self::DataShareReadNarrow { width, .. } => match width {
                DataShareReadWidth::U8 => "ds_read_u8",
                DataShareReadWidth::I8 => "ds_read_i8",
                DataShareReadWidth::U16 => "ds_read_u16",
                DataShareReadWidth::I16 => "ds_read_i16",
            },
            Self::DataShareReadD16 { width, high, .. } => match (width, high) {
                (DataShareD16ReadWidth::U8, false) => "ds_read_u8_d16",
                (DataShareD16ReadWidth::U8, true) => "ds_read_u8_d16_hi",
                (DataShareD16ReadWidth::I8, false) => "ds_read_i8_d16",
                (DataShareD16ReadWidth::I8, true) => "ds_read_i8_d16_hi",
                (DataShareD16ReadWidth::U16, false) => "ds_read_u16_d16",
                (DataShareD16ReadWidth::U16, true) => "ds_read_u16_d16_hi",
            },
            Self::DataShareReadWide { width, .. } => match width {
                DataShareWideWidth::B64 => "ds_read_b64",
                DataShareWideWidth::B96 => "ds_read_b96",
                DataShareWideWidth::B128 => "ds_read_b128",
            },
            Self::DataShareRead2Wide { stride, .. } => match stride {
                DataSharePairStride::Dword => "ds_read2_b64",
                DataSharePairStride::St64 => "ds_read2st64_b64",
            },
            Self::DataShareRead2 { stride, .. } => match stride {
                DataSharePairStride::Dword => "ds_read2_b32",
                DataSharePairStride::St64 => "ds_read2st64_b32",
            },
            Self::DataShareAtomicAdd { .. } => "ds_add_u32",
            Self::DataShareAtomicAddReturn { .. } => "ds_add_rtn_u32",
            Self::DataShareAtomicAddF32 { dst: None, .. } => "ds_add_f32",
            Self::DataShareAtomicAddF32 { dst: Some(_), .. } => "ds_add_rtn_f32",
            Self::DataShareAtomicBitwise { op, dst, .. } => match (op, dst.is_some()) {
                (DataShareBitwiseOp::And, false) => "ds_and_b32",
                (DataShareBitwiseOp::Or, false) => "ds_or_b32",
                (DataShareBitwiseOp::Xor, false) => "ds_xor_b32",
                (DataShareBitwiseOp::And, true) => "ds_and_rtn_b32",
                (DataShareBitwiseOp::Or, true) => "ds_or_rtn_b32",
                (DataShareBitwiseOp::Xor, true) => "ds_xor_rtn_b32",
            },
            Self::DataShareAtomicMinMax { op, dst, .. } => match (op, dst.is_some()) {
                (DataShareMinMaxOp::MinI32, false) => "ds_min_i32",
                (DataShareMinMaxOp::MaxI32, false) => "ds_max_i32",
                (DataShareMinMaxOp::MinU32, false) => "ds_min_u32",
                (DataShareMinMaxOp::MaxU32, false) => "ds_max_u32",
                (DataShareMinMaxOp::MinI32, true) => "ds_min_rtn_i32",
                (DataShareMinMaxOp::MaxI32, true) => "ds_max_rtn_i32",
                (DataShareMinMaxOp::MinU32, true) => "ds_min_rtn_u32",
                (DataShareMinMaxOp::MaxU32, true) => "ds_max_rtn_u32",
            },
            Self::DataShareAtomicArithmetic { op, dst, .. } => match (op, dst.is_some()) {
                (DataShareArithmeticOp::Sub, false) => "ds_sub_u32",
                (DataShareArithmeticOp::Rsub, false) => "ds_rsub_u32",
                (DataShareArithmeticOp::Inc, false) => "ds_inc_u32",
                (DataShareArithmeticOp::Dec, false) => "ds_dec_u32",
                (DataShareArithmeticOp::Sub, true) => "ds_sub_rtn_u32",
                (DataShareArithmeticOp::Rsub, true) => "ds_rsub_rtn_u32",
                (DataShareArithmeticOp::Inc, true) => "ds_inc_rtn_u32",
                (DataShareArithmeticOp::Dec, true) => "ds_dec_rtn_u32",
            },
            Self::DataShareAtomicExchange { op, dst, .. } => match (op, dst.is_some()) {
                (DataShareExchangeOp::MaskedOr, false) => "ds_mskor_b32",
                (DataShareExchangeOp::MaskedOr, true) => "ds_mskor_rtn_b32",
                (DataShareExchangeOp::CompareStore, false) => "ds_cmpst_b32",
                (DataShareExchangeOp::CompareStore, true) => "ds_cmpst_rtn_b32",
                (DataShareExchangeOp::CompareStoreF32, false) => "ds_cmpst_f32",
                (DataShareExchangeOp::CompareStoreF32, true) => "ds_cmpst_rtn_f32",
                (DataShareExchangeOp::Exchange, _) => "ds_wrxchg_rtn_b32",
            },
            Self::DataShareAtomicExchange2 { stride, .. } => match stride {
                DataSharePairStride::Dword => "ds_wrxchg2_rtn_b32",
                DataSharePairStride::St64 => "ds_wrxchg2st64_rtn_b32",
            },
            Self::Barrier => "s_barrier",
            Self::BranchSccZero { .. } => "s_cbranch_scc0",
            Self::BranchSccNonzero { .. } => "s_cbranch_scc1",
            Self::BranchExecZero { .. } => "s_cbranch_execz",
            Self::BranchExecNonzero { .. } => "s_cbranch_execnz",
            Self::BranchVccZero { .. } => "s_cbranch_vccz",
            Self::BranchVccNonzero { .. } => "s_cbranch_vccnz",
            Self::Branch { .. } => "s_branch",
            Self::Export { .. } => "exp",
            Self::Interpolate {
                phase: InterpolationPhase::First,
                ..
            } => "v_interp_p1_f32_e32",
            Self::Interpolate {
                phase: InterpolationPhase::Second,
                ..
            } => "v_interp_p2_f32_e32",
            Self::ImageLoad { .. } => "image_load",
            Self::ImageLoadMip { .. } => "image_load_mip",
            Self::ImageStore { .. } => "image_store",
            Self::ImageStoreMip { .. } => "image_store_mip",
            Self::ImageGetResInfo { .. } => "image_get_resinfo",
            Self::ImageSampleLz { .. } => "image_sample_lz",
            Self::ImageSampleL { .. } => "image_sample_l",
            Self::ImageSampleB { .. } => "image_sample_b",
            Self::ImageSampleD { .. } => "image_sample_d",
            Self::ImageGather4 { .. } => "image_gather4",
            Self::ScalarNop { .. } => "s_nop",
            Self::VectorNop => "v_nop",
            Self::InstructionPrefetch { .. } => "s_inst_prefetch",
            Self::EndProgram => "s_endpgm",
        }
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mnemonic = self.mnemonic();
        let dpp = matches!(
            self,
            Self::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            } | Self::VectorUnary {
                src: VectorSource::Dpp(_),
                ..
            } | Self::VectorAlu {
                src0: VectorSource::Dpp(_),
                ..
            }
        );
        if dpp {
            write!(
                formatter,
                "{}_dpp",
                mnemonic.strip_suffix("_e32").unwrap_or(mnemonic)
            )?;
        } else {
            formatter.write_str(mnemonic)?;
        }
        match *self {
            Self::BufferLoad {
                data,
                index,
                resource,
                width,
            } => {
                let last = u16::from(resource) + 3;
                let span = match width {
                    BufferLoadWidth::Dwordx2 => 1,
                    BufferLoadWidth::Dwordx4 => 3,
                    _ => 0,
                };
                if span == 0 {
                    write!(
                        formatter,
                        " v{data}, v{index}, s[{resource}:{last}], 0 idxen"
                    )
                } else {
                    write!(
                        formatter,
                        " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen",
                        u16::from(data) + span
                    )
                }
            }
            Self::BufferStore {
                data,
                index,
                resource,
                width,
            } => {
                let last = u16::from(resource) + 3;
                let span = match width {
                    BufferStoreWidth::Dwordx2 => 1,
                    BufferStoreWidth::Dwordx4 => 3,
                    _ => 0,
                };
                if span == 0 {
                    write!(
                        formatter,
                        " v{data}, v{index}, s[{resource}:{last}], 0 idxen"
                    )
                } else {
                    write!(
                        formatter,
                        " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen",
                        u16::from(data) + span
                    )
                }
            }
            Self::TypedBufferLoad {
                data,
                index,
                resource,
                width,
                format,
            }
            | Self::TypedBufferStore {
                data,
                index,
                resource,
                width,
                format,
            } => {
                let last = u16::from(resource) + 3;
                let span = width.components() - 1;
                let register = if span == 0 {
                    format!("v{data}")
                } else {
                    format!("v[{data}:{}]", u16::from(data) + u16::from(span))
                };
                write!(
                    formatter,
                    " {register}, v{index}, s[{resource}:{last}], 0 format:[{}] idxen",
                    format.llvm_name()
                )
            }
            Self::BufferAtomicAdd {
                data,
                index,
                resource,
                returning,
            } => {
                let last = u16::from(resource) + 3;
                write!(
                    formatter,
                    " v{data}, v{index}, s[{resource}:{last}], 0 idxen{}",
                    if returning { " glc" } else { "" }
                )
            }
            Self::BufferAtomicCmpSwap {
                data,
                index,
                resource,
                returning,
            } => {
                let last = u16::from(resource) + 3;
                write!(
                    formatter,
                    " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen{}",
                    u16::from(data) + 1,
                    if returning { " glc" } else { "" }
                )
            }
            Self::DataShareWrite {
                addr,
                data0,
                offset,
            }
            | Self::DataShareWriteNarrow {
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareWriteD16High {
                addr,
                data0,
                offset,
                ..
            } => {
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareSwizzle { dst, data, pattern } => {
                write!(formatter, " v{dst}, v{data}")?;
                if pattern != 0 {
                    write!(formatter, " offset:{pattern}")?;
                }
                Ok(())
            }
            Self::DataSharePermute {
                dst,
                addr,
                data0,
                offset,
                ..
            } => {
                write!(formatter, " v{dst}, v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWriteAddTid { data0, offset }
            | Self::DataShareReadAddTid { dst: data0, offset } => {
                write!(formatter, " v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWriteWide {
                addr,
                data0,
                offset,
                width,
            } => {
                let last = u16::from(data0) + u16::from(width.dwords()) - 1;
                write!(formatter, " v{addr}, v[{data0}:{last}]")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWrite2Wide {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(
                    formatter,
                    " v{addr}, v[{data0}:{}], v[{data1}:{}]",
                    u16::from(data0) + 1,
                    u16::from(data1) + 1
                )?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v{addr}, v{data0}, v{data1}")?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareRead { dst, addr, offset }
            | Self::DataShareReadNarrow {
                dst, addr, offset, ..
            }
            | Self::DataShareReadD16 {
                dst, addr, offset, ..
            } => {
                write!(formatter, " v{dst}, v{addr}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareReadWide {
                dst,
                addr,
                offset,
                width,
            } => {
                let last = u16::from(dst) + u16::from(width.dwords()) - 1;
                write!(formatter, " v[{dst}:{last}], v{addr}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareRead2Wide {
                dst,
                addr,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v[{dst}:{}], v{addr}", u16::from(dst) + 3)?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v[{dst}:{}], v{addr}", u16::from(dst) + 1)?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAdd {
                addr,
                data0,
                offset,
            } => {
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAddReturn {
                dst,
                addr,
                data0,
                offset,
            } => {
                write!(formatter, " v{dst}, v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAddF32 {
                dst,
                addr,
                data0,
                offset,
            }
            | Self::DataShareAtomicBitwise {
                dst,
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareAtomicMinMax {
                dst,
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareAtomicArithmetic {
                dst,
                addr,
                data0,
                offset,
                ..
            } => {
                if let Some(dst) = dst {
                    write!(formatter, " v{dst},")?;
                }
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicExchange {
                dst,
                addr,
                data0,
                data1,
                offset,
                ..
            } => {
                if let Some(dst) = dst {
                    write!(formatter, " v{dst},")?;
                }
                write!(formatter, " v{addr}, v{data0}")?;
                if let Some(data1) = data1 {
                    write!(formatter, ", v{data1}")?;
                }
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicExchange2 {
                dst,
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(
                    formatter,
                    " v[{dst}:{}], v{addr}, v{data0}, v{data1}",
                    u16::from(dst) + 1
                )?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::Barrier => Ok(()),
            Self::ScratchLoadUbyte { data, addr, imm }
            | Self::ScratchLoadSbyte { data, addr, imm }
            | Self::ScratchLoadUshort { data, addr, imm }
            | Self::ScratchLoadSshort { data, addr, imm }
            | Self::ScratchLoadDword { data, addr, imm } => {
                write!(formatter, " v{data}, v{addr}, off")?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchLoadDwordx2 { data, addr, imm }
            | Self::ScratchLoadDwordx3 { data, addr, imm }
            | Self::ScratchLoadDwordx4 { data, addr, imm } => {
                let extra = match self {
                    Self::ScratchLoadDwordx2 { .. } => 1,
                    Self::ScratchLoadDwordx3 { .. } => 2,
                    _ => 3,
                };
                write!(
                    formatter,
                    " v[{data}:{}], v{addr}, off",
                    u16::from(data) + extra
                )?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchStoreByte { data, addr, imm }
            | Self::ScratchStoreShort { data, addr, imm }
            | Self::ScratchStoreDword { data, addr, imm } => {
                write!(formatter, " v{addr}, v{data}, off")?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchStoreDwordx2 { data, addr, imm }
            | Self::ScratchStoreDwordx3 { data, addr, imm }
            | Self::ScratchStoreDwordx4 { data, addr, imm } => {
                let extra = match self {
                    Self::ScratchStoreDwordx2 { .. } => 1,
                    Self::ScratchStoreDwordx3 { .. } => 2,
                    _ => 3,
                };
                write!(
                    formatter,
                    " v{addr}, v[{data}:{}], off",
                    u16::from(data) + extra
                )?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::FlatLoadDword { data, addr } | Self::GlobalLoadDword { data, addr } => {
                let suffix = if matches!(self, Self::GlobalLoadDword { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v{data}, v[{addr}:{}]{suffix}",
                    u16::from(addr) + 1
                )
            }
            Self::FlatLoadDwordx4 { data, addr } | Self::GlobalLoadDwordx4 { data, addr } => {
                let suffix = if matches!(self, Self::GlobalLoadDwordx4 { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{data}:{}], v[{addr}:{}]{suffix}",
                    u16::from(data) + 3,
                    u16::from(addr) + 1
                )
            }
            Self::FlatStoreDword { data, addr } | Self::GlobalStoreDword { data, addr } => {
                let suffix = if matches!(self, Self::GlobalStoreDword { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{addr}:{}], v{data}{suffix}",
                    u16::from(addr) + 1
                )
            }
            Self::FlatStoreDwordx4 { data, addr } | Self::GlobalStoreDwordx4 { data, addr } => {
                let suffix = if matches!(self, Self::GlobalStoreDwordx4 { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{addr}:{}], v[{data}:{}]{suffix}",
                    u16::from(addr) + 1,
                    u16::from(data) + 3
                )
            }
            Self::WaitLoad => formatter.write_str(" vmcnt(0)"),
            Self::WaitScalarLoad => formatter.write_str(" lgkmcnt(0)"),
            Self::NativeScalarAddF32 { dst,src0,src1 } => write!(formatter," v{dst}, s{src0}, s{src1}"),
            Self::NativeCndmaskImmediate { dst,src0,src1 } => write!(formatter," v{dst}, {src0}, {src1}, vcc"),
            Self::NativeReadLane { dst,src,lane } => write!(formatter," s{dst}, v{src}, {lane}"),
            Self::NativeCmpxEqU32 { src } => write!(formatter," 0, v{src}"),
            Self::NativeCmpxEqU32Mixed { src0,src1 } => write!(formatter," {src0}, v{src1}"),
            Self::NativeCmpxF32 { src0,src1,.. } => write!(formatter," {src0}, v{src1}"),
            Self::NativeImageSample2d { dst,coords,resource,sampler,dmask } => write!(formatter," v{dst}, {coords:?}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeImageSample2dArray { dst,coords,resource,sampler,dmask } => write!(formatter," v{dst}, {coords:?}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeScalarPointerLoadReg { dst,base,offset,soffset,dwords } => write!(formatter," s[{dst}:{}], s[{base}:{}], s{soffset} offset:{offset:#x}",u16::from(dst)+u16::from(dwords)-1,u16::from(base)+1),
            Self::NativeNullMove => write!(formatter," null, 0"),
            Self::NativeFmacF32 { dst,src0,src1,.. } => write!(formatter," v{dst}, {src0}, {src1}"),
            Self::NativeFmaF32 { dst,sources,abs,neg,.. } => write!(formatter," v{dst}, {}, {}, {} abs:{abs:#x} neg:{neg:#x}",sources[0],sources[1],sources[2]),
            Self::NativeBinaryF32Vop3 { dst,src0,src1,abs,neg,.. } => write!(formatter," v{dst}, {src0}, {src1} abs:{abs:#x} neg:{neg:#x}"),
            Self::NativeMaskPair { dst,src,.. } => write!(formatter," s[{dst}:{}], s[{src}:{}]",u16::from(dst)+1,u16::from(src)+1),
            Self::NativeMaskLogic { dst,src0,src1,.. } => write!(formatter," s[{dst}:{}], s[{src0}:{}], s[{src1}:{}]",u16::from(dst)+1,u16::from(src0)+1,u16::from(src1)+1),
            Self::NativeFloatTripleMixed { dst,sources,abs,neg,.. } => write!(formatter," v{dst}, {}, {}, {} abs:{abs:#x} neg:{neg:#x}",sources[0],sources[1],sources[2]),
            Self::NativeFloatTriple { dst,sources,.. } => write!(formatter," v{dst}, v{}, v{}, v{}",sources[0],sources[1],sources[2]),
            Self::NativeExpF32 { dst,src } => write!(formatter," v{dst}, {src}"),
            Self::NativeBufferLoad4Offset { dst,address,resource } => write!(formatter," v{dst}, v{address}, s{resource} offen"),
            Self::NativeImageStore { data,coords,array,resource,dmask } => write!(formatter," v{data}, {coords:?}, s{resource} array:{array} dmask:{dmask:#x}"),
            Self::NativeWaitCounts { vm,exp,lgkm } => write!(formatter," vmcnt({vm}) expcnt({exp}) lgkmcnt({lgkm})"),
            Self::NativeSampleArrayL { dst,coord,resource,sampler,dmask } | Self::NativeGather4Lz { dst,coord,resource,sampler,dmask } => write!(formatter," v{dst}, v{coord}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeBufferLoad3 { dst,address,resource } => write!(formatter," v{dst}, v{address}, s{resource} offen"),
            Self::NativeCompressedExport { target,sources,done,valid_mask } => write!(formatter," mrt{target}, v{}, v{} compr done:{done} vm:{valid_mask}",sources[0],sources[1]),
            Self::NativeLogF32 { dst,src } | Self::NativeRcpF32 { dst,src } | Self::NativeSqrtF32 { dst,src } | Self::NativeCosF32 { dst,src } | Self::NativeSinF32 { dst,src } => write!(formatter," v{dst}, {src}"),
            Self::NativeReadFirstLane { dst,src } => write!(formatter," s{dst}, {src}"),
            Self::NativeCmpVop3Mixed { sdst,src0,src1,.. } => write!(formatter," s{sdst}, {src0}, {src1}"),
            Self::ScalarPointerLoad { dst,base,offset,dwords } => write!(formatter," s[{dst}:{}], s[{base}:{}], {offset:#x}",u16::from(dst)+u16::from(dwords)-1,u16::from(base)+1),
            Self::VectorBinaryMixedVop3 { dst,src0,src1,.. } => write!(formatter," v{dst}, {src0}, {src1}"),
            Self::InterpolateMove { dst,parameter,attribute,component } => {
                let param=["p10","p20","p0"].get(usize::from(parameter)).ok_or(fmt::Error)?;
                let channel=["x","y","z","w"].get(usize::from(component)).ok_or(fmt::Error)?;
                write!(formatter," v{dst}, {param}, attr{attribute}.{channel}")
            }
            Self::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } => {
                let last = u16::from(resource) + 3;
                if dwords == 1 {
                    write!(formatter, " s{dst}")?;
                } else {
                    write!(formatter, " s[{dst}:{}]", u16::from(dst + dwords) - 1)?;
                }
                write!(formatter, ", s[{resource}:{last}], ")?;
                match soffset {
                    None if offset == 0 => formatter.write_str("null"),
                    None => write!(formatter, "{offset:#x}"),
                    Some(register) if offset == 0 => write!(formatter, "s{register}"),
                    Some(register) => write!(formatter, "s{register} offset:{offset:#x}"),
                }
            }
            Self::WaitStore => formatter.write_str(" null, 0"),
            Self::MoveB32 { dst, src } | Self::VectorUnary { dst, src, .. } => {
                write!(formatter, " v{dst}, {src}")
            }
            Self::VectorSwap { dst, src, .. } => write!(formatter, " v{dst}, v{src}"),
            Self::VectorUnaryVop3 { dst, src, .. } => {
                write!(formatter, " v{dst}, v{src}")
            }
            Self::VectorIntegerMixedVop3 { dst,src0,src1,src2,.. } => write!(formatter," v{dst}, {src0}, {src1}, {src2}"),
            Self::VectorIntegerTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")
            }
            Self::VectorAluVop3 {
                dst, src0, src1, ..
            }
            | Self::VectorBinaryVop3 {
                dst, src0, src1, ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")
            }
            Self::VectorCndmaskVop3 {
                dst, src0, src1, cond, ..
            } => {
                match cond {
                    CndmaskCondition::VccLo => write!(formatter, " v{dst}, {src0}, {src1}, vcc_lo"),
                    CndmaskCondition::ScalarPair(base) => write!(formatter, " v{dst}, {src0}, {src1}, s[{base}:{}]", u16::from(base) + 1),
                }
            }
            Self::VectorCarryVop3 {
                dst,
                sdst,
                src0,
                src1,
                ..
            } => {
                write!(
                    formatter,
                    " v{dst}, {}, v{src0}, v{src1}, vcc_lo",
                    ScalarDestination(sdst)
                )
            }
            Self::ScalarUnary { dst, src, .. } => {
                write!(formatter, " {}, {src}", ScalarDestination(dst))
            }
            Self::ScalarAlu {
                dst, src0, src1, ..
            } => write!(formatter, " {}, {src0}, {src1}", ScalarDestination(dst)),
            Self::ScalarCselectB64 { dst, src0, src1 } => write!(
                formatter,
                " s[{dst}:{}], {src0}, {src1}",
                u16::from(dst) + 1
            ),
            Self::ScalarCompare {
                op,
                src0: ScalarSource::Register(b0),
                src1: ScalarSource::Register(b1),
            } if op.width() == 64 => {
                write!(
                    formatter,
                    " s[{b0}:{}], s[{b1}:{}]",
                    u16::from(b0) + 1,
                    u16::from(b1) + 1
                )
            }
            Self::ScalarCompare { src0, src1, .. } => write!(formatter, " {src0}, {src1}"),
            Self::ScalarBitTest { op, src0, src1 } if op.width() == 64 => {
                write!(formatter, " s[{src0}:{}], s{src1}", u16::from(src0) + 1)
            }
            Self::ScalarBitTest { src0, src1, .. } => write!(formatter, " s{src0}, s{src1}"),
            Self::ScalarImmediate { dst, simm16, .. } => {
                write!(formatter, " s{dst}, {simm16:#x}")
            }
            Self::ScalarImmediateCompare { src, simm16, .. } => {
                write!(formatter, " s{src}, {simm16:#x}")
            }
            Self::VectorCompare { op, src0, src1 } if op.semantics().width == 64 => {
                formatter.write_str(" vcc_lo, ")?;
                match src0 {
                    VectorSource::Register(base) => {
                        write!(formatter, "v[{base}:{}]", u16::from(base) + 1)?;
                    }
                    VectorSource::Scalar(base) => {
                        write!(formatter, "s[{base}:{}]", u16::from(base) + 1)?;
                    }
                    VectorSource::Immediate(bits) => write!(formatter, "{}", bits as i32)?,
                    // The supported gfx1030 decoder refuses VOPC DPP forms.
                    VectorSource::Dpp(source) => write!(formatter, "{source}")?,
                }
                write!(formatter, ", v[{src1}:{}]", u16::from(src1) + 1)
            }
            Self::VectorCompare { src0, src1, .. } => {
                write!(formatter, " vcc_lo, {src0}, v{src1}")
            }
            Self::VectorCompareVop3 {
                sdst,
                src0,
                src1,
                abs,
                neg,
                ..
            } => {
                let source = |register: u8, bit: u8| {
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => format!("v{register}"),
                        (true, false) => format!("-v{register}"),
                        (false, true) => format!("|v{register}|"),
                        (true, true) => format!("-|v{register}|"),
                    }
                };
                write!(
                    formatter,
                    " {}, {}, {}",
                    ScalarDestination(sdst),
                    source(src0, 0),
                    source(src1, 1)
                )
            }
            Self::VectorCompareVop3Pair {
                sdst, src0, src1, ..
            } => {
                write!(
                    formatter,
                    " {}, v[{}:{}], v[{}:{}]",
                    ScalarDestination(sdst),
                    src0,
                    u16::from(src0) + 1,
                    src1,
                    u16::from(src1) + 1
                )
            }
            Self::VectorF16AluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                // The decoder swaps the sources of the reversed form so the
                // lifting has one operand order; the assembly keeps the
                // encoded order.
                if op == VectorF16Vop3Op::SubrevF16 {
                    write!(formatter, " v{dst}, {src1}, {src0}")
                } else {
                    write!(formatter, " v{dst}, {src0}, {src1}")
                }
            }
            Self::VectorF16TernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => write!(formatter, " v{dst}, {src0}, {src1}, {src2}"),
            Self::VectorPackF16Vop3 {
                dst, src0, src1, ..
            } => write!(formatter, " v{dst}, {src0}, {src1}"),
            Self::VectorLdexpF16Vop3 {
                dst, src0, src1, ..
            } => write!(formatter, " v{dst}, {src0}, {src1}"),
            Self::VectorFloatAluVop3 {
                dst,
                src0,
                src1,
                abs,
                neg,
                ..
            } => {
                let source = |source: VectorSource, bit: u8| {
                    let base = source.to_string();
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => base,
                        (true, false) => format!("-{base}"),
                        (false, true) => format!("|{base}|"),
                        (true, true) => format!("-|{base}|"),
                    }
                };
                write!(
                    formatter,
                    " v{dst}, {}, {}",
                    source(src0, 0),
                    source(src1, 1)
                )
            }
            Self::VectorTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                abs,
                neg,
                ..
            } => {
                let source = |source: VectorSource, bit: u8| {
                    let base = source.to_string();
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => base,
                        (true, false) => format!("-{base}"),
                        (false, true) => format!("|{base}|"),
                        (true, true) => format!("-|{base}|"),
                    }
                };
                write!(
                    formatter,
                    " v{dst}, {}, {}, {}",
                    source(src0, 0),
                    source(src1, 1),
                    source(src2, 2)
                )
            }
            Self::VectorPackedVop3 {
                dst,
                src0,
                src1,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")?;
                write_packed_modifiers(formatter, select, 0, 0, 2)
            }
            Self::VectorPackedMadVop3 {
                dst,
                src0,
                src1,
                src2,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")?;
                write_packed_modifiers(formatter, select, 0, 0, 3)
            }
            Self::VectorPackedDotVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}"),
            Self::VectorPackedFloatVop3 {
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")?;
                write_packed_modifiers(formatter, select, low_neg, high_neg, 2)
            }
            Self::VectorPackedFloatTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")?;
                write_packed_modifiers(formatter, select, low_neg, high_neg, 3)
            }
            Self::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                write!(formatter, " v{dst}, ")?;
                if op.writes_vcc() {
                    write!(formatter, "vcc_lo, ")?;
                }
                match src0 {
                    VectorSource::Dpp(source) => {
                        write!(formatter, "v{}, v{src1}", source.register)?
                    }
                    _ => write!(formatter, "{src0}, v{src1}")?,
                }
                if op.reads_vcc() {
                    write!(formatter, ", vcc_lo")?;
                }
                if let VectorSource::Dpp(source) = src0 {
                    source.fmt_modifiers(formatter)?;
                }
                Ok(())
            }
            Self::Branch { target }
            | Self::BranchSccZero { target }
            | Self::BranchSccNonzero { target }
            | Self::BranchExecZero { target }
            | Self::BranchExecNonzero { target }
            | Self::BranchVccZero { target }
            | Self::BranchVccNonzero { target } => {
                write!(formatter, " -> 0x{target:04x}")
            }
            Self::Export {
                target,
                sources: [a, b, c, d],
            } => {
                let (name, flags) = match target {
                    ExportTarget::Position0 => ("pos0", " done"),
                    ExportTarget::Parameter(index) => {
                        return write!(formatter, " param{index}, v{a}, v{b}, v{c}, v{d}");
                    }
                    ExportTarget::RenderTarget { index, done } => {
                        let done = if done { " done" } else { "" };
                        return write!(formatter, " mrt{index}, v{a}, v{b}, v{c}, v{d}{done} vm");
                    }
                    ExportTarget::Depth { done } => {
                        let done = if done { " done" } else { "" };
                        return write!(formatter, " mrtz, v{a}, v{b}, v{c}, v{d}{done} vm");
                    }
                };
                write!(formatter, " {name}, v{a}, v{b}, v{c}, v{d}{flags}")
            }
            Self::Interpolate {
                dst,
                coordinate,
                attribute,
                component,
                ..
            } => {
                let channel = ["x", "y", "z", "w"]
                    .get(usize::from(component))
                    .ok_or(fmt::Error)?;
                write!(
                    formatter,
                    " v{dst}, v{coordinate}, attr{attribute}.{channel}"
                )
            }
            Self::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                ..
            }
            | Self::ImageLoadMip {
                dst,
                coord,
                resource,
                dmask,
            } => {
                let components = dmask.count_ones() as usize;
                let destination = if components == 1 {
                    format!("v{dst}")
                } else {
                    format!("v[{dst}:{}]", usize::from(dst) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageLoadMip { .. }) {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                write!(
                    formatter,
                    " {destination}, v[{coord}:{last_coord}], s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageStore {
                data,
                coord,
                resource,
                dmask,
            }
            | Self::ImageStoreMip {
                data,
                coord,
                resource,
                dmask,
            } => {
                let components = dmask.count_ones() as usize;
                let source = if components == 1 {
                    format!("v{data}")
                } else {
                    format!("v[{data}:{}]", usize::from(data) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageStoreMip { .. }) {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                write!(
                    formatter,
                    " {source}, v[{coord}:{last_coord}], s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } => {
                let last = usize::from(dst) + 3;
                let last_res = resource + 7;
                write!(
                    formatter,
                    " v[{dst}:{last}], v{coord}, s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageSampleLz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleB {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let gather4 = matches!(self, Self::ImageGather4 { .. });
                let components = if gather4 {
                    4
                } else {
                    dmask.count_ones() as usize
                };
                let destination = if components == 1 {
                    format!("v{dst}")
                } else {
                    format!("v[{dst}:{}]", usize::from(dst) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageSampleD { .. }) {
                        5
                    } else if matches!(self, Self::ImageSampleL { .. } | Self::ImageSampleB { .. })
                    {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                let last_samp = sampler + 3;
                write!(
                    formatter,
                    " {destination}, v[{coord}:{last_coord}], s[{resource}:{last_res}], s[{sampler}:{last_samp}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D"
                )
            }
            Self::ScalarNop { cycles } => write!(formatter, " {cycles}"),
            Self::InstructionPrefetch { hint } => write!(formatter, " {hint:#x}"),
            Self::VectorNop | Self::EndProgram => Ok(()),
        }
    }
}

/// Bitwise operation that atomically updates a Local Data Share dword.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareBitwiseOp {
    /// AND with the input word.
    And,
    /// OR with the input word.
    Or,
    /// XOR with the input word.
    Xor,
}

/// Comparison used by an LDS dword minimum or maximum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareMinMaxOp {
    /// Signed minimum.
    MinI32,
    /// Signed maximum.
    MaxI32,
    /// Unsigned minimum.
    MinU32,
    /// Unsigned maximum.
    MaxU32,
}

/// Update applied by an unsigned LDS dword arithmetic atomic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareArithmeticOp {
    /// Subtract the source from the stored word modulo 2^32.
    Sub,
    /// Subtract the stored word from the source modulo 2^32.
    Rsub,
    /// Increment up to the source bound, with wrap to zero.
    Inc,
    /// Decrement, with wrap or reset to the source bound.
    Dec,
}

/// Update applied by an LDS dword exchange or conditional update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareExchangeOp {
    /// Clear the bits in DATA0, then OR DATA1 into the word.
    MaskedOr,
    /// Replace the word with DATA1 if the word equals DATA0.
    CompareStore,
    /// Replace the word with DATA1 on binary32 ordered equality with DATA0.
    CompareStoreF32,
    /// Unconditionally replace the word with DATA0.
    Exchange,
}

/// Width of a contiguous multi-dword LDS transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareWideWidth {
    B64,
    B96,
    B128,
}

impl DataShareWideWidth {
    pub const fn dwords(self) -> u8 {
        match self {
            Self::B64 => 2,
            Self::B96 => 3,
            Self::B128 => 4,
        }
    }
}

/// Scaling of each immediate in the indexed DS pair instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataSharePairStride {
    Dword,
    St64,
}

impl DataSharePairStride {
    /// Convert one unsigned immediate to a byte offset (RDNA 2 ISA §10.4.3).
    pub const fn byte_offset(self, offset: u8) -> u16 {
        let step = match self {
            Self::Dword => 4,
            Self::St64 => 256,
        };
        offset as u16 * step
    }

    /// A qword has twice the byte width of a dword. Use a wide result for ST64.
    pub const fn qword_byte_offset(self, offset: u8) -> u32 {
        self.byte_offset(offset) as u32 * 2
    }
}

/// Width of a narrow DS (data share / LDS) write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareWriteWidth {
    /// 8-bit byte store.
    Byte,
    /// 16-bit halfword store.
    Halfword,
}

/// Width and sign-extension behavior of a narrow DS (data share / LDS) read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareReadWidth {
    /// Unsigned 8-bit read, zero-extended to 32 bits.
    U8,
    /// Signed 8-bit read, sign-extended to 32 bits.
    I8,
    /// Unsigned 16-bit read, zero-extended to 32 bits.
    U16,
    /// Signed 16-bit read, sign-extended to 32 bits.
    I16,
}

/// Component count of a supported non-D16 MTBUF typed-buffer access.
///
/// AMD RDNA 2 ISA guide §12.15 and §13.6.1. The bounded decoder does not yet
/// accept the XYZ form; this enum is the x, xy and xyzw subset claimed for the
/// first typed-buffer batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedBufferWidth {
    /// One 32-bit register component.
    X,
    /// Two consecutive 32-bit register components.
    XY,
    /// Four consecutive 32-bit register components.
    XYZW,
}

impl TypedBufferWidth {
    /// Number of 32-bit register components transferred by the instruction.
    pub const fn components(self) -> u8 {
        match self {
            Self::X => 1,
            Self::XY => 2,
            Self::XYZW => 4,
        }
    }

    /// Payload size in bytes for the tightly packed 32-bit formats in the
    /// initial typed-buffer subset.
    pub const fn payload_bytes(self) -> u8 {
        self.components() * 4
    }
}

/// A supported 32-bit typed-buffer memory format (AMD RDNA 2 ISA guide §8.2.8
/// Table 47). FLOAT, UINT and SINT are bit-preserving for non-D16 32-bit
/// memory elements; the distinction is still validated because it is part of
/// the instruction contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedBufferFormat {
    /// `BUF_FMT_32_UINT` (format 20).
    Uint32,
    /// `BUF_FMT_32_SINT` (format 21).
    Sint32,
    /// `BUF_FMT_32_FLOAT` (format 22).
    Float32,
    /// `BUF_FMT_32_32_UINT` (format 62).
    Uint32x2,
    /// `BUF_FMT_32_32_SINT` (format 63).
    Sint32x2,
    /// `BUF_FMT_32_32_FLOAT` (format 64).
    Float32x2,
    /// `BUF_FMT_32_32_32_32_UINT` (format 75).
    Uint32x4,
    /// `BUF_FMT_32_32_32_32_SINT` (format 76).
    Sint32x4,
    /// `BUF_FMT_32_32_32_32_FLOAT` (format 77).
    Float32x4,
}

impl TypedBufferFormat {
    /// Decode the seven-bit MTBUF FORMAT field for the supported 32-bit subset.
    pub const fn from_field(field: u8) -> Option<Self> {
        match field {
            20 => Some(Self::Uint32),
            21 => Some(Self::Sint32),
            22 => Some(Self::Float32),
            62 => Some(Self::Uint32x2),
            63 => Some(Self::Sint32x2),
            64 => Some(Self::Float32x2),
            75 => Some(Self::Uint32x4),
            76 => Some(Self::Sint32x4),
            77 => Some(Self::Float32x4),
            _ => None,
        }
    }

    /// Number of memory components in the format.
    pub const fn components(self) -> u8 {
        match self {
            Self::Uint32 | Self::Sint32 | Self::Float32 => 1,
            Self::Uint32x2 | Self::Sint32x2 | Self::Float32x2 => 2,
            Self::Uint32x4 | Self::Sint32x4 | Self::Float32x4 => 4,
        }
    }

    /// LLVM/AMD buffer-format name.
    pub const fn llvm_name(self) -> &'static str {
        match self {
            Self::Uint32 => "BUF_FMT_32_UINT",
            Self::Sint32 => "BUF_FMT_32_SINT",
            Self::Float32 => "BUF_FMT_32_FLOAT",
            Self::Uint32x2 => "BUF_FMT_32_32_UINT",
            Self::Sint32x2 => "BUF_FMT_32_32_SINT",
            Self::Float32x2 => "BUF_FMT_32_32_FLOAT",
            Self::Uint32x4 => "BUF_FMT_32_32_32_32_UINT",
            Self::Sint32x4 => "BUF_FMT_32_32_32_32_SINT",
            Self::Float32x4 => "BUF_FMT_32_32_32_32_FLOAT",
        }
    }
}

/// Width and extension behavior of an LDS read into a 16-bit register half.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareD16ReadWidth {
    /// Unsigned 8-bit read, zero-extended to 16 bits.
    U8,
    /// Signed 8-bit read, sign-extended to 16 bits.
    I8,
    /// Unsigned 16-bit read.
    U16,
}

impl From<DataShareD16ReadWidth> for DataShareReadWidth {
    fn from(width: DataShareD16ReadWidth) -> Self {
        match width {
            DataShareD16ReadWidth::U8 => Self::U8,
            DataShareD16ReadWidth::I8 => Self::I8,
            DataShareD16ReadWidth::U16 => Self::U16,
        }
    }
}

/// Width and extension behavior of a MUBUF load in the narrowed synthetic ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferLoadWidth {
    /// Low byte, zero-extended into the destination dword.
    U8,
    /// Low byte, sign-extended into the destination dword.
    S8,
    /// Low halfword, zero-extended into the destination dword.
    U16,
    /// Low halfword, sign-extended into the destination dword.
    S16,
    /// Whole dword.
    Dword,
    /// Two consecutive dwords into consecutive VGPRs.
    Dwordx2,
    /// Four consecutive dwords into consecutive VGPRs.
    Dwordx4,
}

/// Width of a MUBUF store in the narrowed synthetic ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferStoreWidth {
    /// Replace only the low byte of the lane output word.
    Byte,
    /// Replace only the low halfword of the lane output word.
    Short,
    /// Replace the whole lane output word.
    Dword,
    /// Replace two consecutive lane output words.
    Dwordx2,
    /// Replace four consecutive lane output words.
    Dwordx4,
}

// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17
