// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent CPU execution of the synthetic gfx1030 fixture subset, reference sampling, and host-side references for depth-tested rendering, indexed draws and blending.

pub mod blend;
pub mod depth;
pub mod graphics;
pub mod guest_compute;
pub mod indexed;
pub mod raytracing;

pub mod texture_sampling;

use std::fmt;

const MAX_CODE_BYTES: usize = 1024;
const MAX_INPUT_WORDS: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub struct ReferenceError {
    pub offset: usize,
    pub detail: &'static str,
}

impl fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reference byte {:#x}: {}", self.offset, self.detail)
    }
}

impl std::error::Error for ReferenceError {}

/// Register index or immediate bits. The opcode determines the register bank.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Register(u8),
    Immediate(u32),
}

/// Local Data Share bitwise atomic operation for the reference decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareBitwiseOp {
    And,
    Or,
    Xor,
}

/// Signed or unsigned order used by a reference LDS minimum or maximum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareMinMaxOp {
    MinI32,
    MaxI32,
    MinU32,
    MaxU32,
}

/// Unsigned arithmetic used by an LDS reference atomic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareArithmeticOp {
    Sub,
    Rsub,
    Inc,
    Dec,
}

/// Operation used by an LDS reference exchange or conditional update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareExchangeOp {
    MaskedOr,
    CompareStore,
    CompareStoreF32,
    Exchange,
}

/// Width of a narrow DS (data share / local data share) write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareWriteWidth {
    Byte,
    Halfword,
}

/// Width and extension behavior of a narrow DS (data share / local data share) read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareReadWidth {
    U8,
    I8,
    U16,
    I16,
}

/// Width and extension behavior of a MUBUF load in the synthetic lane-word ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferLoadWidth {
    /// Low byte, zero-extended.
    U8,
    /// Low byte, sign-extended.
    S8,
    /// Low halfword, zero-extended.
    U16,
    /// Low halfword, sign-extended.
    S16,
    /// Whole dword.
    Dword,
    /// Two consecutive dwords into consecutive VGPRs.
    Dwordx2,
    /// Four consecutive dwords into consecutive VGPRs.
    Dwordx4,
}

/// Width of a MUBUF store in the synthetic lane-word ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferStoreWidth {
    /// Low byte only.
    Byte,
    /// Low halfword only.
    Short,
    /// Whole dword.
    Dword,
    /// Two consecutive lane output words.
    Dwordx2,
    /// Four consecutive lane output words.
    Dwordx4,
}

const OUTPUT_POISON: u32 = 0xa5a5_a5a5;

fn load_subword(width: BufferLoadWidth, word: u32) -> u32 {
    match width {
        BufferLoadWidth::U8 => word & 0xff,
        BufferLoadWidth::S8 => {
            let value = word & 0xff;
            if value & 0x80 != 0 {
                value | 0xffff_ff00
            } else {
                value
            }
        }
        BufferLoadWidth::U16 => word & 0xffff,
        BufferLoadWidth::S16 => {
            let value = word & 0xffff;
            if value & 0x8000 != 0 {
                value | 0xffff_0000
            } else {
                value
            }
        }
        BufferLoadWidth::Dword | BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4 => word,
    }
}

fn load_dword_span(width: BufferLoadWidth) -> u8 {
    match width {
        BufferLoadWidth::Dwordx2 => 2,
        BufferLoadWidth::Dwordx4 => 4,
        _ => 1,
    }
}

fn store_subword(width: BufferStoreWidth, old: u32, value: u32) -> u32 {
    match width {
        BufferStoreWidth::Byte => (old & 0xffff_ff00) | (value & 0xff),
        BufferStoreWidth::Short => (old & 0xffff_0000) | (value & 0xffff),
        BufferStoreWidth::Dword | BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => value,
    }
}

fn store_dword_span(width: BufferStoreWidth) -> u8 {
    match width {
        BufferStoreWidth::Dwordx2 => 2,
        BufferStoreWidth::Dwordx4 => 4,
        _ => 1,
    }
}

/// VOP3P per-half source selection and clamp fields (guide 13.3.6 Table 86),
/// decoded independently of the production decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackedSelect {
    /// Low-result-half source selectors: bit 0 SRC0, bit 1 SRC1, bit 2 SRC2.
    pub low: u8,
    /// High-result-half source selectors: bit 0 SRC0, bit 1 SRC1, bit 2 SRC2.
    pub high: u8,
    /// Saturate integer lanes, or clamp binary16 lanes to [0.0, 1.0].
    pub clamp: bool,
}

/// Width and signedness of a SCRATCH private-memory load.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScratchLoadKind {
    U8,
    S8,
    U16,
    S16,
    Dword,
    Dwordx2,
    Dwordx3,
    Dwordx4,
}

impl ScratchLoadKind {
    fn span(self) -> u8 {
        match self {
            Self::Dwordx2 => 2,
            Self::Dwordx3 => 3,
            Self::Dwordx4 => 4,
            _ => 1,
        }
    }

    fn bytes(self) -> u64 {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::U16 | Self::S16 => 2,
            Self::Dword => 4,
            Self::Dwordx2 => 8,
            Self::Dwordx3 => 12,
            Self::Dwordx4 => 16,
        }
    }

    fn dword_components(self) -> bool {
        matches!(
            self,
            Self::Dword | Self::Dwordx2 | Self::Dwordx3 | Self::Dwordx4
        )
    }
}

/// Width of a SCRATCH private-memory store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScratchStoreKind {
    Byte,
    Short,
    Dword,
    Dwordx2,
    Dwordx3,
    Dwordx4,
}

impl ScratchStoreKind {
    fn span(self) -> u8 {
        match self {
            Self::Dwordx2 => 2,
            Self::Dwordx3 => 3,
            Self::Dwordx4 => 4,
            _ => 1,
        }
    }

    fn bytes(self) -> u64 {
        match self {
            Self::Byte => 1,
            Self::Short => 2,
            Self::Dword => 4,
            Self::Dwordx2 => 8,
            Self::Dwordx3 => 12,
            Self::Dwordx4 => 16,
        }
    }

    fn dword_components(self) -> bool {
        matches!(
            self,
            Self::Dword | Self::Dwordx2 | Self::Dwordx3 | Self::Dwordx4
        )
    }
}

/// Conversion applied to one typed-buffer memory component.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedBufferConversion {
    /// Bit-preserving 32-bit integer or floating-point payload.
    Identity,
    /// Unsigned normalized 8-bit component.
    Unorm8,
    /// Signed normalized 8-bit component.
    Snorm8,
    /// Unsigned normalized 16-bit component.
    Unorm16,
    /// Signed normalized 16-bit component.
    Snorm16,
}

impl TypedBufferConversion {
    fn bits(self) -> u8 {
        match self {
            Self::Identity => 32,
            Self::Unorm8 | Self::Snorm8 => 8,
            Self::Unorm16 | Self::Snorm16 => 16,
        }
    }
}

// AMD RDNA 2 ISA §§8.1.3–8.1.4 specify normalized data in float VGPRs.
// The bounded Xenora model divides by the largest positive integer code
// and maps the smallest signed code to -1; exact hardware rounding is unknown.
fn load_typed_component(conversion: TypedBufferConversion, raw: u32) -> u32 {
    match conversion {
        TypedBufferConversion::Identity => raw,
        TypedBufferConversion::Unorm8 => (raw as f32 / 255.0).to_bits(),
        TypedBufferConversion::Unorm16 => (raw as f32 / 65535.0).to_bits(),
        TypedBufferConversion::Snorm8 | TypedBufferConversion::Snorm16 => {
            let bits = u32::from(conversion.bits());
            let sign = 1_u32 << (bits - 1);
            let modulus = 1_u32 << bits;
            let signed = if raw & sign != 0 {
                i64::from(raw) - i64::from(modulus)
            } else {
                i64::from(raw)
            };
            let scale = if bits == 8 { 127.0_f32 } else { 32767.0_f32 };
            ((signed as f32 / scale).max(-1.0)).to_bits()
        }
    }
}

// Xenora's synthetic conversion clamps infinities with finite endpoints,
// maps NaNs to zero, and rounds the binary32 product to nearest even. SNORM
// uses the canonical negative endpoint -max; the guide does not pin these details.
fn store_typed_component(conversion: TypedBufferConversion, bits: u32) -> u32 {
    let value = f32::from_bits(bits);
    match conversion {
        TypedBufferConversion::Identity => bits,
        TypedBufferConversion::Unorm8 | TypedBufferConversion::Unorm16 => {
            let max = if conversion == TypedBufferConversion::Unorm8 {
                255.0_f32
            } else {
                65535.0_f32
            };
            if value.is_nan() || value <= 0.0 {
                0
            } else if value >= 1.0 {
                max as u32
            } else {
                (value * max).round_ties_even() as u32
            }
        }
        TypedBufferConversion::Snorm8 | TypedBufferConversion::Snorm16 => {
            if value.is_nan() {
                return 0;
            }
            let scale = if conversion == TypedBufferConversion::Snorm8 {
                127.0_f32
            } else {
                32767.0_f32
            };
            let mask = (1_u32 << u32::from(conversion.bits())) - 1;
            ((value.clamp(-1.0, 1.0) * scale).round_ties_even() as i32 as u32) & mask
        }
    }
}

/// Export target of a graphics shader in the bounded reference subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphicsExportTarget {
    RenderTarget { index: u8, done: bool },
    Depth { done: bool },
    Position0,
    Parameter(u8),
    Null,
}

/// First or second phase of the paired RDNA interpolation instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphicsInterpolationPhase {
    First,
    Second,
}

/// Operations decoded independently by the reference interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    /// Graphics export of four consecutive VGPRs.
    GraphicsExport {
        target: GraphicsExportTarget,
        sources: [u8; 4],
    },
    /// One RDNA interpolation phase. Graphics reference execution treats a
    /// matching P1/P2 pair as one center-perspective attribute evaluation.
    GraphicsInterpolate {
        phase: GraphicsInterpolationPhase,
        dst: u8,
        coordinate: u8,
        attribute: u8,
        component: u8,
    },
    Load {
        data: u8,
        index: u8,
        resource: u8,
        width: BufferLoadWidth,
    },
    Store {
        data: u8,
        index: u8,
        resource: u8,
        width: BufferStoreWidth,
    },
    /// Non-D16 typed-buffer load in the tightly packed, whole-dword subset.
    /// The register index is a record index scaled by `memory_words`.
    TypedLoad {
        data: u8,
        index: u8,
        resource: u8,
        components: u8,
        memory_words: u8,
        conversion: TypedBufferConversion,
    },
    /// Non-D16 typed-buffer store in the tightly packed, whole-dword subset.
    TypedStore {
        data: u8,
        index: u8,
        resource: u8,
        components: u8,
        memory_words: u8,
        conversion: TypedBufferConversion,
    },
    AtomicAdd {
        data: u8,
        index: u8,
        resource: u8,
        returning: bool,
    },
    AtomicCmpSwap {
        data: u8,
        index: u8,
        resource: u8,
        returning: bool,
    },
    /// FLAT or GLOBAL read of `dwords` consecutive dwords through the per-lane
    /// 64-bit address pair `addr` into consecutive VGPRs from `data`.
    FlatLoad {
        data: u8,
        addr: u8,
        dwords: u8,
    },
    /// FLAT or GLOBAL write of `dwords` consecutive dwords through the
    /// per-lane 64-bit address pair `addr` from consecutive VGPRs.
    FlatStore {
        data: u8,
        addr: u8,
        dwords: u8,
    },
    /// SCRATCH read at the per-lane 32-bit private-memory byte offset in `addr`.
    ScratchLoad {
        data: u8,
        addr: u8,
        kind: ScratchLoadKind,
        imm: i16,
    },
    /// SCRATCH write at the per-lane 32-bit private-memory byte offset in `addr`.
    ScratchStore {
        data: u8,
        addr: u8,
        kind: ScratchStoreKind,
        imm: i16,
    },
    WaitRead,
    WaitWrite,
    /// SMEM `S_BUFFER_LOAD_DWORD`, `_X2` and `_X4` into consecutive SGPRs.
    ScalarLoad {
        data: u8,
        resource: u8,
        offset: u32,
        register: Option<u8>,
        dwords: u8,
    },
    WaitScalar,
    Move(u8, Source),
    Add(u8, u8, u8),
    ScalarMove(u8, Source),
    /// SOP1 unary operation writing an SGPR (s0-s105), and SCC for some.
    ScalarUnary(ScalarUnary, u8, Source),
    /// VOP1 move of a normal SGPR or `vcc_lo` (106) into a VGPR.
    MoveScalar(u8, u8),
    /// VOPC 32-bit integer compare writing the Wave32 mask to `vcc_lo`.
    Compare(Comparison, CompareSource, u8),
    GraphicsCompareExec(Comparison, CompareWidth, CompareSource, u8),
    /// VOP3A compare writing a Wave32 mask to SDST. `abs` and `neg` carry the
    /// binary32 input modifier bits for SRC0/SRC1 in bits 0 and 1; integer
    /// forms require both masks to be zero.
    CompareVop3 {
        dst: u8,
        comparison: Comparison,
        width: CompareWidth,
        src0: CompareSource,
        src1: u8,
        abs: u8,
        neg: u8,
    },
    /// VOPC 16- or 64-bit integer compare writing the Wave32 mask to
    /// `vcc_lo`. For 64-bit forms a `Vector` or `Scalar` source and VSRC1 name
    /// the low register of a pair.
    WideCompare(Comparison, CompareWidth, CompareSource, u8),
    /// SOP2 operation writing an SGPR and SCC.
    Scalar(ScalarAlu, u8, Source, Source),
    /// SOPC `s_cmp_eq_{i32,u32}` (opcodes 0 and 6, identical per guide 12.4).
    CompareEqual(Source, Source),
    /// The other SOPC 32-bit integer compares (opcodes 1-5 and 7-11), writing
    /// only SCC: LG, GT, GE, LT, LE, signed for 1-5, unsigned for 7-11.
    ScalarCompare(Comparison, Source, Source),
    /// SOPC 64-bit unsigned equality compares (`s_cmp_{eq,lg}_u64`).
    ScalarCompare64 {
        not_equal: bool,
        src0: u8,
        src1: u8,
    },
    /// SOPC 32- or 64-bit bit tests (`s_bitcmp{0,1}_b{32,64}`).
    ScalarBitTest {
        expected_bit: bool,
        wide: bool,
        src0: u8,
        src1: u8,
    },
    /// SOPK operation on SGPR `SDST` (s0-s105) and the raw SIMM16.
    ScalarImmediate(ScalarImmediate, u8, u16),
    Branch {
        target: usize,
        condition: BranchCondition,
    },
    Vector(VectorAlu, u8, u8, u8),
    /// Native VOP3 three-input integer form: VDST and three VGPR sources.
    VectorIntegerTernary(VectorIntegerTernary, u8, u8, u8, u8),
    /// VOP2 32-bit integer form: VDST, SRC0 (VGPR, SGPR, `vcc_lo`, inline
    /// integer or literal) and VSRC1, with implicit VCC for select/carry forms.
    VectorInteger(VectorInteger, u8, CompareSource, u8),
    /// VOP2 binary32 form: VDST, SRC0 (VGPR, SGPR, `vcc_lo` or literal; no
    /// integer inline constant) and VSRC1. Writes neither VCC nor SCC.
    VectorFloat(VectorFloat, u8, CompareSource, u8),
    /// A VOP2 binary16 form: destination, general SRC0 and VSRC1.
    VectorF16(VectorF16, u8, CompareSource, u8),
    /// A VOP3 binary16 form with default modifiers: destination, SRC0, SRC1.
    VectorF16Vop3(VectorF16, u8, CompareSource, CompareSource),
    /// A VOP3 three-source binary16 reduction.
    VectorF16TernaryVop3(
        VectorF16Triple,
        u8,
        CompareSource,
        CompareSource,
        CompareSource,
    ),
    /// A VOP3 bitwise pack of two binary16 low halves into one dword.
    VectorPackF16Vop3(u8, CompareSource, CompareSource),
    /// A VOP3 binary16 multiply by a power-of-two exponent.
    VectorLdexpF16Vop3(u8, CompareSource, CompareSource),
    /// VOP3 binary32 form: VDST, two narrowed float sources (VGPR, SGPR,
    /// `vcc_lo` or literal) and per-source ABS/NEG modifiers.
    VectorFloatVop3(VectorFloat, u8, CompareSource, CompareSource, u8, u8),
    /// VOP3 three-input binary32 form with per-source ABS/NEG modifiers.
    VectorTernaryVop3(u8, CompareSource, CompareSource, CompareSource, u8, u8),
    /// VOP3P packed 16-bit form on two VGPR sources.
    Packed(PackedAlu, u8, u8, u8, PackedSelect),
    /// VOP3P packed 16-bit multiply-add on three VGPR sources. The signed and
    /// unsigned forms produce the same dword bits, so one variant covers both.
    PackedMad(PackedAlu, u8, u8, u8, u8, PackedSelect),
    /// VOP3P integer dot product: pairwise lane products of two dwords summed
    /// with the 32-bit accumulator in the third (guide 12.10, pages 164-165).
    PackedDot(PackedDot, u8, u8, u8, u8),
    /// VOP3P packed binary16 form on two VGPR sources, with the low-half and
    /// high-half negate masks.
    PackedF16(PackedF16, u8, u8, u8, u8, u8, PackedSelect),
    /// VOP3P packed binary16 fused multiply-add on three VGPR sources.
    PackedF16Fma(u8, u8, u8, u8, u8, u8, PackedSelect),
    /// VOP1 32-bit integer or bit form: VDST and SRC0 (VGPR, SGPR, `vcc_lo`,
    /// inline integer or literal). Writes neither VCC nor SCC.
    VectorUnary(VectorUnary, u8, CompareSource),
    /// PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2, `v_readfirstlane_b32`.
    /// The destination field is an SGPR (s0-s105); it receives the SRC0
    /// value of lane 0 of the wave.
    ReadFirstLane(u8, CompareSource),    /// VOP1 `v_swap_b32` (opcode 101): exchanges VDST and the SRC0 VGPR.
    Swap(u8, u8),
    /// DS indexed dword write. `offset` is the combined byte offset.
    DataShareWrite {
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS gather using a raw 16-bit swizzle control word.
    DataShareSwizzle {
        dst: u8,
        data: u8,
        pattern: u16,
    },
    /// DS gather or scatter among lanes in the current wave.
    DataSharePermute {
        dst: u8,
        addr: u8,
        data0: u8,
        offset: u16,
        scatter: bool,
    },
    /// Store a dword to the lane's implicit ADDTID address.
    DataShareWriteAddTid {
        data0: u8,
        offset: u16,
    },
    /// Load a dword from the lane's implicit ADDTID address.
    DataShareReadAddTid {
        dst: u8,
        offset: u16,
    },
    /// DS indexed narrow write. `offset` is the combined byte offset.
    DataShareWriteNarrow {
        addr: u8,
        data0: u8,
        offset: u16,
        width: DataShareWriteWidth,
    },
    /// Store the byte or halfword starting at DATA0 bit 16.
    DataShareWriteD16High {
        addr: u8,
        data0: u8,
        offset: u16,
        width: DataShareWriteWidth,
    },
    /// DS indexed pair of dword writes at two byte offsets scaled by four.
    DataShareWriteWide {
        addr: u8,
        data0: u8,
        offset: u16,
        dwords: u8,
    },
    DataShareReadWide {
        dst: u8,
        addr: u8,
        offset: u16,
        dwords: u8,
    },
    DataShareWrite2Wide {
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride_bytes: u16,
    },
    DataShareRead2Wide {
        dst: u8,
        addr: u8,
        offset0: u8,
        offset1: u8,
        stride_bytes: u16,
    },
    DataShareWrite2 {
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride_bytes: u16,
    },
    /// DS indexed narrow read.
    DataShareReadNarrow {
        dst: u8,
        addr: u8,
        offset: u16,
        width: DataShareReadWidth,
    },
    /// Read into one half of VDST, preserving the other half.
    DataShareReadD16 {
        dst: u8,
        addr: u8,
        offset: u16,
        width: DataShareReadWidth,
        high: bool,
    },
    /// DS indexed dword read.
    DataShareRead {
        dst: u8,
        addr: u8,
        offset: u16,
    },
    /// DS indexed pair of dword reads into consecutive VGPRs.
    DataShareAtomicExchange2 {
        dst: u8,
        addr: u8,
        data0: u8,
        data1: u8,
        offset0: u8,
        offset1: u8,
        stride_bytes: u16,
    },
    DataShareRead2 {
        dst: u8,
        addr: u8,
        offset0: u8,
        offset1: u8,
        stride_bytes: u16,
    },
    /// DS indexed wrapping unsigned add without a return value.
    DataShareAtomicAdd {
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// DS indexed wrapping unsigned add returning the previous memory value.
    /// Binary32 addition, with an optional return of the original LDS word.
    DataShareAtomicAddF32 {
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    DataShareAtomicBitwise {
        op: DataShareBitwiseOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    DataShareAtomicMinMax {
        op: DataShareMinMaxOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    DataShareAtomicArithmetic {
        op: DataShareArithmeticOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    DataShareAtomicExchange {
        op: DataShareExchangeOp,
        dst: Option<u8>,
        addr: u8,
        data0: u8,
        data1: Option<u8>,
        offset: u16,
    },
    DataShareAtomicAddReturn {
        dst: u8,
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// Threadgroup barrier; a no-op in the production one-wave workgroup model.
    Barrier,
    /// MIMG 2D typed image load (IMAGE_LOAD or IMAGE_LOAD_MIP) writing one
    /// VGPR per DMASK-selected component; `explicit_mip` reads the integer mip
    /// from `coord + 2` instead of the descriptor base level.
    ImageLoad {
        dst: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D resource-information query writing width, height, depth and
    /// mip count to four consecutive VGPRs. Out-of-range mip selections read
    /// zero under Xenora's bounded contract.
    ImageGetResInfo {
        dst: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
    },
    /// MIMG 2D typed image store reading one VGPR per DMASK-selected component.
    ImageStore {
        data: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D image sample (IMAGE_SAMPLE_LZ, IMAGE_SAMPLE_L or bounded
    /// IMAGE_SAMPLE_B) writing one VGPR per DMASK-selected component;
    /// `explicit_lod` reads the LOD from the address tuple instead of level zero.
    ImageSample {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
        explicit_lod: bool,
        /// Whether the explicit level is the leading instruction bias of IMAGE_SAMPLE_B.
        biased: bool,
    },
    /// MIMG 2D image sample with explicit derivatives. The bounded Xenora
    /// contract derives an exact integer mip from the maximum scaled
    /// derivative component.
    ImageSampleD {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    /// MIMG 2D single-component gather of the four texels in a bilinear 2x2
    /// MIMG 2D single-component gather of the four texels in a bilinear 2x2
    /// footprint. DMASK must contain exactly one component bit; the four
    /// results always occupy dst..dst+3 in Xenora's documented gather order.
    ImageGather4 {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    ImageSampleGraphics {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
        dimension: u8,
        opcode: u8,
    },
    ImageGetResInfoGraphics {
        dst: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
        dimension: u8,
    },
    End,
}

/// Relation and operand interpretation of a VOPC integer compare.
///
/// AMD RDNA 2 ISA guide section 12.9, Tables 59 and 61: opcode 128 + offset
/// for signed and 192 + offset for unsigned 32-bit operands, with offsets
/// F 0, LT 1, EQ 2, LE 3, GT 4, NE 5, GE 6, T 7.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Comparison {
    /// Opcode offset 0-7 within the 32-bit integer group.
    pub offset: u8,
    /// Whether the operands are two's-complement integers.
    pub signed: bool,
}

impl Comparison {
    /// The per-lane result for 32-bit operands.
    fn holds(self, s0: u32, s1: u32) -> bool {
        self.holds_at(CompareWidth::Word, u64::from(s0), u64::from(s1))
    }

    /// The per-lane result, from an exact comparison of the operands widened
    /// from their low `width` bits; higher bits are ignored.
    fn holds_at(self, width: CompareWidth, s0: u64, s1: u64) -> bool {
        if width == CompareWidth::Binary32 {
            return self.holds_binary32(f32::from_bits(s0 as u32), f32::from_bits(s1 as u32));
        }
        let widen = |bits: u64| -> i128 {
            match (width, self.signed) {
                (CompareWidth::Half, true) => i128::from(bits as u16 as i16),
                (CompareWidth::Half, false) => i128::from(bits as u16),
                (CompareWidth::Word, true) => i128::from(bits as u32 as i32),
                (CompareWidth::Word, false) => i128::from(bits as u32),
                (CompareWidth::Double, true) => i128::from(bits as i64),
                (CompareWidth::Double, false) => i128::from(bits),
                (CompareWidth::Binary32, _) => unreachable!("compared as binary32 above"),
            }
        };
        let (s0, s1) = (widen(s0), widen(s1));
        match self.offset {
            // Table 61: V_CMP_F_{I,U}{32,64} `D[threadId] = 0`.
            0 => false,
            1 => s0 < s1,
            2 => s0 == s1,
            3 => s0 <= s1,
            4 => s0 > s1,
            5 => s0 != s1,
            6 => s0 >= s1,
            // Table 61: V_CMP_T_{I,U}{32,64} `D[threadId] = 1`.
            _ => true,
        }
    }
}

impl Comparison {
    /// Guide 12.9 Table 61 (pages 152-153), `V_CMP_*_F32` offsets 0-15, as
    /// IEEE 754 comparisons: a NaN (quiet or signalling) is unordered with
    /// everything, +0 equals -0, and subnormals keep their value (MODE input
    /// denormals allowed). U uses the per-opcode table, not the summary table.
    // Written as the guide's lines: on a NaN, `S0 <> S1` is not `S0 != S1` and
    // each N* negation is not the complementary relation, so the lints'
    // suggested rewrites would change the result.
    #[allow(
        clippy::double_comparisons,
        clippy::neg_cmp_op_on_partial_ord,
        clippy::nonminimal_bool
    )]
    fn holds_binary32(self, s0: f32, s1: f32) -> bool {
        let unordered = s0.is_nan() || s1.is_nan();
        match self.offset {
            0 => false,
            1 => s0 < s1,
            2 => s0 == s1,
            3 => s0 <= s1,
            4 => s0 > s1,
            // LG: `S0 <> S1`, less or greater.
            5 => s0 < s1 || s0 > s1,
            6 => s0 >= s1,
            7 => !unordered,
            8 => unordered,
            9 => !(s0 >= s1),
            10 => !(s0 < s1 || s0 > s1),
            11 => !(s0 > s1),
            12 => !(s0 <= s1),
            13 => !(s0 == s1),
            14 => !(s0 < s1),
            // V_CMP_TRU_F32: `D[threadId] = 1`.
            _ => true,
        }
    }
}

/// Packed 16-bit operation of the VOP3P first batch (guide 12.10, printed
/// pages 162-164). Each variant works on the two 16-bit halves of a dword.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackedAlu {
    AddU16,
    AddI16,
    SubU16,
    SubI16,
    MultiplyLowU16,
    MultiplyAddI16,
    MultiplyAddU16,
    MinU16,
    MinI16,
    MaxU16,
    MaxI16,
    ShiftLeftB16,
    ShiftRightB16,
    ArithmeticShiftRightI16,
}

impl PackedAlu {
    /// One 16-bit lane of a dword, selected by the VOP3P OP_SEL bit.
    fn selected_half(value: u32, high: bool) -> u16 {
        if high {
            (value >> 16) as u16
        } else {
            value as u16
        }
    }

    /// Packs the low and high half results back into a dword.
    fn pack(halves: [u16; 2]) -> u32 {
        u32::from(halves[0]) | (u32::from(halves[1]) << 16)
    }

    /// Signed 16-bit saturation for CLAMP.
    fn saturate_i16(value: i32) -> u16 {
        value.clamp(-32768, 32767) as i16 as u16
    }

    /// Unsigned 16-bit saturation for CLAMP.
    fn saturate_u16(value: i64) -> u16 {
        value.clamp(0, 65535) as u16
    }

    /// One selected lane result, including the CLAMP saturation the forms that
    /// accept it declare (guide 6.5, printed page 48).
    fn lane(self, a: u16, b: u16, clamp: bool) -> u16 {
        match (self, clamp) {
            (Self::AddI16, true) => Self::saturate_i16(i32::from(a as i16) + i32::from(b as i16)),
            (Self::AddU16, true) => Self::saturate_u16(i64::from(a) + i64::from(b)),
            (Self::SubI16, true) => Self::saturate_i16(i32::from(a as i16) - i32::from(b as i16)),
            (Self::SubU16, true) => Self::saturate_u16(i64::from(a) - i64::from(b)),
            (Self::AddI16, false) => a.wrapping_add(b),
            (Self::AddU16, false) => a.wrapping_add(b),
            (Self::SubI16, false) => a.wrapping_sub(b),
            (Self::SubU16, false) => a.wrapping_sub(b),
            (Self::MultiplyLowU16, _) => a.wrapping_mul(b),
            (Self::MinU16, _) => a.min(b),
            (Self::MaxU16, _) => a.max(b),
            (Self::MinI16, _) => {
                if (a as i16) < (b as i16) {
                    a
                } else {
                    b
                }
            }
            (Self::MaxI16, _) => {
                if (a as i16) >= (b as i16) {
                    a
                } else {
                    b
                }
            }
            (Self::ShiftLeftB16, _) => (u32::from(b).wrapping_shl(u32::from(a & 0xf))) as u16,
            (Self::ShiftRightB16, _) => b >> (a & 0xf),
            (Self::ArithmeticShiftRightI16, _) => (i32::from(b as i16) >> (a & 0xf)) as u16,
            (Self::MultiplyAddI16 | Self::MultiplyAddU16, _) => {
                unreachable!("the multiply-add forms have a third source")
            }
        }
    }

    /// The per-half result of a two-source form, honouring OP_SEL/OP_SEL_HI.
    fn apply(self, first: u32, second: u32, select: PackedSelect) -> u32 {
        let at = |half: usize| {
            let mask = if half == 0 { select.low } else { select.high };
            let a = Self::selected_half(first, mask & 1 != 0);
            let b = Self::selected_half(second, (mask >> 1) & 1 != 0);
            self.lane(a, b, select.clamp)
        };
        Self::pack([at(0), at(1)])
    }

    /// The per-half signed or unsigned multiply-add, honouring OP_SEL.
    fn multiply_add(
        first: u32,
        second: u32,
        third: u32,
        signed: bool,
        select: PackedSelect,
    ) -> u32 {
        let at = |half: usize| {
            let mask = if half == 0 { select.low } else { select.high };
            let a = Self::selected_half(first, mask & 1 != 0);
            let b = Self::selected_half(second, (mask >> 1) & 1 != 0);
            let c = Self::selected_half(third, (mask >> 2) & 1 != 0);
            if select.clamp {
                if signed {
                    Self::saturate_i16(
                        i32::from(a as i16) * i32::from(b as i16) + i32::from(c as i16),
                    )
                } else {
                    Self::saturate_u16(i64::from(a) * i64::from(b) + i64::from(c))
                }
            } else {
                a.wrapping_mul(b).wrapping_add(c)
            }
        };
        Self::pack([at(0), at(1)])
    }
}

/// Integer dot product of the VOP3P family (guide 12.10, printed pages
/// 164-165): two, four or eight lane products summed with a 32-bit accumulator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackedDot {
    Dot2I16,
    Dot2U16,
    Dot4I8,
    Dot4U8,
    Dot8I4,
    Dot8U4,
}

impl PackedDot {
    /// The per-lane width, lane count and signedness of the product terms.
    fn lanes(self) -> (u32, u32, bool) {
        match self {
            Self::Dot2I16 => (16, 2, true),
            Self::Dot2U16 => (16, 2, false),
            Self::Dot4I8 => (8, 4, true),
            Self::Dot4U8 => (8, 4, false),
            Self::Dot8I4 => (4, 8, true),
            Self::Dot8U4 => (4, 8, false),
        }
    }

    /// Two's-complement sign extension of the low `bits` of a lane.
    fn sign_extend(value: u32, bits: u32) -> u32 {
        let shift = 32 - bits;
        ((value << shift) as i32 >> shift) as u32
    }

    /// The exact dot product, reduced modulo 2^32: the lane products are
    /// multiplied and added as wrapping `u32` values, which keeps the low 32
    /// bits of every signed or unsigned sum (two's-complement arithmetic).
    fn apply(self, first: u32, second: u32, third: u32) -> u32 {
        let (bits, lanes, signed) = self.lanes();
        let mask = (1u32 << bits) - 1;
        let mut sum = third;
        for lane in 0..lanes {
            let shift = bits * lane;
            let mut a = (first >> shift) & mask;
            let mut b = (second >> shift) & mask;
            if signed {
                a = Self::sign_extend(a, bits);
                b = Self::sign_extend(b, bits);
            }
            sum = sum.wrapping_add(a.wrapping_mul(b));
        }
        sum
    }
}

/// Packed binary16 operation of the VOP3P family (guide 12.10, printed page
/// 164). The pinned mode is round-to-nearest-even with input and output
/// denormals allowed (guide 6.4, printed page 47).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackedF16 {
    Add,
    Mul,
    Min,
    Max,
    Fma,
}

/// One binary16 operand: sign, exact magnitude and the exponent of the
/// magnitude's least significant bit.
#[derive(Clone, Copy, Debug)]
struct Half {
    sign: bool,
    mag: u64,
    exp: i32,
    class: HalfClass,
    bits: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HalfClass {
    Zero,
    Finite,
    Inf,
    Nan,
}

impl Half {
    fn parse(bits: u16) -> Self {
        let sign = bits & 0x8000 != 0;
        let raw_exp = i32::from((bits >> 10) & 0x1f);
        let fraction = u64::from(bits & 0x3ff);
        let (mag, exp, class) = match (raw_exp, fraction) {
            (31, 0) => (0, 0, HalfClass::Inf),
            (31, _) => (0, 0, HalfClass::Nan),
            (0, 0) => (0, 0, HalfClass::Zero),
            (0, _) => (fraction, -24, HalfClass::Finite),
            _ => (1024 + fraction, raw_exp - 25, HalfClass::Finite),
        };
        Self {
            sign,
            mag,
            exp,
            class,
            bits,
        }
    }
}

fn f16_msb(mag: u64) -> i32 {
    63 - mag.leading_zeros() as i32
}

/// Rounds `sign * mag * 2^exp` to binary16 with round-to-nearest-even.
fn f16_round(sign: bool, mag: u64, exp: i32) -> u16 {
    let s = if sign { 0x8000u16 } else { 0 };
    if mag == 0 {
        return s;
    }
    let h = f16_msb(mag);
    let mut e = exp + h;
    if e > 15 {
        return s | 0x7c00;
    }
    if e >= -14 {
        let drop = h - 10;
        let mut mant;
        if drop > 0 {
            let d = drop as u32;
            mant = mag >> d;
            let rem = mag & ((1u64 << d) - 1);
            let half = 1u64 << (d - 1);
            if rem > half || (rem == half && mant & 1 == 1) {
                mant += 1;
            }
        } else {
            mant = mag << ((-drop) as u32);
        }
        if mant == 0x800 {
            mant = 0x400;
            e += 1;
        }
        if e > 15 {
            return s | 0x7c00;
        }
        return s | (((e + 15) as u16) << 10) | ((mant & 0x3ff) as u16);
    }
    let shift = exp + 24;
    let value;
    if shift >= 0 {
        value = mag << (shift as u32);
    } else {
        let d = (-shift) as u32;
        if d >= 64 {
            value = 0;
        } else {
            let mut v = mag >> d;
            let rem = mag & ((1u64 << d) - 1);
            let half = 1u64 << (d - 1);
            if rem > half || (rem == half && v & 1 == 1) {
                v += 1;
            }
            value = v;
        }
    }
    if value > 1023 {
        return s | 0x0400;
    }
    s | (value as u16)
}

fn f16_add_parts(a: Half, b: Half) -> Option<u16> {
    if a.class == HalfClass::Nan
        || b.class == HalfClass::Nan
        || a.class == HalfClass::Inf && b.class == HalfClass::Inf && a.sign != b.sign
    {
        return None;
    }
    if a.class == HalfClass::Inf {
        return Some(if a.sign { 0xfc00 } else { 0x7c00 });
    }
    if b.class == HalfClass::Inf {
        return Some(if b.sign { 0xfc00 } else { 0x7c00 });
    }
    if a.class == HalfClass::Zero && b.class == HalfClass::Zero {
        return Some(if a.sign && b.sign { 0x8000 } else { 0 });
    }
    if a.class == HalfClass::Zero {
        return Some(b.bits);
    }
    if b.class == HalfClass::Zero {
        return Some(a.bits);
    }
    let e = a.exp.min(b.exp);
    let ma = a.mag << (a.exp - e) as u32;
    let mb = b.mag << (b.exp - e) as u32;
    if a.sign == b.sign {
        Some(f16_round(a.sign, ma + mb, e))
    } else if ma == mb {
        Some(0)
    } else if ma > mb {
        Some(f16_round(a.sign, ma - mb, e))
    } else {
        Some(f16_round(b.sign, mb - ma, e))
    }
}

fn f16_mul_parts(a: Half, b: Half) -> Option<u16> {
    if a.class == HalfClass::Nan || b.class == HalfClass::Nan {
        return None;
    }
    let sign = a.sign != b.sign;
    if a.class == HalfClass::Inf || b.class == HalfClass::Inf {
        if a.class == HalfClass::Zero || b.class == HalfClass::Zero {
            return None;
        }
        return Some(if sign { 0xfc00 } else { 0x7c00 });
    }
    if a.class == HalfClass::Zero || b.class == HalfClass::Zero {
        return Some(if sign { 0x8000 } else { 0 });
    }
    Some(f16_round(sign, a.mag * b.mag, a.exp + b.exp))
}

fn f16_fma_parts(a: Half, b: Half, c: Half) -> Option<u16> {
    if a.class == HalfClass::Nan || b.class == HalfClass::Nan || c.class == HalfClass::Nan {
        return None;
    }
    let product_sign = a.sign != b.sign;
    if a.class == HalfClass::Inf || b.class == HalfClass::Inf {
        if a.class == HalfClass::Zero || b.class == HalfClass::Zero {
            return None;
        }
        if c.class == HalfClass::Inf && c.sign != product_sign {
            return None;
        }
        return Some(if product_sign { 0xfc00 } else { 0x7c00 });
    }
    if c.class == HalfClass::Inf {
        return Some(if c.sign { 0xfc00 } else { 0x7c00 });
    }
    if a.class == HalfClass::Zero || b.class == HalfClass::Zero {
        let product_zero = Half {
            sign: product_sign,
            mag: 0,
            exp: 0,
            class: HalfClass::Zero,
            bits: if product_sign { 0x8000 } else { 0 },
        };
        return f16_add_parts(product_zero, c);
    }
    let product_mag = a.mag * b.mag;
    let product_exp = a.exp + b.exp;
    if c.class == HalfClass::Zero {
        return Some(f16_round(product_sign, product_mag, product_exp));
    }
    let e = product_exp.min(c.exp);
    let pm = product_mag << (product_exp - e) as u32;
    let cm = c.mag << (c.exp - e) as u32;
    if product_sign == c.sign {
        Some(f16_round(product_sign, pm + cm, e))
    } else if pm == cm {
        Some(0)
    } else if pm > cm {
        Some(f16_round(product_sign, pm - cm, e))
    } else {
        Some(f16_round(c.sign, cm - pm, e))
    }
}

/// Magnitude ordering of two non-NaN binary16 values.
fn f16_mag_less(a: &Half, b: &Half) -> bool {
    if a.class == HalfClass::Inf {
        return false;
    }
    if b.class == HalfClass::Inf {
        return true;
    }
    if a.class == HalfClass::Zero || b.class == HalfClass::Zero {
        return a.mag < b.mag;
    }
    if a.exp == b.exp {
        return a.mag < b.mag;
    }
    if a.exp > b.exp {
        (a.mag << (a.exp - b.exp) as u32) < b.mag
    } else {
        a.mag < (b.mag << (b.exp - a.exp) as u32)
    }
}

fn f16_less(a: &Half, b: &Half) -> bool {
    if a.class == HalfClass::Zero && b.class == HalfClass::Zero {
        return false;
    }
    if a.sign != b.sign {
        return a.sign;
    }
    if a.sign {
        f16_mag_less(b, a)
    } else {
        f16_mag_less(a, b)
    }
}

fn f16_min_parts(a: Half, b: Half) -> Option<u16> {
    if a.class == HalfClass::Nan || b.class == HalfClass::Nan {
        return None;
    }
    if a.class == HalfClass::Zero && b.class == HalfClass::Zero {
        return Some(a.bits | b.bits);
    }
    Some(if f16_less(&a, &b) { a.bits } else { b.bits })
}

fn f16_max_parts(a: Half, b: Half) -> Option<u16> {
    if a.class == HalfClass::Nan || b.class == HalfClass::Nan {
        return None;
    }
    if a.class == HalfClass::Zero && b.class == HalfClass::Zero {
        return Some(a.bits & b.bits);
    }
    Some(if f16_less(&a, &b) { b.bits } else { a.bits })
}

fn f16_negate(bits: u16, negate: bool) -> u16 {
    if negate { bits ^ 0x8000 } else { bits }
}

impl PackedF16 {
    /// Clamp a binary16 result to [0.0, 1.0] through the guide MIN/MAX rules
    /// (guide 6.5, printed page 48), which also canonicalize a -0 result to +0
    /// at the lower bound.
    fn clamp01(bits: u16) -> Option<u16> {
        let raised = f16_max_parts(Half::parse(0x0000), Half::parse(bits))?;
        f16_min_parts(Half::parse(0x3c00), Half::parse(raised))
    }

    fn selected_half(value: u32, high: bool) -> u16 {
        if high {
            (value >> 16) as u16
        } else {
            value as u16
        }
    }

    /// The exact binary16 result of both lanes, with OP_SEL/OP_SEL_HI selection,
    /// the per-half negate masks and the [0.0, 1.0] CLAMP when set. `None` when
    /// a NaN operand or a NaN result is outside the verified domain.
    fn apply(
        self,
        first: u32,
        second: u32,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    ) -> Option<u32> {
        let mut result = 0u32;
        for half in 0..2u32 {
            let shift = 16 * half;
            let mask = if half == 0 { select.low } else { select.high };
            let neg = if half == 0 { low_neg } else { high_neg };
            let a = f16_negate(Self::selected_half(first, mask & 1 != 0), neg & 1 != 0);
            let b = f16_negate(
                Self::selected_half(second, (mask >> 1) & 1 != 0),
                neg & 2 != 0,
            );
            let (a, b) = (Half::parse(a), Half::parse(b));
            let mut value = match self {
                Self::Add => f16_add_parts(a, b),
                Self::Mul => f16_mul_parts(a, b),
                Self::Min => f16_min_parts(a, b),
                Self::Max => f16_max_parts(a, b),
                Self::Fma => unreachable!("the fused multiply-add has three sources"),
            }?;
            if select.clamp {
                value = Self::clamp01(value)?;
            }
            result |= u32::from(value) << shift;
        }
        Some(result)
    }

    /// The exact fused multiply-add result of both lanes with selection,
    /// negation and clamp.
    fn apply_fma(
        first: u32,
        second: u32,
        third: u32,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    ) -> Option<u32> {
        let mut result = 0u32;
        for half in 0..2u32 {
            let shift = 16 * half;
            let mask = if half == 0 { select.low } else { select.high };
            let neg = if half == 0 { low_neg } else { high_neg };
            let a = f16_negate(Self::selected_half(first, mask & 1 != 0), neg & 1 != 0);
            let b = f16_negate(
                Self::selected_half(second, (mask >> 1) & 1 != 0),
                neg & 2 != 0,
            );
            let c = f16_negate(
                Self::selected_half(third, (mask >> 2) & 1 != 0),
                neg & 4 != 0,
            );
            let mut value = f16_fma_parts(Half::parse(a), Half::parse(b), Half::parse(c))?;
            if select.clamp {
                value = Self::clamp01(value)?;
            }
            result |= u32::from(value) << shift;
        }
        Some(result)
    }
}

/// Operand width of a VOPC integer compare (guide 6.2: the data size is the
/// one named by the instruction).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareWidth {
    /// `_I16`/`_U16`: bits 15:0 of each 32-bit source (6.2.5 and 6.8: VOPC
    /// selects another half only through SDWA, which is not accepted).
    Half,
    /// `_I32`/`_U32`.
    Word,
    /// `_I64`/`_U64`: register pairs with the low dword in the lower register
    /// (3.6.3 for SGPRs; for VGPRs the guide states it for 64-bit addresses,
    /// 9.1: "ADDR has the LSBs, and ADDR+1 has the MSBs").
    Double,
    /// `_F32` (#786): one 32-bit register read as a binary32 value; the
    /// relation offset is 0-15 and `signed` is unused.
    Binary32,
}

impl CompareWidth {
    /// Guide 12.9 Tables 59-61: the base opcode of each accepted group plus
    /// the relation offset; 16-bit groups have no F (offset 0) or T (7).
    fn from_opcode(opcode: u16) -> Option<(Comparison, Self)> {
        let (base, signed, width) = match opcode {
            128..=135 => (128, true, Self::Word),
            192..=199 => (192, false, Self::Word),
            137..=142 => (136, true, Self::Half),
            169..=174 => (168, false, Self::Half),
            160..=167 => (160, true, Self::Double),
            224..=231 => (224, false, Self::Double),
            0..=15 => (0, false, Self::Binary32),
            _ => return None,
        };
        let offset = (opcode - base) as u8;
        Some((Comparison { offset, signed }, width))
    }
}

/// First source of a VOPC compare or a VOP2 integer form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareSource {
    /// VGPR index.
    Vector(u8),
    /// SGPR index s0-s105, or 106 for `vcc_lo`.
    Scalar(u8),
    /// Inline integer or literal bits.
    Immediate(u32),
}

/// Scalar condition tested by a forward branch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchCondition {
    /// Take the branch unconditionally.
    Always,
    /// Take the branch when SCC is clear.
    SccZero,
    /// Take the branch when the low half of VCC is clear.
    VccZero,
    /// Take the branch when the low half of VCC is nonzero.
    VccNonzero,
    /// Take the branch when the low half of EXEC is clear.
    ExecZero,
    /// Take the branch when the low half of EXEC is nonzero.
    ExecNonzero,
}

/// SOP2 operations decoded by the reference interpreter.
///
/// AMD RDNA 2 XML descriptions: additions store the carry-out in SCC,
/// subtractions the borrow; ADDC/SUBB add or subtract SCC; bitwise
/// operations and shifts set SCC iff the result is nonzero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarAlu {
    Add,
    Subtract,
    AddWithCarry,
    SubtractWithBorrow,
    /// SCC = signed overflow (RDNA 2 ISA guide 12.1).
    AddSigned,
    SubtractSigned,
    And,
    Or,
    Xor,
    /// RDNA 2 ISA guide 12.1: D = S0 & ~S1, SCC = (D != 0).
    AndNot,
    /// D = S0 | ~S1, SCC = (D != 0).
    OrNot,
    /// D = ~(S0 & S1), SCC = (D != 0).
    Nand,
    /// D = ~(S0 | S1), SCC = (D != 0).
    Nor,
    /// D = ~(S0 ^ S1), SCC = (D != 0).
    Xnor,
    /// D = S0 << S1[4:0], SCC = (D != 0).
    ShiftLeft,
    /// D = S0 >> S1[4:0] (logical), SCC = (D != 0).
    ShiftRight,
    /// D = signext(S0) >> S1[4:0], SCC = (D != 0).
    ArithmeticShiftRight,
    /// Guide 12.1: D = (S0 < S1) ? S0 : S1, SCC = (S0 < S1); signed or not.
    Minimum {
        signed: bool,
    },
    /// D = (S0 > S1) ? S0 : S1, SCC = (S0 > S1).
    Maximum {
        signed: bool,
    },
    /// D = SCC ? S0 : S1; reads SCC and leaves it unchanged.
    Select,
    /// D = ((1 << S0[4:0]) - 1) << S1[4:0]; SCC unchanged.
    BitfieldMask,
    /// D = low 32 bits of S0 * S1; SCC unchanged.
    Multiply,
    /// D = (S0 >> S1[4:0]) & ((1 << S1[22:16]) - 1), sign-extended from the
    /// field's top bit when signed (S0 then shifts arithmetically);
    /// SCC = (D != 0).
    BitfieldExtract {
        signed: bool,
    },
    /// D = |S0 - S1| with the 32-bit difference (0x80000000 stays),
    /// SCC = (D != 0).
    AbsoluteDifference,
    /// D = (S0 << N) + S1, SCC = ((S0 << N) + S1 >= 2^32) with N = 1..4.
    ShiftLeftAdd(u8),
    /// D = high 32 bits of S0 * S1; SCC unchanged.
    MultiplyHigh {
        signed: bool,
    },
}

/// SOP1 unary operations decoded by the reference interpreter (RDNA 2 ISA
/// guide 12.3; SCC per Tables 12 and 14).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarUnary {
    /// D = ~S0, SCC = (D != 0).
    Not,
    /// D[31:0] = S0[0:31].
    ReverseBits,
    /// D = number of zero bits, SCC = (D != 0).
    CountZeros,
    /// D = number of one bits, SCC = (D != 0).
    CountOnes,
    /// D = index of the lowest zero bit, or -1.
    FindFirstZero,
    /// D = index of the lowest one bit, or -1.
    FindFirstOne,
    /// D = number of zeros above the highest one bit, or -1 for 0.
    FindLastBit,
    /// D = number of leading bits equal to the sign bit, or -1 for 0 and -1.
    FindLastSignBit,
    /// D = signext(S0[7:0]).
    SignExtendByte,
    /// D = signext(S0[15:0]).
    SignExtendShort,
    /// D = |S0| (0x80000000 stays), SCC = (D != 0).
    Absolute,
    /// 60 `s_and_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 & EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 120).
    AndSaveExec,
    /// 61 `s_or_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 | EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    OrSaveExec,
    /// 62 `s_xor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 ^ EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    XorSaveExec,
    /// 63 `s_andn2_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 & ~EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    Andn2SaveExec,
    /// 64 `s_orn2_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 | ~EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    Orn2SaveExec,
    /// 65 `s_nand_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 & EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    NandSaveExec,
    /// 66 `s_nor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 | EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    NorSaveExec,
    /// 67 `s_xnor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 ^ EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    XnorSaveExec,
    /// 68 `s_andn1_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~S0 & EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn1SaveExec,
    /// 69 `s_orn1_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~S0 | EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Orn1SaveExec,
    /// 70 `s_andn1_wrexec_b32`: EXEC_LO = ~S0 & EXEC_LO, then
    /// D = the new EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn1Wrexec,
    /// 71 `s_andn2_wrexec_b32`: EXEC_LO = S0 & ~EXEC_LO, then
    /// D = the new EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn2Wrexec,
}

/// SOPK operations decoded by the reference interpreter (RDNA 2 ISA guide
/// 12.2; SCC per Tables 11, 12, 13 and 14).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarImmediate {
    /// 0 `s_movk_i32`: D = signext(SIMM16).
    Move,
    /// 2 `s_cmovk_i32`: if SCC, D = signext(SIMM16); SCC unchanged.
    ConditionalMove,
    /// 3-14 `s_cmpk_*`: SCC = (D <relation> K), K = signext(SIMM16) for the
    /// signed forms 3-8 and SIMM16 zero-extended for the unsigned 9-14.
    Compare(Comparison),
    /// 15 `s_addk_i32`: D = D + signext(SIMM16), SCC = signed overflow.
    Add,
    /// 16 `s_mulk_i32`: D = low 32 bits of D * signext(SIMM16); SCC unchanged.
    Multiply,
}

/// Native VOP3 three-input integer forms (guide 12.12). Arithmetic is modulo
/// 2^32 and none of the forms writes SCC or VCC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorIntegerTernary {
    /// 328: unsigned bit-field extract.
    BfeU32,
    /// 329: signed bit-field extract.
    BfeI32,
    /// 330: bit-field insert.
    BfiB32,
    /// 838: `(S0 << S1[4:0]) + S2`.
    LshlAddU32,
    /// 839: `(S0 + S1) << S2[4:0]`.
    AddLshlU32,
    /// 877: `S0 + S1 + S2`.
    Add3U32,
    /// 879: `(S0 << S1[4:0]) | S2`.
    LshlOrB32,
    /// 881: `(S0 & S1) | S2`.
    AndOrB32,
    /// 882: `S0 | S1 | S2`.
    Or3B32,
    /// 334: low 32 bits of `{S0, S1} >> S2[4:0]`.
    AlignBitB32,
    /// 335: low 32 bits of `{S0, S1} >> (8 * S2[4:0])`.
    AlignByteB32,
    /// 338: signed three-input minimum.
    Min3I32,
    /// 339: unsigned three-input minimum.
    Min3U32,
    /// 341: signed three-input maximum.
    Max3I32,
    /// 342: unsigned three-input maximum.
    Max3U32,
    /// 344: signed three-input median.
    Med3I32,
    /// 345: unsigned three-input median.
    Med3U32,
}

impl VectorIntegerTernary {
    fn from_opcode(opcode: u16) -> Option<Self> {
        Some(match opcode {
            328 => Self::BfeU32,
            329 => Self::BfeI32,
            330 => Self::BfiB32,
            838 => Self::LshlAddU32,
            839 => Self::AddLshlU32,
            877 => Self::Add3U32,
            879 => Self::LshlOrB32,
            881 => Self::AndOrB32,
            882 => Self::Or3B32,
            334 => Self::AlignBitB32,
            335 => Self::AlignByteB32,
            338 => Self::Min3I32,
            339 => Self::Min3U32,
            341 => Self::Max3I32,
            342 => Self::Max3U32,
            344 => Self::Med3I32,
            345 => Self::Med3U32,
            _ => return None,
        })
    }

    fn apply(self, a: u32, b: u32, c: u32) -> u32 {
        match self {
            Self::BfeU32 => (a >> (b & 31)) & ((1_u32 << (c & 31)) - 1),
            Self::BfeI32 => {
                let width = c & 31;
                let field = (((a as i32) >> (b & 31)) as u32) & ((1_u32 << width) - 1);
                let sign = 1_u32 << ((width + 31) & 31);
                (field ^ sign).wrapping_sub(sign)
            }
            Self::BfiB32 => (a & b) | (!a & c),
            Self::LshlAddU32 => (a << (b & 31)).wrapping_add(c),
            Self::AddLshlU32 => a.wrapping_add(b) << (c & 31),
            Self::Add3U32 => a.wrapping_add(b).wrapping_add(c),
            Self::LshlOrB32 => (a << (b & 31)) | c,
            Self::AndOrB32 => (a & b) | c,
            Self::Or3B32 => a | b | c,
            Self::AlignBitB32 => ((((a as u64) << 32) | u64::from(b)) >> (c & 31)) as u32,
            Self::AlignByteB32 => {
                let shift = 8 * (c & 31);
                if shift >= 64 {
                    0
                } else {
                    ((((a as u64) << 32) | u64::from(b)) >> shift) as u32
                }
            }
            Self::Min3I32 => (a as i32).min(b as i32).min(c as i32) as u32,
            Self::Min3U32 => a.min(b).min(c),
            Self::Max3I32 => (a as i32).max(b as i32).max(c as i32) as u32,
            Self::Max3U32 => a.max(b).max(c),
            Self::Med3I32 => {
                let (x, y) = ((a as i32).min(b as i32), (a as i32).max(b as i32));
                x.max(y.min(c as i32)) as u32
            }
            Self::Med3U32 => {
                let (x, y) = (a.min(b), a.max(b));
                x.max(y.min(c))
            }
        }
    }
}

/// VOP2 operations decoded by the reference interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorAlu {
    ShiftLeft,
    ShiftRight,
    ArithmeticShiftRight,
    And,
    Or,
    Xor,
}

/// VOP2 32-bit integer forms with a general SRC0 (AMD RDNA 2 ISA guide
/// section 12.7). None has a carry-in or carry-out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorInteger {
    MixedBitwise(VectorAlu),
    /// 1: select S1 when the lane's VCC bit is set.
    Select,
    /// 40: unsigned add with carry input and output.
    AddCarry,
    /// 41 / 42: unsigned subtract with borrow input and output.
    SubtractBorrow {
        reversed: bool,
    },
    /// 9 / 11: D = low 32 bits of S0[23:0] * S1[23:0], sign-extended from
    /// bit 23 when `signed`.
    Multiply24 {
        signed: bool,
    },
    /// 10 / 12: D = bits 63:32 of the same 48-bit product.
    MultiplyHigh24 {
        signed: bool,
    },
    /// VOP3 361: D = low 32 bits of S0 * S1.
    Multiply,
    /// VOP3 362 / 364: D = bits 63:32 of S0 * S1 (signed when `signed`).
    MultiplyHigh {
        signed: bool,
    },
    /// 17 / 19: D = S0 < S1 ? S0 : S1.
    Minimum {
        signed: bool,
    },
    /// 18 / 20: D = S0 >= S1 ? S0 : S1.
    Maximum {
        signed: bool,
    },
    /// 30: D = ~(S0 ^ S1).
    Xnor,
    /// 37: D = S0 + S1.
    Add,
    /// 38: D = S0 - S1.
    Subtract,
    /// 39: D = S1 - S0.
    SubtractReverse,
}

impl VectorInteger {
    /// Opcode bits 30-25 of the VOP2 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            1 => Self::Select,
            40 => Self::AddCarry,
            41 | 42 => Self::SubtractBorrow {
                reversed: opcode == 42,
            },
            9 => Self::Multiply24 { signed: true },
            10 => Self::MultiplyHigh24 { signed: true },
            11 => Self::Multiply24 { signed: false },
            12 => Self::MultiplyHigh24 { signed: false },
            // VOP3 361..=364 mapped to `op - 256` (105..=108).
            105 => Self::Multiply,
            106 => Self::MultiplyHigh { signed: false },
            108 => Self::MultiplyHigh { signed: true },
            17 => Self::Minimum { signed: true },
            18 => Self::Maximum { signed: true },
            19 => Self::Minimum { signed: false },
            20 => Self::Maximum { signed: false },
            22 => Self::MixedBitwise(VectorAlu::ShiftRight),
            24 => Self::MixedBitwise(VectorAlu::ArithmeticShiftRight),
            26 => Self::MixedBitwise(VectorAlu::ShiftLeft),
            27 => Self::MixedBitwise(VectorAlu::And),
            28 => Self::MixedBitwise(VectorAlu::Or),
            29 => Self::MixedBitwise(VectorAlu::Xor),
            30 => Self::Xnor,
            37 => Self::Add,
            38 => Self::Subtract,
            39 => Self::SubtractReverse,
            _ => return None,
        })
    }

    fn reads_vcc(self) -> bool {
        matches!(
            self,
            Self::Select | Self::AddCarry | Self::SubtractBorrow { .. }
        )
    }

    fn writes_vcc(self) -> bool {
        matches!(self, Self::AddCarry | Self::SubtractBorrow { .. })
    }

    // Guide 12.7: carry/borrow is determined from the exact mathematical result.
    fn apply_vcc(self, a: u32, b: u32, bit: u32) -> (u32, bool) {
        match self {
            Self::Select => (if bit == 0 { a } else { b }, false),
            Self::AddCarry => {
                let exact = u64::from(a) + u64::from(b) + u64::from(bit);
                (exact as u32, exact > u64::from(u32::MAX))
            }
            Self::SubtractBorrow { reversed } => {
                let (minuend, subtrahend) = if reversed { (b, a) } else { (a, b) };
                let exact = i64::from(minuend) - i64::from(subtrahend) - i64::from(bit);
                (exact as u32, exact < 0)
            }
            _ => unreachable!("VOP2 operation does not read VCC"),
        }
    }

    /// D for S0 = `a`, S1 = `b`, from exact i64 arithmetic reduced modulo 2^32.
    fn apply(self, a: u32, b: u32) -> u32 {
        let field = |bits: u32, signed: bool| {
            if signed {
                i64::from(((bits << 8) as i32) >> 8)
            } else {
                i64::from(bits & 0x00ff_ffff)
            }
        };
        let widen = |bits: u32, signed: bool| {
            if signed {
                i64::from(bits as i32)
            } else {
                i64::from(bits)
            }
        };
        match self {
            Self::Multiply24 { signed } => (field(a, signed) * field(b, signed)) as u32,
            Self::MultiplyHigh24 { signed } => ((field(a, signed) * field(b, signed)) >> 32) as u32,
            Self::Multiply => a.wrapping_mul(b),
            Self::MultiplyHigh { signed: false } => ((u64::from(a) * u64::from(b)) >> 32) as u32,
            Self::MultiplyHigh { signed: true } => {
                ((i64::from(a as i32) * i64::from(b as i32)) >> 32) as u32
            }
            Self::Minimum { signed } => {
                if widen(a, signed) < widen(b, signed) {
                    a
                } else {
                    b
                }
            }
            Self::Maximum { signed } => {
                if widen(a, signed) >= widen(b, signed) {
                    a
                } else {
                    b
                }
            }
            Self::MixedBitwise(op) => vector_alu(op, a, b),
            Self::Xnor => !(a ^ b),
            Self::Add => a.wrapping_add(b),
            Self::Subtract => a.wrapping_sub(b),
            Self::SubtractReverse => b.wrapping_sub(a),
            Self::Select | Self::AddCarry | Self::SubtractBorrow { .. } => {
                unreachable!("VOP2 operation requires VCC")
            }
        }
    }
}

/// Three-source binary16 reduction selected by a VOP3 form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorF16Triple {
    /// 843: fused multiply-add `a * b + c`.
    Fma,
    /// 849: minimum of three values.
    Min3,
    /// 852: maximum of three values.
    Max3,
    /// 855: median of three values.
    Med3,
}

/// VOP2 binary16 arithmetic forms (guide 12.7, printed page 135).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorF16 {
    /// 50: D = S0 + S1 on the low halves.
    Add,
    /// 51: D = S0 - S1 on the low halves.
    Subtract,
    /// 52: D = S1 - S0 on the low halves.
    SubtractReverse,
    /// 53: D = S0 * S1 on the low halves.
    Multiply,
    /// 58: binary16 minimum.
    Minimum,
    /// 57: binary16 maximum.
    Maximum,
    /// 54: fused multiply-add accumulating into the old destination.
    MultiplyAdd,
}

impl VectorF16 {
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            50 => Self::Add,
            51 => Self::Subtract,
            52 => Self::SubtractReverse,
            53 => Self::Multiply,
            58 => Self::Minimum,
            57 => Self::Maximum,
            54 => Self::MultiplyAdd,
            _ => return None,
        })
    }

    fn apply(self, first: u16, second: u16) -> Option<u16> {
        let (a, b) = match self {
            Self::Subtract => (first, second ^ 0x8000),
            Self::SubtractReverse => (second, first ^ 0x8000),
            _ => (first, second),
        };
        match self {
            Self::Add | Self::Subtract | Self::SubtractReverse => {
                f16_add_parts(Half::parse(a), Half::parse(b))
            }
            Self::Multiply => f16_mul_parts(Half::parse(a), Half::parse(b)),
            Self::Minimum => f16_min_parts(Half::parse(a), Half::parse(b)),
            Self::Maximum => f16_max_parts(Half::parse(a), Half::parse(b)),
            Self::MultiplyAdd => unreachable!("the accumulator is read by the caller"),
        }
    }
}

/// VOP2 binary32 arithmetic (AMD RDNA 2 ISA guide section 12.7: ADD, SUB,
/// SUBREV and MUL on page 131, MIN on page 132, MAX on page 133).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorFloat {
    /// 3: D = S0 + S1.
    Add,
    /// 4: D = S0 - S1.
    Subtract,
    /// 5: D = S1 - S0.
    SubtractReverse,
    /// 7: D = S0 * S1; the DX9 rule makes zero times anything zero.
    MultiplyLegacy,
    /// 8: D = S0 * S1.
    Multiply,
    /// 15: the page 132 minimum.
    Minimum,
    /// 16: the page 133 maximum.
    Maximum,
    /// 47: convert both sources to packed binary16 with round toward zero.
    PackedConvert,
}

impl VectorFloat {
    /// Opcode bits 30-25 of the VOP2 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            3 => Self::Add,
            4 => Self::Subtract,
            5 => Self::SubtractReverse,
            7 => Self::MultiplyLegacy,
            8 => Self::Multiply,
            15 => Self::Minimum,
            16 => Self::Maximum,
            47 => Self::PackedConvert,
            _ => return None,
        })
    }

    /// D for S0 = `a`, S1 = `b`, or `None` for an input or result outside the
    /// modeled domain (docs/shaders/vector-binary-f32.md): a subnormal input,
    /// a NaN input to ADD/SUB/SUBREV/MUL or a signalling NaN to MIN/MAX, and
    /// an arithmetic result that is NaN or whose exact value is nonzero and
    /// below 2^-126 in magnitude.
    fn apply(self, a: u32, b: u32) -> Option<u32> {
        if self == Self::PackedConvert {
            return Some(
                u32::from(f32_to_f16_rtz_bits(a)?) | (u32::from(f32_to_f16_rtz_bits(b)?) << 16),
            );
        }
        const SIGN: u32 = 0x8000_0000;
        // The DX9 zero rule is tested before the arithmetic denormal domain:
        // an exact zero operand wins even when the other input is subnormal.
        if self == Self::MultiplyLegacy {
            return f32_multiply_legacy(a, b);
        }
        if f32_subnormal(a) || f32_subnormal(b) {
            return None;
        }
        match self {
            Self::Minimum | Self::Maximum => f32_select(self == Self::Minimum, a, b),
            Self::MultiplyLegacy => {
                unreachable!("legacy multiply returned before the common domain")
            }
            _ if f32_nan(a) || f32_nan(b) => None,
            Self::Add => f32_add(a, b, false),
            Self::Subtract => f32_add(a, b ^ SIGN, false),
            Self::SubtractReverse => f32_add(b, a ^ SIGN, false),
            Self::Multiply => f32_multiply(a, b),
            Self::PackedConvert => unreachable!("packed conversion returned before the domain"),
        }
    }
}

fn f32_nan(bits: u32) -> bool {
    bits & 0x7fff_ffff > 0x7f80_0000
}

fn f32_subnormal(bits: u32) -> bool {
    bits & 0x7f80_0000 == 0 && bits & 0x007f_ffff != 0
}

/// Sign, integer significand and power of two of a finite binary32 value
/// that is zero or normal: |x| = significand * 2^power.
fn f32_split(bits: u32) -> (bool, u128, i32) {
    let biased = ((bits >> 23) & 0xff) as i32;
    let significand = if biased == 0 {
        0
    } else {
        u128::from(bits & 0x007f_ffff | 0x0080_0000)
    };
    (bits >> 31 == 1, significand, biased - 150)
}

/// Guide pages 132 and 133, IEEE_MODE read as irrelevant once signalling NaNs
/// are refused: a quiet NaN gives the other operand (S1 when both are NaN), a
/// +0/-0 pair gives -0 for MIN and +0 for MAX, otherwise S0 < S1 ? S0 : S1
/// (MIN) or S0 >= S1 ? S0 : S1 (MAX; S0 > S1 outside IEEE mode selects the
/// same bits). The order is the integer order of the sign-magnitude words.
fn f32_select(minimum: bool, a: u32, b: u32) -> Option<u32> {
    let signalling = |x: u32| f32_nan(x) && x & 0x0040_0000 == 0;
    if signalling(a) || signalling(b) {
        return None;
    }
    if f32_nan(a) {
        return Some(b);
    }
    if f32_nan(b) {
        return Some(a);
    }
    if (a | b) & 0x7fff_ffff == 0 {
        return Some(if minimum { a | b } else { a & b });
    }
    // Negative values order by decreasing magnitude, positive by increasing.
    let key = |x: u32| -> i64 {
        let magnitude = i64::from(x & 0x7fff_ffff);
        if x >> 31 == 1 { -magnitude } else { magnitude }
    };
    let take_a = if minimum {
        key(a) < key(b)
    } else {
        key(a) >= key(b)
    };
    Some(if take_a { a } else { b })
}

/// Correctly rounded (nearest even) binary32 sum of two non-NaN words.
fn f32_add(a: u32, b: u32, preserve_subnormals: bool) -> Option<u32> {
    const INFINITY: u32 = 0x7f80_0000;
    let infinite = |x: u32| x & 0x7fff_ffff == INFINITY;
    match (infinite(a), infinite(b)) {
        // +inf + -inf is NaN.
        (true, true) => return (a == b).then_some(a),
        (true, false) => return Some(a),
        (false, true) => return Some(b),
        (false, false) => {}
    }
    let split = |bits| {
        if preserve_subnormals && f32_subnormal(bits) {
            (
                bits & 0x8000_0000 != 0,
                u128::from(bits & 0x007f_ffff),
                -149,
            )
        } else {
            f32_split(bits)
        }
    };
    let (sign_a, mut significand_a, power_a) = split(a);
    let (sign_b, mut significand_b, power_b) = split(b);
    if significand_a == 0 && significand_b == 0 {
        // Only -0 + -0 is -0 under round to nearest.
        return Some(a & b);
    }
    if significand_a == 0 {
        return Some(b);
    }
    if significand_b == 0 {
        return Some(a);
    }
    // Align on the lower power. A gap above 100 leaves the smaller operand
    // far below a quarter unit of the larger normal one, which is then exact.
    let power = power_a.min(power_b);
    let gap = power_a.abs_diff(power_b);
    if gap > 100 {
        return Some(if power_a > power_b { a } else { b });
    }
    if power_a > power_b {
        significand_a <<= gap;
    } else {
        significand_b <<= gap;
    }
    let signed = |negative: bool, value: u128| {
        let value = value as i128;
        if negative { -value } else { value }
    };
    let sum = signed(sign_a, significand_a) + signed(sign_b, significand_b);
    if sum == 0 {
        // An exact cancellation is +0 under round to nearest.
        return Some(0);
    }
    let magnitude = sum.unsigned_abs();
    f32_round(sum < 0, magnitude, power).or_else(|| {
        // Binary32 addition has an exact subnormal result when the sum is
        // below the smallest normal: both inputs are multiples of 2^-149.
        preserve_subnormals.then(|| {
            let sign = u32::from(sum < 0) << 31;
            sign | (magnitude << (power + 149)) as u32
        })
    })
}

fn lds_f32_add(old: u32, operand: u32) -> u32 {
    if f32_nan(old) {
        return old | 0x0040_0000;
    }
    if f32_nan(operand) {
        return operand | 0x0040_0000;
    }
    f32_add(old, operand, true).unwrap_or(0xffc0_0000)
}

/// Guide 12.12 V_MED3_F32. Quiet NaNs take the MIN3 branch through the
/// guide's V_MIN_F32 selection rule; signalling NaNs stay outside the modeled
/// domain because IEEE_MODE/Quiet() are not pinned.
fn f32_median(a: u32, b: u32, c: u32) -> Option<u32> {
    let signalling = |x: u32| f32_nan(x) && x & 0x0040_0000 == 0;
    if signalling(a) || signalling(b) || signalling(c) {
        return None;
    }
    let min3 = f32_select(true, f32_select(true, a, b)?, c)?;
    if f32_nan(a) || f32_nan(b) || f32_nan(c) {
        return Some(min3);
    }
    let max3 = f32_select(false, f32_select(false, a, b)?, c)?;
    let equal = |x: u32, y: u32| f32::from_bits(x) == f32::from_bits(y);
    if equal(max3, a) {
        f32_select(false, b, c)
    } else if equal(max3, b) {
        f32_select(false, a, c)
    } else {
        f32_select(false, a, b)
    }
}

/// Binary32 product under the DX9 legacy rule: zero times anything is zero.
/// The guide does not pin the sign of that forced zero; this reference keeps
/// the ordinary multiplication sign bit and the verification does not treat
/// the sign as specified.
fn f32_multiply_legacy(a: u32, b: u32) -> Option<u32> {
    let zero = |x: u32| x & 0x7fff_ffff == 0;
    if zero(a) || zero(b) {
        return Some((a ^ b) & 0x8000_0000);
    }
    if f32_subnormal(a) || f32_subnormal(b) || f32_nan(a) || f32_nan(b) {
        return None;
    }
    f32_multiply(a, b)
}

/// Correctly rounded (nearest even) binary32 product of two non-NaN words.
fn f32_multiply(a: u32, b: u32) -> Option<u32> {
    let sign = (a ^ b) & 0x8000_0000;
    let infinite = |x: u32| x & 0x7fff_ffff == 0x7f80_0000;
    let zero = |x: u32| x & 0x7fff_ffff == 0;
    if infinite(a) || infinite(b) {
        // 0 * inf is NaN.
        return (!zero(a) && !zero(b)).then_some(sign | 0x7f80_0000);
    }
    let (_, significand_a, power_a) = f32_split(a);
    let (_, significand_b, power_b) = f32_split(b);
    if significand_a == 0 || significand_b == 0 {
        return Some(sign);
    }
    f32_round(sign != 0, significand_a * significand_b, power_a + power_b)
}

/// Encode `magnitude * 2^power` (nonzero) rounded to nearest even, or `None`
/// when the exact value is below 2^-126 (MODE.FP_DENORM output flushing is
/// not pinned). Overflow gives infinity.
fn f32_round(negative: bool, magnitude: u128, power: i32) -> Option<u32> {
    let width = 128 - magnitude.leading_zeros() as i32;
    // magnitude * 2^power lies in [2^(width - 1 + power), 2^(width + power)).
    if width - 1 + power < -126 {
        return None;
    }
    let shift = width - 24;
    let (mut significand, mut shift) = if shift > 0 {
        let kept = magnitude >> shift;
        let remainder = magnitude - (kept << shift);
        let half = 1_u128 << (shift - 1);
        let up = remainder > half || (remainder == half && kept % 2 == 1);
        (kept + u128::from(up), shift)
    } else {
        (magnitude << -shift, shift)
    };
    if significand == 1 << 24 {
        significand >>= 1;
        shift += 1;
    }
    let biased = shift + power + 23 + 127;
    let sign = u32::from(negative) << 31;
    if biased >= 255 {
        return Some(sign | 0x7f80_0000);
    }
    Some(sign | (biased as u32) << 23 | (significand as u32 & 0x007f_ffff))
}

/// VOP1 32-bit integer and bit forms with a general SRC0, the binary32
/// rounding forms and the integer to binary32 conversions (AMD RDNA 2 ISA
/// guide section 12.8). None writes VCC or SCC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorUnary {
    /// 55: D = ~S0.
    Not,
    /// 56: D[31:0] = S0[0:31].
    ReverseBits,
    /// 57: zeros before the first one from the MSB, -1 if none.
    FindFirstOneFromMsb,
    /// 58: position of the first one from the LSB, -1 if none.
    FindFirstOneFromLsb,
    /// 59: bits after the sign bit that equal it, from the MSB; -1 if all
    /// 32 bits are equal.
    FindSignChange,
    /// 33: binary32 integral part, toward zero.
    Truncate,
    /// 34: binary32 rounded toward +infinity.
    Ceiling,
    /// 35: binary32 rounded to nearest, ties to even.
    RoundNearestEven,
    /// 36: binary32 rounded toward -infinity.
    Floor,
    /// 5: D.f = (float)S0.i.
    ConvertI32ToF32,
    /// 6: D.f = (float)S0.u.
    ConvertU32ToF32,
    /// 17-20: D.f = (float)S0.u[8n+7:8n] for byte n.
    ConvertUbyteToF32(u8),
    /// 11: D.f = (float)S0.f16 (exact, denormal inputs accepted).
    ConvertF16ToF32,
    /// 10: D.f16 = flt32_to_flt16(S0.f) with round-to-nearest-even and
    /// denormals created when appropriate.
    ConvertF32ToF16,
    /// 80: D.f16 = (half)S0.u16 with round-to-nearest-even.
    ConvertU16ToF16,
    /// 81: D.f16 = (half)S0.i16 with round-to-nearest-even.
    ConvertI16ToF16,
    /// 82: D.u16 = (unsigned short)S0.f16, truncation and saturation.
    ConvertF16ToU16,
    /// 83: D.i16 = (short)S0.f16, truncation and saturation.
    ConvertF16ToI16,
    /// 7: D.u = (unsigned)S0.f, truncation with saturation, NaN to zero.
    ConvertF32ToU32,
    /// 8: D.i = (int)S0.f, truncation with saturation, NaN to zero.
    ConvertF32ToI32,
    /// 12: D.i = floor(S0.f + 0.5), ties toward positive infinity.
    ConvertRpiF32ToI32,
    /// 13: D.i = (int)floor(S0.f), saturation, NaN to zero.
    ConvertFlrF32ToI32,
    /// 14: D.f = the exact 4-bit signed offset of S0[3:0].
    ConvertI4ToF32,
    /// 93: D.f16 = trunc(S0.f16), toward zero.
    TruncateF16,
    /// 91: D.f16 = floor(S0.f16), toward -infinity.
    FloorF16,
    /// 92: D.f16 = ceil(S0.f16), toward +infinity.
    CeilingF16,
    /// 94: D.f16 = round-to-nearest-even integral value.
    RoundNearestEvenF16,
    /// 98: D.u32 = {16'b0, sat8(S0[31:16]), sat8(S0[15:0])}.
    SatPackU8I16,
    /// 95: D.f16 = S0.f16 + -floor(S0.f16), the DX fractional part.
    FractF16,
    /// 89: D.f16 = Mantissa(S0.f16), the binary significant.
    FrexpMantF16,
    /// 90: D.i16 = free exponent of S0.f16, zero for infinity and NaN.
    FrexpExpI16F16,
    /// 32: D.f = S0.f + -floor(S0.f), the DX fractional part.
    FractF32,
    /// 64: D.f = Mantissa(S0.f), the binary significant.
    FrexpMantF32,
    /// 63: D.i = free exponent of S0.f, zero for infinity and NaN.
    FrexpExpI32F32,
}

impl VectorUnary {
    /// Opcode bits 16-9 of the VOP1 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            55 => Self::Not,
            56 => Self::ReverseBits,
            57 => Self::FindFirstOneFromMsb,
            58 => Self::FindFirstOneFromLsb,
            59 => Self::FindSignChange,
            33 => Self::Truncate,
            34 => Self::Ceiling,
            35 => Self::RoundNearestEven,
            36 => Self::Floor,
            5 => Self::ConvertI32ToF32,
            6 => Self::ConvertU32ToF32,
            17..=20 => Self::ConvertUbyteToF32(opcode - 17),
            10 => Self::ConvertF32ToF16,
            11 => Self::ConvertF16ToF32,
            80 => Self::ConvertU16ToF16,
            81 => Self::ConvertI16ToF16,
            82 => Self::ConvertF16ToU16,
            83 => Self::ConvertF16ToI16,
            7 => Self::ConvertF32ToU32,
            8 => Self::ConvertF32ToI32,
            12 => Self::ConvertRpiF32ToI32,
            13 => Self::ConvertFlrF32ToI32,
            14 => Self::ConvertI4ToF32,
            93 => Self::TruncateF16,
            91 => Self::FloorF16,
            92 => Self::CeilingF16,
            94 => Self::RoundNearestEvenF16,
            98 => Self::SatPackU8I16,
            95 => Self::FractF16,
            89 => Self::FrexpMantF16,
            90 => Self::FrexpExpI16F16,
            32 => Self::FractF32,
            64 => Self::FrexpMantF32,
            63 => Self::FrexpExpI32F32,
            _ => return None,
        })
    }

    /// The forms with a narrowed float or half source domain, which refuse
    /// integer inline constants.
    fn is_float(self) -> bool {
        matches!(
            self,
            Self::Truncate
                | Self::Ceiling
                | Self::RoundNearestEven
                | Self::Floor
                | Self::ConvertF16ToF32
                | Self::ConvertF32ToF16
                | Self::ConvertF16ToU16
                | Self::ConvertF16ToI16
                | Self::ConvertF32ToU32
                | Self::ConvertF32ToI32
                | Self::ConvertRpiF32ToI32
                | Self::ConvertFlrF32ToI32
                | Self::TruncateF16
                | Self::FloorF16
                | Self::CeilingF16
                | Self::RoundNearestEvenF16
                | Self::FractF16
                | Self::FrexpMantF16
                | Self::FrexpExpI16F16
                | Self::FractF32
                | Self::FrexpMantF32
                | Self::FrexpExpI32F32
        )
    }

    /// The forms whose S0 is a binary16 value, so selectors 240-248 supply the
    /// binary16 inline constant pattern (guide Table 20).
    fn reads_half_source(self) -> bool {
        matches!(
            self,
            Self::ConvertF16ToF32
                | Self::ConvertF16ToU16
                | Self::ConvertF16ToI16
                | Self::TruncateF16
                | Self::FloorF16
                | Self::CeilingF16
                | Self::RoundNearestEvenF16
                | Self::FractF16
                | Self::FrexpMantF16
                | Self::FrexpExpI16F16
        )
    }

    /// D for S0, or `None` for an input outside the modeled domain.
    fn apply(self, s0: u32) -> Option<u32> {
        match self {
            Self::ConvertF16ToF32 => {
                let half = (s0 & 0xffff) as u16;
                if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    return None;
                }
                Some(f16_to_f32_bits(half))
            }
            Self::ConvertF32ToF16 => f32_to_f16_bits(s0).map(u32::from),
            Self::ConvertU16ToF16 => Some(u32::from(u16_to_f16_bits((s0 & 0xffff) as u16))),
            Self::ConvertI16ToF16 => Some(u32::from(i16_to_f16_bits((s0 & 0xffff) as i16))),
            Self::ConvertF16ToU16 => f16_to_u16_bits((s0 & 0xffff) as u16).map(u32::from),
            Self::ConvertF16ToI16 => f16_to_i16_bits((s0 & 0xffff) as u16).map(u32::from),
            // Guide 12.8 (page 138): truncate toward zero, saturate out-of-range
            // values and infinity, convert NaN to zero. Host casts implement
            // exactly that contract on IEEE hardware.
            Self::ConvertF32ToU32 => Some(f32::from_bits(s0) as u32),
            Self::ConvertF32ToI32 => Some(f32::from_bits(s0) as i32 as u32),
            Self::ConvertRpiF32ToI32 => {
                // Guide 12.8: nearest integer, with ties toward +infinity.
                // Compare the exact fractional part instead of adding 0.5
                // in binary32, which could round at large integral inputs.
                let value = f32::from_bits(s0);
                let integral = value.trunc() as i32;
                let fraction = value.fract();
                let rounded = if fraction >= 0.5 {
                    integral.saturating_add(1)
                } else if fraction < -0.5 {
                    integral.saturating_sub(1)
                } else {
                    integral
                };
                Some(rounded as u32)
            }
            Self::ConvertFlrF32ToI32 => Some(f32::from_bits(s0).floor() as i32 as u32),
            Self::ConvertI4ToF32 => Some(i4_to_f32_bits(s0)),
            Self::TruncateF16 => f16_integral((s0 & 0xffff) as u16, 0).map(u32::from),
            Self::FloorF16 => f16_integral((s0 & 0xffff) as u16, 1).map(u32::from),
            Self::CeilingF16 => f16_integral((s0 & 0xffff) as u16, 2).map(u32::from),
            Self::RoundNearestEvenF16 => f16_integral((s0 & 0xffff) as u16, 3).map(u32::from),
            Self::SatPackU8I16 => Some(sat_pack_u8_i16(s0)),
            Self::FractF16 => f16_fract((s0 & 0xffff) as u16).map(u32::from),
            Self::FrexpMantF16 => f16_frexp_mant((s0 & 0xffff) as u16).map(u32::from),
            Self::FrexpExpI16F16 => Some(f16_frexp_exp((s0 & 0xffff) as u16)),
            Self::FractF32 => f32_fract(s0),
            Self::FrexpMantF32 => f32_frexp_mant(s0),
            Self::FrexpExpI32F32 => Some(f32_frexp_exp(s0)),
            _ if self.is_float() => round_f32(self, s0),
            _ => Some(self.apply_integer(s0)),
        }
    }

    fn apply_integer(self, s0: u32) -> u32 {
        // -1 (all ones) when the scan finds nothing.
        let found = |index: u32| if index == 32 { u32::MAX } else { index };
        match self {
            Self::Not => !s0,
            Self::ReverseBits => s0.reverse_bits(),
            Self::FindFirstOneFromMsb => found(s0.leading_zeros()),
            Self::FindFirstOneFromLsb => found(s0.trailing_zeros()),
            Self::FindSignChange => {
                // Normalize to a non-negative word: the run after the sign bit
                // is then a run of zeros.
                let positive = if (s0 as i32) < 0 { !s0 } else { s0 };
                found(positive.leading_zeros())
            }
            // Guide 12.8 (pages 138-139). The host conversion rounds to
            // nearest, ties to even: MODE.FP_ROUND[1:0] = 0, the pinned mode.
            // Bytes and values below 2^24 are exact.
            Self::ConvertI32ToF32 => (s0 as i32 as f32).to_bits(),
            Self::ConvertU32ToF32 => (s0 as f32).to_bits(),
            Self::ConvertUbyteToF32(byte) => f32::from((s0 >> (8 * byte)) as u8).to_bits(),
            _ => unreachable!("binary32 rounding is handled by round_f32"),
        }
    }
}

/// Exact binary16 to binary32 conversion of the low 16 bits (guide 12.8).
/// Exact binary32 to binary16 conversion with round-toward-zero (guide 12.7,
/// printed page 135). NaN is outside the verified domain.
fn f32_to_f16_rtz_bits(bits: u32) -> Option<u16> {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some(sign | 0x7c00);
    }
    if raw_exp == 0 {
        return Some(sign);
    }
    let exponent = raw_exp as i32 - 127;
    if exponent > 15 {
        return Some(sign | 0x7c00);
    }
    let significand = fraction | 0x80_0000;
    if exponent >= -14 {
        let e16 = (exponent + 15) as u16;
        let mantissa = ((significand >> 13) & 0x3ff) as u16;
        return Some(sign | (e16 << 10) | mantissa);
    }
    let shift = (-exponent - 1) as u32;
    let value = if shift >= 32 { 0 } else { significand >> shift };
    Some(sign | (value & 0xffff) as u16)
}

/// Exact binary16 scaling by `2^exponent` (guide 12.7), with round-to-nearest-
/// even only when a subnormal result loses bits. `None` for a NaN input.
fn f16_ldexp(bits: u16, exponent_bits: u16) -> Option<u16> {
    let sign = bits & 0x8000;
    let raw = (bits >> 10) & 0x1f;
    let fraction = bits & 0x3ff;
    if raw == 31 {
        return ((bits & 0x3ff) == 0).then_some(bits);
    }
    if raw == 0 && fraction == 0 {
        return Some(sign);
    }
    let mut mag = u32::from(if raw == 0 { fraction } else { 1024 + fraction });
    let mut exp =
        if raw == 0 { -24 } else { i32::from(raw) - 25 } + i32::from(exponent_bits as i16);
    if exp > 5 {
        return Some(sign | 0x7c00);
    }
    while mag < 1024 && exp > -24 {
        mag <<= 1;
        exp -= 1;
    }
    if mag >= 1024 && exp >= -24 {
        return Some(sign | (((exp + 25) as u16) << 10) | ((mag - 1024) as u16));
    }
    let shift = -(exp + 24);
    let mut q = 0u32;
    if shift == 0 {
        q = mag;
    } else if shift < 32 {
        q = mag >> shift as u32;
        let mask = (1u32 << shift as u32) - 1;
        let remainder = mag & mask;
        let halfway = 1u32 << (shift - 1) as u32;
        if remainder > halfway || (remainder == halfway && q & 1 != 0) {
            q += 1;
        }
    }
    Some(sign | if q >= 1024 { 0x0400 } else { q as u16 })
}

fn f16_to_f32_bits(half: u16) -> u32 {
    let sign = u32::from(half & 0x8000) << 16;
    let raw_exp = u32::from((half >> 10) & 0x1f);
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0 {
        if fraction == 0 {
            return sign;
        }
        // Normalize the subnormal significand into a binary32 fraction.
        let mut fraction = fraction;
        let mut exponent: i32 = -14;
        while fraction & 0x400 == 0 {
            fraction <<= 1;
            exponent -= 1;
        }
        return sign | (((exponent + 127) as u32) << 23) | ((fraction & 0x3ff) << 13);
    }
    if raw_exp == 31 {
        return sign | 0x7f80_0000 | (fraction << 13);
    }
    sign | ((raw_exp + 127 - 15) << 23) | (fraction << 13)
}

/// Round binary32 bits to binary16 with round-to-nearest-even on the pinned
/// allow-denormals mode, or `None` for a NaN input (outside the domain).
fn f32_to_f16_bits(bits: u32) -> Option<u16> {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return if fraction != 0 {
            None
        } else {
            Some(sign | 0x7c00)
        };
    }
    if raw_exp == 0 {
        return Some(sign);
    }
    let exponent = raw_exp as i32 - 127;
    let significand = fraction | 0x80_0000;
    if exponent > 15 {
        return Some(sign | 0x7c00);
    }
    if exponent >= -14 {
        let mut e16 = (exponent + 15) as u32;
        let mut mant = (significand >> 13) & 0x3ff;
        let round = significand & 0x1fff;
        if round > 0x1000 || (round == 0x1000 && mant & 1 == 1) {
            mant += 1;
        }
        if mant == 0x400 {
            mant = 0;
            e16 += 1;
        }
        if e16 >= 31 {
            return Some(sign | 0x7c00);
        }
        return Some(sign | ((e16 as u16) << 10) | (mant as u16));
    }
    let shift = -exponent - 1;
    let mut value = if shift >= 32 {
        0
    } else {
        significand >> (shift as u32)
    };
    let (guard, sticky) = if shift >= 32 {
        (false, significand != 0)
    } else {
        let sh = shift as u32;
        if sh == 0 {
            (false, false)
        } else {
            (
                (significand >> (sh - 1)) & 1 == 1,
                significand & ((1u32 << (sh - 1)) - 1) != 0,
            )
        }
    };
    if guard && (sticky || value & 1 == 1) {
        value += 1;
    }
    Some(sign | (value & 0xffff) as u16)
}

/// Truncating binary16 to unsigned 16-bit conversion with saturation (guide
/// 12.8, printed page 146). NaN is outside the verified domain.
fn f16_to_u16_bits(half: u16) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 {
            None
        } else if negative {
            Some(0)
        } else {
            Some(u16::MAX)
        };
    }
    if negative || raw_exp == 0 {
        return Some(0);
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = u64::from(fraction | 0x400);
    let shift = 10 - exponent;
    let value = if shift > 0 {
        magnitude >> shift as u32
    } else {
        magnitude << (-shift) as u32
    };
    Some(value.min(u64::from(u16::MAX)) as u16)
}

/// Truncating binary16 to signed 16-bit conversion with saturation (guide
/// 12.8, printed page 146). The result is the low 16 two's-complement bits.
fn f16_to_i16_bits(half: u16) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 {
            None
        } else if negative {
            Some(0x8000)
        } else {
            Some(0x7fff)
        };
    }
    if raw_exp == 0 {
        return Some(0);
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = i64::from(fraction | 0x400);
    let shift = 10 - exponent;
    let value = if shift > 0 {
        magnitude >> shift as u32
    } else {
        magnitude << (-shift) as u32
    };
    let value = if negative { -value } else { value };
    Some(value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16 as u16)
}

/// The guide's exact 4-bit signed offset table (page 139): the signed low
/// nibble scaled by 1/16.
/// Guide 12.8 rounding of a binary16 value to an integral binary16 value
/// (printed page 148). Mode 0 truncates, 1 floors, 2 ceilings and 3 rounds to
/// nearest even on the printed pseudocode. NaN is outside the domain.
fn f16_integral(half: u16, mode: u8) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 { None } else { Some(half) };
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(half);
        }
        return Some(match mode {
            0 => sign,
            1 if sign != 0 => 0xbc00,
            1 => 0x0000,
            2 if sign != 0 => 0x8000,
            2 => 0x3c00,
            _ => sign,
        });
    }
    let exponent = i32::from(raw_exp) - 15;
    if exponent >= 11 {
        return Some(half);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = fraction | 0x400;
    let whole = magnitude >> drop;
    let remainder = magnitude & ((1 << drop) - 1);
    if remainder == 0 {
        return Some(half);
    }
    let negative = sign != 0;
    let magnitude = match mode {
        0 => whole,
        1 if negative => whole + 1,
        1 => whole,
        2 if negative => whole,
        2 => whole + 1,
        _ => {
            let half = 1u32 << (drop - 1);
            whole + u32::from(remainder > half || (remainder == half && whole & 1 == 1))
        }
    };
    Some(f16_from_integer(negative, magnitude))
}

/// Encode a sign and an integral magnitude as binary16, preserving a negative
/// zero result. The magnitude is at most 2049.
fn f16_from_integer(negative: bool, magnitude: u32) -> u16 {
    let sign = if negative { 0x8000u16 } else { 0 };
    if magnitude == 0 {
        return sign;
    }
    let top = 31 - magnitude.leading_zeros();
    let fraction = if top <= 10 {
        (magnitude << (10 - top)) & 0x3ff
    } else {
        0
    };
    sign | (((top as u16) + 15) << 10) | fraction as u16
}

/// Guide 12.8 packed saturation: each signed 16-bit lane clamped to
/// [-128, 127] and stored as a byte, with the upper destination half zero.
fn sat_pack_u8_i16(source: u32) -> u32 {
    let saturate = |lane: u32| -> u32 {
        let value = i32::from(lane as u16 as i16).clamp(-128, 127) as i8 as u8;
        u32::from(value)
    };
    saturate(source & 0xffff) | (saturate(source >> 16) << 8)
}

/// Guide 12.8 binary16 fractional part (printed page 149): the exact residual
/// `S0 - floor(S0)` rounded once to binary16, so negative inputs give a positive
/// fraction. NaN and infinity produce a NaN result and are outside the domain.
fn f16_fract(half: u16) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return if sign == 0 {
            Some(half)
        } else {
            Some(f16_round(false, u64::from((1u32 << 24) - fraction), -24))
        };
    }
    let exponent = i32::from(raw_exp) - 15;
    if exponent >= 11 {
        return Some(0);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = u64::from(fraction | 0x400);
    let remainder = magnitude & ((1u64 << drop) - 1);
    if remainder == 0 {
        return Some(0);
    }
    Some(if sign == 0 {
        f16_round(false, remainder, exponent - 10)
    } else {
        f16_round(false, (1u64 << drop) - remainder, exponent - 10)
    })
}

/// Guide 12.8 binary16 binary significant (printed page 148): the value
/// normalized into [0.5, 1). Infinities pass through and zeros keep their sign.
fn f16_frexp_mant(half: u16) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return (fraction == 0).then_some(half);
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(half);
        }
        let mut significand = fraction;
        while significand & 0x400 == 0 {
            significand <<= 1;
        }
        return Some(sign | (14 << 10) | (significand & 0x3ff));
    }
    Some(sign | (14 << 10) | fraction)
}

/// Guide 12.8 binary16 free exponent (printed page 148): the exponent of the
/// normalized value, zero for zero, infinity and NaN, as the low 16
/// two's-complement bits.
fn f16_frexp_exp(half: u16) -> u32 {
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x400 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return u32::from((-13 - shift) as i16 as u16);
    }
    u32::from((i32::from(raw_exp) - 14) as i16 as u16)
}

/// Round `magnitude * 2^exponent` to binary32 with round-to-nearest-even and a
/// positive sign; the caller passes an exact integer-scaled residual.
fn f32_from_parts(magnitude: u64, exponent: i32) -> u32 {
    if magnitude == 0 {
        return 0;
    }
    let top = 63 - magnitude.leading_zeros() as i32;
    let mut value_exp = exponent + top;
    if value_exp > 127 {
        return 0x7f80_0000;
    }
    if value_exp >= -126 {
        let drop = top - 23;
        let mut mantissa = if drop > 0 {
            let divisor = 1u64 << drop as u32;
            let quotient = magnitude / divisor;
            let remainder = magnitude % divisor;
            let twice = remainder * 2;
            quotient + u64::from(twice > divisor || (twice == divisor && quotient % 2 == 1))
        } else {
            magnitude << (-drop) as u32
        };
        if mantissa == 1 << 24 {
            mantissa >>= 1;
            value_exp += 1;
        }
        if value_exp > 127 {
            return 0x7f80_0000;
        }
        return ((value_exp + 127) as u32) << 23 | (mantissa as u32 & 0x7f_ffff);
    }
    let shift = exponent + 149;
    if !(0..64).contains(&shift) {
        return 0;
    }
    let mut value = magnitude >> shift as u32;
    if shift > 0 {
        let divisor = 1u64 << shift as u32;
        let remainder = magnitude % divisor;
        let twice = remainder * 2;
        if twice > divisor || (twice == divisor && value % 2 == 1) {
            value += 1;
        }
    }
    value as u32
}

/// Guide 12.8 binary32 fractional part (printed page 148), the DX rule. NaN and
/// infinity produce a NaN result and are outside the domain.
fn f32_fract(bits: u32) -> Option<u32> {
    let sign = bits >> 31 == 1;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return if sign { Some(0x3f80_0000) } else { Some(bits) };
    }
    let exponent = raw_exp as i32 - 127;
    if exponent >= 23 {
        return Some(0);
    }
    let magnitude = u64::from(fraction | 0x80_0000);
    if !sign {
        if exponent < 0 {
            return Some(bits);
        }
        let drop = (23 - exponent) as u32;
        let remainder = magnitude & ((1u64 << drop) - 1);
        if remainder == 0 {
            return Some(0);
        }
        return Some(f32_from_parts(remainder, exponent - 23));
    }
    if exponent <= -26 {
        return Some(0x3f80_0000);
    }
    let drop = (23 - exponent) as u32;
    let remainder = magnitude & ((1u64 << drop) - 1);
    if remainder == 0 {
        return Some(0);
    }
    Some(f32_from_parts((1u64 << drop) - remainder, exponent - 23))
}

/// Guide 12.8 binary32 binary significant (printed page 148). Infinities pass
/// through; zeros keep their sign; NaN is outside the domain.
fn f32_frexp_mant(bits: u32) -> Option<u32> {
    let sign = bits & 0x8000_0000;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some(bits);
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(bits);
        }
        let mut significand = fraction;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
        }
        return Some(sign | (126 << 23) | (significand & 0x7f_ffff));
    }
    Some(sign | (126 << 23) | fraction)
}

/// Guide 12.8 binary32 free exponent (printed page 148), zero for zero,
/// infinity and NaN.
fn f32_frexp_exp(bits: u32) -> u32 {
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return (-125 - shift) as u32;
    }
    (raw_exp as i32 - 126) as u32
}

fn i4_to_f32_bits(value: u32) -> u32 {
    const TABLE: [u32; 16] = [
        0x0000_0000,
        0x3d80_0000,
        0x3e00_0000,
        0x3e40_0000,
        0x3e80_0000,
        0x3ea0_0000,
        0x3ec0_0000,
        0x3ee0_0000,
        0xbf00_0000,
        0xbee0_0000,
        0xbec0_0000,
        0xbea0_0000,
        0xbe80_0000,
        0xbe40_0000,
        0xbe00_0000,
        0xbd80_0000,
    ];
    TABLE[(value & 0xf) as usize]
}

fn u16_to_f16_bits(value: u16) -> u16 {
    f32_to_f16_bits(f32::from(value).to_bits()).expect("a 16-bit integer is not NaN")
}

fn i16_to_f16_bits(value: i16) -> u16 {
    f32_to_f16_bits(f32::from(value).to_bits()).expect("a 16-bit integer is not NaN")
}

/// Guide 12.8 binary32 rounding of S0 to an integral value.
///
/// The value is split into sign, integer significand and power of two, the
/// integer part and the discarded remainder are compared with half a unit, and
/// the rounded magnitude is encoded again. Subnormal inputs are read as their
/// exact values (MODE.FP_DENORM single-precision input denormals allowed, the
/// pinned ABI mode). RNDNE follows the guide's "round-to-nearest-even
/// semantics" (IEEE 754 roundTiesToEven), so a zero result keeps the sign of
/// S0. Refused (`None`): every NaN, whose result the guide leaves to MODE.IEEE
/// and MODE.DX10_CLAMP.
fn round_f32(kind: VectorUnary, s0: u32) -> Option<u32> {
    let negative = s0 >> 31 == 1;
    let biased = (s0 >> 23) & 0xff;
    let fraction = s0 & 0x007f_ffff;
    if biased == 0xff {
        // Infinity is integral; NaN is refused.
        return (fraction == 0).then_some(s0);
    }
    // |S0| = significand * 2^(power), exactly.
    let (significand, power) = if biased == 0 {
        (u64::from(fraction), -149_i32)
    } else {
        (u64::from(fraction | 0x0080_0000), biased as i32 - 150)
    };
    if power >= 0 {
        return Some(s0);
    }
    let shift = power.unsigned_abs().min(63);
    let whole = significand >> shift;
    let remainder = significand - (whole << shift);
    let half = 1_u64 << (shift - 1);
    let up = match kind {
        VectorUnary::Truncate => false,
        VectorUnary::Ceiling => !negative && remainder != 0,
        VectorUnary::Floor => negative && remainder != 0,
        _ => remainder > half || (remainder == half && whole % 2 == 1),
    };
    let magnitude = whole + u64::from(up);
    let sign = s0 & 0x8000_0000;
    if magnitude == 0 {
        return Some(sign);
    }
    // At most 2^24, so the conversion is exact.
    Some(sign | (magnitude as f32).to_bits())
}

/// Execute original little-endian gfx1030 bytes with the synthetic binding ABI.
///
/// Lanes share a zero-initialized output image for bounded indexed memory
/// operations. Integer operations are exact modulo 2^32.
pub fn execute(code: &[u8], input: &[u32]) -> Result<Vec<u32>, ReferenceError> {
    if input.is_empty() || input.len() > MAX_INPUT_WORDS {
        return Err(error(0, "input word count outside reference limits"));
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(error(0, "instruction stream exceeds reference limit"));
    }
    let program = decode(code)?;
    for instruction in &program {
        match instruction.op {
            Op::End if instruction.offset + instruction.byte_len != code.len() => {
                return Err(error(
                    instruction.offset + instruction.byte_len,
                    "trailing code after s_endpgm",
                ));
            }
            Op::Load {
                resource,
                index,
                width,
                ..
            } if resource != 0
                || (index != 0
                    && !matches!(
                        width,
                        BufferLoadWidth::Dword
                            | BufferLoadWidth::Dwordx2
                            | BufferLoadWidth::Dwordx4
                    )) =>
            {
                return Err(error(
                    instruction.offset,
                    "load outside synthetic binding ABI",
                ));
            }
            Op::Store {
                resource,
                index,
                width,
                ..
            } if resource != 4
                || (index != 0
                    && matches!(width, BufferStoreWidth::Byte | BufferStoreWidth::Short)) =>
            {
                return Err(error(
                    instruction.offset,
                    "store outside synthetic binding ABI",
                ));
            }
            Op::TypedLoad { resource, .. } if resource != 0 => {
                return Err(error(
                    instruction.offset,
                    "typed load outside synthetic binding ABI",
                ));
            }
            Op::TypedStore { resource, .. } if resource != 4 => {
                return Err(error(
                    instruction.offset,
                    "typed store outside synthetic binding ABI",
                ));
            }
            Op::AtomicAdd { resource, .. } | Op::AtomicCmpSwap { resource, .. }
                if resource != 4 =>
            {
                return Err(error(
                    instruction.offset,
                    "store outside synthetic binding ABI",
                ));
            }
            Op::ScalarLoad { resource, .. } if resource != 0 => {
                return Err(error(
                    instruction.offset,
                    "scalar load outside synthetic binding ABI",
                ));
            }
            _ => {}
        }
    }
    if !program
        .last()
        .is_some_and(|instruction| instruction.op == Op::End)
    {
        return Err(error(code.len(), "missing s_endpgm"));
    }
    // Waves are consecutive groups of 32 dispatch indices; a final partial
    // wave has absent lanes, which contribute 0 to compare masks. The output
    // buffer is one dispatch-wide memory image shared by every wave.
    let uses_flat = program
        .iter()
        .any(|instruction| matches!(instruction.op, Op::FlatLoad { .. } | Op::FlatStore { .. }));
    let uses_mubuf = program.iter().any(|instruction| {
        matches!(
            instruction.op,
            Op::Load { .. }
                | Op::Store { .. }
                | Op::TypedLoad { .. }
                | Op::TypedStore { .. }
                | Op::AtomicAdd { .. }
                | Op::AtomicCmpSwap { .. }
        )
    });
    if uses_flat
        && program.iter().any(|instruction| {
            matches!(
                instruction.op,
                Op::ImageSample { .. }
                    | Op::ImageGather4 { .. }
                    | Op::ImageLoad { .. }
                    | Op::ImageStore { .. }
                    | Op::ImageGetResInfo { .. }
            )
        })
    {
        return Err(error(0, "flat and image memory cannot be mixed"));
    }
    if uses_flat && uses_mubuf {
        return Err(error(0, "flat and buffer vector memory cannot be mixed"));
    }
    if program
        .iter()
        .filter(|instruction| matches!(instruction.op, Op::FlatStore { .. }))
        .count()
        > 1
    {
        return Err(error(0, "multiple flat store instructions"));
    }
    let initial_output = if uses_flat || uses_indexed_buffer_memory(&program) {
        0
    } else {
        OUTPUT_POISON
    };
    let words = if uses_flat {
        4 * input.len()
    } else {
        input.len()
    };
    let mut memory = vec![initial_output; words];
    let mut normal_writes = vec![false; words];
    let mut atomic_writes = vec![false; words];
    for (wave_start, wave) in input.chunks(32).enumerate().map(|(n, wave)| (n * 32, wave)) {
        execute_wave(
            &program,
            wave,
            input,
            wave_start,
            &mut memory,
            &mut normal_writes,
            &mut atomic_writes,
        )?;
    }
    Ok(memory)
}

fn error(offset: usize, detail: &'static str) -> ReferenceError {
    ReferenceError { offset, detail }
}

/// Read the consecutive SGPRs of a validated image descriptor.
fn read_descriptor_words(
    scalars: &[Option<u32>; 128],
    base: u8,
    count: usize,
    offset: usize,
) -> Result<Vec<u32>, ReferenceError> {
    (0..count)
        .map(|index| {
            scalars[usize::from(base) + index].ok_or_else(|| {
                error(
                    offset,
                    "image sample reads an uninitialized descriptor SGPR",
                )
            })
        })
        .collect()
}

/// The reference detail string for a texture sampling failure.
fn descriptor_detail(detail: texture_sampling::SamplingError) -> &'static str {
    match detail {
        texture_sampling::SamplingError::InvalidDimensions => "invalid texture dimensions",
        texture_sampling::SamplingError::InvalidMipCount => "invalid mip count",
        texture_sampling::SamplingError::MipOutOfBounds => "selected mip index is out of bounds",
        texture_sampling::SamplingError::InvalidRowPitch => "invalid row pitch for mip level",
        texture_sampling::SamplingError::InvalidOffset => "invalid buffer offset",
        texture_sampling::SamplingError::BufferTooSmall => "buffer is too small for texture layout",
        texture_sampling::SamplingError::NonFiniteCoordinates => "non-finite texture coordinates",
        texture_sampling::SamplingError::InvalidResourceType => {
            "resource descriptor is not a 2D image"
        }
        texture_sampling::SamplingError::InvalidResourceFormat => {
            "resource descriptor is not RGBA8 unorm"
        }
        texture_sampling::SamplingError::InvalidResourceLevel => {
            "unsupported resource level, channel select or base level"
        }
        texture_sampling::SamplingError::InvalidResourceExtent => {
            "resource width or height sets a reserved high bit"
        }
        texture_sampling::SamplingError::UnsupportedSwizzleMode => {
            "resource swizzle mode is not linear"
        }
        texture_sampling::SamplingError::InvalidResourceMinLod => "resource minimum LOD is nonzero",
        texture_sampling::SamplingError::InvalidResourceLevelRange => {
            "resource last level is below base level"
        }
        texture_sampling::SamplingError::ResourceExtensionNonzero => {
            "nonzero 256-bit resource extension words"
        }
        texture_sampling::SamplingError::ResourceUnsupportedBits { .. } => {
            "resource descriptor sets bits the validator does not support"
        }
        texture_sampling::SamplingError::SamplerAddressing => {
            "sampler addressing is not clamp-to-last-texel with normalized coordinates"
        }
        texture_sampling::SamplingError::SamplerFilter => "sampler filtering is not point",
        texture_sampling::SamplingError::SamplerMipFilter => "sampler mip filtering is not point",
        texture_sampling::SamplingError::SamplerLodRange => {
            "sampler LOD range does not cover the resource mip levels"
        }
        texture_sampling::SamplingError::SamplerUnsupportedBits { .. } => {
            "sampler sets bits the validator does not support"
        }
        texture_sampling::SamplingError::InvalidLod => {
            "explicit LOD is not a representable integer mip level"
        }
        texture_sampling::SamplingError::NonFiniteStoreData => {
            "typed image store data is non-finite"
        }
        texture_sampling::SamplingError::StoreOutOfBounds => {
            "typed image store is outside the resource"
        }
    }
}

/// An operation and its span in the original byte stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedInstruction {
    pub offset: usize,
    pub byte_len: usize,
    pub op: Op,
}

/// Decode the supported gfx1030 subset without applying the execution ABI.
///
/// AMD RDNA 2 ISA guide, Instruction Encoding. Identify the forms by bytes
/// and independently extract their variable fields.
///
/// # Errors
///
/// Returns the failing byte offset for an unsupported, truncated
/// or invalid instruction stream.
pub fn decode(code: &[u8]) -> Result<Vec<DecodedInstruction>, ReferenceError> {
    let mut program = Vec::new();
    let mut offset = 0;
    while let Some(bytes) = code.get(offset..).filter(|bytes| !bytes.is_empty()) {
        if bytes.len() < 8
            && bytes.len() >= 4
            && (((u32::from_le_bytes(bytes[..4].try_into().unwrap()) & 0xfc00_0000) == 0xe800_0000)
                || matches!(
                    u32::from_le_bytes(bytes[..4].try_into().unwrap()) & 0xfffc_0000,
                    0xe020_0000
                        | 0xe024_0000
                        | 0xe028_0000
                        | 0xe02c_0000
                        | 0xe030_0000
                        | 0xe060_0000
                        | 0xe068_0000
                        | 0xe070_0000
                ))
        {
            return Err(error(offset, "truncated buffer instruction"));
        }
        if bytes.len() >= 8 {
            let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            if first & 0xfc00_0000 == 0xe800_0000 {
                let second = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                let opcode = ((first >> 16) & 7) | (((second >> 21) & 1) << 3);
                let format = (first >> 19) & 0x7f;
                let components = match opcode & 3 {
                    0 => 1,
                    1 => 2,
                    3 => 4,
                    _ => 0,
                };
                let conversion = match (components, format) {
                    (1, 20..=22) | (2, 62..=64) | (4, 75..=77) => TypedBufferConversion::Identity,
                    (2, 23) => TypedBufferConversion::Unorm16,
                    (2, 24) => TypedBufferConversion::Snorm16,
                    (4, 56) => TypedBufferConversion::Unorm8,
                    (4, 57) => TypedBufferConversion::Snorm8,
                    (4, 65) => TypedBufferConversion::Unorm16,
                    (4, 66) => TypedBufferConversion::Snorm16,
                    _ => return Err(error(offset, "unsupported MTBUF buffer format")),
                };
                if opcode >= 8
                    || matches!(opcode, 2 | 6)
                    || first & 0xffff != 1 << 13
                    || second & 0xffe0_0000 != 0x8000_0000
                {
                    return Err(error(offset, "unsupported MTBUF typed-buffer form"));
                }
                let index = bytes[4];
                let data = bytes[5];
                let resource = bytes[6] * 4;
                if resource > 102
                    || !data.is_multiple_of(components)
                    || data.checked_add(components - 1).is_none()
                {
                    return Err(error(offset, "unsupported MTBUF register operands"));
                }
                let memory_words = components * conversion.bits() / 32;
                let op = if opcode < 4 {
                    Op::TypedLoad {
                        data,
                        index,
                        resource,
                        components,
                        memory_words,
                        conversion,
                    }
                } else {
                    Op::TypedStore {
                        data,
                        index,
                        resource,
                        components,
                        memory_words,
                        conversion,
                    }
                };
                program.push(DecodedInstruction {
                    offset,
                    byte_len: 8,
                    op,
                });
                offset += 8;
                continue;
            }
        }
        if bytes.len() >= 4 {
            let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            if first & 0xfc00_0000 == 0xf800_0000 {
                if bytes.len() < 8 {
                    return Err(error(offset, "truncated graphics export"));
                }
                let sources = u32::from_le_bytes(bytes[4..8].try_into().unwrap()).to_le_bytes();
                let enable = first & 0xf;
                let target_index = ((first >> 4) & 0x3f) as u8;
                let compressed = first & (1 << 10) != 0;
                let done = first & (1 << 11) != 0;
                let valid_mask = first & (1 << 12) != 0;
                let reserved = first & 0x03ff_e000 != 0;
                let target = if target_index == 9
                    && enable == 0
                    && done
                    && valid_mask
                    && !compressed
                    && !reserved
                    && sources == [0; 4]
                {
                    Some(GraphicsExportTarget::Null)
                } else if enable == 0xf && !compressed && !reserved {
                    match target_index {
                        0..=3 if valid_mask => Some(GraphicsExportTarget::RenderTarget {
                            index: target_index,
                            done,
                        }),
                        8 if valid_mask => Some(GraphicsExportTarget::Depth { done }),
                        12 if done && !valid_mask => Some(GraphicsExportTarget::Position0),
                        32..=39 if !done && !valid_mask => {
                            Some(GraphicsExportTarget::Parameter(target_index - 32))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let Some(target) = target else {
                    return Err(error(offset, "unsupported graphics export form"));
                };
                program.push(DecodedInstruction {
                    offset,
                    byte_len: 8,
                    op: Op::GraphicsExport { target, sources },
                });
                offset += 8;
                continue;
            }
            if first & 0xfc03_0000 == 0xc800_0000 || first & 0xfc03_0000 == 0xc801_0000 {
                program.push(DecodedInstruction {
                    offset,
                    byte_len: 4,
                    op: Op::GraphicsInterpolate {
                        phase: if first & 0x0001_0000 == 0 {
                            GraphicsInterpolationPhase::First
                        } else {
                            GraphicsInterpolationPhase::Second
                        },
                        dst: (first >> 18) as u8,
                        coordinate: first as u8,
                        attribute: ((first >> 10) & 0x3f) as u8,
                        component: ((first >> 8) & 3) as u8,
                    },
                });
                offset += 4;
                continue;
            }
        }
        let (op, length) = match bytes {
            [
                0,
                flags @ (0x20 | 0x60),
                opcode @ (0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x60 | 0x68 | 0x70
                | 0x74 | 0x78 | 0xc4 | 0xc8),
                0xe0,
                index,
                data,
                group @ 0..=25,
                0x80,
                ..,
            ] => {
                let (data, index, resource) = (*data, *index, *group * 4);
                let glc = *flags == 0x60;
                let op = match *opcode {
                    0x20 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::U8,
                    },
                    0x24 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::S8,
                    },
                    0x28 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::U16,
                    },
                    0x2c if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::S16,
                    },
                    0x30 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dword,
                    },
                    0x34 if !glc && data.is_multiple_of(2) => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx2,
                    },
                    0x38 if !glc && data.is_multiple_of(4) => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx4,
                    },
                    0x60 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Byte,
                    },
                    0x68 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Short,
                    },
                    0x70 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dword,
                    },
                    0x74 if !glc && data.is_multiple_of(2) => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx2,
                    },
                    0x78 if !glc && data.is_multiple_of(4) => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx4,
                    },
                    0xc4 if data.is_multiple_of(2) => Op::AtomicCmpSwap {
                        data,
                        index,
                        resource,
                        returning: glc,
                    },
                    0xc8 => Op::AtomicAdd {
                        data,
                        index,
                        resource,
                        returning: glc,
                    },
                    _ => {
                        return Err(error(
                            offset,
                            "unsupported MUBUF operand alignment or cache bits",
                        ));
                    }
                };
                (op, 8)
            }
            // SCRATCH loads and stores (guide 9.5 and 12.18.2): signed
            // immediate offset, null SADDR 0x7d, no cache-control or LDS bits.
            [
                offset_lo,
                offset_seg,
                opcode @ (0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x3c | 0x60 | 0x68
                | 0x70 | 0x74 | 0x78 | 0x7c),
                0xdc,
                addr,
                data,
                0x7d,
                vdst,
                ..,
            ] if offset_seg & 0xf0 == 0x40 => {
                let load = matches!(
                    opcode,
                    0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x3c
                );
                let span = match opcode {
                    0x34 | 0x74 => 2,
                    0x3c | 0x7c => 3,
                    0x38 | 0x78 => 4,
                    _ => 1,
                };
                let load_kind = match opcode {
                    0x20 => ScratchLoadKind::U8,
                    0x24 => ScratchLoadKind::S8,
                    0x28 => ScratchLoadKind::U16,
                    0x2c => ScratchLoadKind::S16,
                    0x30 => ScratchLoadKind::Dword,
                    0x34 => ScratchLoadKind::Dwordx2,
                    0x3c => ScratchLoadKind::Dwordx3,
                    _ => ScratchLoadKind::Dwordx4,
                };
                let store_kind = match opcode {
                    0x60 => ScratchStoreKind::Byte,
                    0x68 => ScratchStoreKind::Short,
                    0x70 => ScratchStoreKind::Dword,
                    0x74 => ScratchStoreKind::Dwordx2,
                    0x7c => ScratchStoreKind::Dwordx3,
                    _ => ScratchStoreKind::Dwordx4,
                };
                if load && *data != 0 || !load && *vdst != 0 {
                    return Err(error(offset, "malformed scratch memory operands"));
                }
                let data = if load { *vdst } else { *data };
                if usize::from(data) + usize::from(span as u8) > 256 {
                    return Err(error(offset, "scratch register range exceeds the file"));
                }
                let raw = u16::from(*offset_lo) | (u16::from(*offset_seg & 0x0f) << 8);
                let imm = if raw & 0x800 != 0 {
                    (raw | 0xf000) as i16
                } else {
                    raw as i16
                };
                let op = if load {
                    Op::ScratchLoad {
                        data,
                        addr: *addr,
                        kind: load_kind,
                        imm,
                    }
                } else {
                    Op::ScratchStore {
                        data,
                        addr: *addr,
                        kind: store_kind,
                        imm,
                    }
                };
                (op, 8)
            }
            // FLAT/GLOBAL loads and stores (guide 13.1.x): zero immediate
            // offset, null SADDR 0x7d, no cache-control or LDS bits. SEG=0 is
            // flat and SEG=2 global; both share the synthetic flat space.
            [
                0,
                0x00 | 0x80,
                opcode @ (0x30 | 0x38 | 0x70 | 0x78),
                0xdc,
                addr,
                data,
                0x7d,
                vdst,
                ..,
            ] => {
                let load = matches!(opcode, 0x30 | 0x38);
                let dwords = if matches!(opcode, 0x38 | 0x78) { 4 } else { 1 };
                if load && *data != 0 || !load && *vdst != 0 {
                    return Err(error(offset, "malformed flat memory operands"));
                }
                let data = if load { *vdst } else { *data };
                if usize::from(data) + dwords > 256 || *addr == u8::MAX {
                    return Err(error(offset, "flat register range exceeds the file"));
                }
                let op = if load {
                    Op::FlatLoad {
                        data,
                        addr: *addr,
                        dwords: dwords as u8,
                    }
                } else {
                    Op::FlatStore {
                        data,
                        addr: *addr,
                        dwords: dwords as u8,
                    }
                };
                (op, 8)
            }
            [0x70, 0x3f, 0x8c, 0xbf, ..] => (Op::WaitRead, 4),
            [0x7f, 0xc0, 0x8c, 0xbf, ..] => (Op::WaitScalar, 4),
            [_, _, 0x20 | 0x24 | 0x28 | 0x2c | 0x30, 0xf4] => {
                return Err(error(offset, "truncated scalar load"));
            }
            // SMEM (guide 13.2.1): byte 3 is the encoding and opcode bits 6-7,
            // byte 2 the other opcode bits with GLC clear, SBASE and SDATA
            // across bytes 0 and 1. An even SBASE is an aligned quad.
            [
                low,
                middle @ 0..=0x1f,
                opcode @ (0x20 | 0x24 | 0x28 | 0x2c | 0x30),
                0xf4,
                first,
                second,
                third @ 0..=0x0f,
                selector,
                ..,
            ] if low & 1 == 0 && selector & 1 == 0 => {
                // Opcode byte bits 2-7 are the SMEM op: 8, 9, 10, 11, 12 map
                // to widths 1, 2, 4, 8, 16 (guide Tables 73/74).
                let dwords = 1u8 << ((opcode >> 2) - 8);
                let data = (middle << 2) | (low >> 6);
                let resource = (low & 0x3f) * 2;
                // Guide table 27: two dwords need an even register, four or
                // more need a multiple of four — never a multiple of width.
                if data % dwords.min(4) != 0 || data + dwords > 106 || resource > 100 {
                    return Err(error(offset, "unsupported scalar load registers"));
                }
                let register = match selector >> 1 {
                    125 => None,
                    register @ 0..=105 => Some(register),
                    _ => return Err(error(offset, "unsupported scalar load offset")),
                };
                let immediate = u32::from_le_bytes([*first, *second, *third, 0]);
                (
                    Op::ScalarLoad {
                        data,
                        resource,
                        offset: immediate,
                        register,
                        dwords,
                    },
                    8,
                )
            }
            [0x00, 0x00, 0xfd, 0xbb, ..] => (Op::WaitWrite, 4),
            [0x00, 0x00, 0x81, 0xbf, ..] => (Op::End, 4),
            [
                source,
                3,
                destination @ (0x80..=0xeb | 0xfc | 0xfe..=0xff),
                0xbe,
                tail @ ..,
            ] => {
                let (source, length) = decode_scalar(*source, tail, offset)?;
                (Op::ScalarMove(destination & 0x7f, source), length)
            }
            // SOP1: ENCODING 0b10_1111101 in bits 23-31, SDST in 16-22 (s0-s105
            // only), OP in 8-15.
            [
                source,
                op @ (7 | 11 | 13 | 15 | 17 | 19 | 21 | 23 | 25 | 26 | 52 | 60..=71),
                destination @ 0x80..=0xe9,
                0xbe,
                tail @ ..,
            ] => {
                let kind = match op {
                    7 => ScalarUnary::Not,
                    11 => ScalarUnary::ReverseBits,
                    13 => ScalarUnary::CountZeros,
                    15 => ScalarUnary::CountOnes,
                    17 => ScalarUnary::FindFirstZero,
                    19 => ScalarUnary::FindFirstOne,
                    21 => ScalarUnary::FindLastBit,
                    23 => ScalarUnary::FindLastSignBit,
                    25 => ScalarUnary::SignExtendByte,
                    26 => ScalarUnary::SignExtendShort,
                    // The twelve EXEC-writing forms of guide 12.3, printed
                    // pages 120-122.
                    60 => ScalarUnary::AndSaveExec,
                    61 => ScalarUnary::OrSaveExec,
                    62 => ScalarUnary::XorSaveExec,
                    63 => ScalarUnary::Andn2SaveExec,
                    64 => ScalarUnary::Orn2SaveExec,
                    65 => ScalarUnary::NandSaveExec,
                    66 => ScalarUnary::NorSaveExec,
                    67 => ScalarUnary::XnorSaveExec,
                    68 => ScalarUnary::Andn1SaveExec,
                    69 => ScalarUnary::Orn1SaveExec,
                    70 => ScalarUnary::Andn1Wrexec,
                    71 => ScalarUnary::Andn2Wrexec,
                    _ => ScalarUnary::Absolute,
                };
                // SAVEEXEC / WREXEC have their own operand domain. The eleven
                // integer unary forms in this subset cannot source VCC.
                if *op < 60 && matches!(source, 106 | 107) {
                    return Err(error(offset, "unsupported scalar unary VCC source"));
                }
                let (source, length) = decode_scalar(*source, tail, offset)?;
                (Op::ScalarUnary(kind, destination & 0x7f, source), length)
            }
            // SOPC: ENCODING 0b10_1111110 in bits 23-31, OP in 16-22 (guide
            // 13.1.4); 0-5 signed and 6-11 unsigned EQ, LG, GT, GE, LT, LE.
            [left, right, op @ 0..=11, 0xbf, tail @ ..] if (*left, *right) != (255, 255) => {
                let (left, left_length) = decode_scalar(*left, tail, offset)?;
                let (right, right_length) = decode_scalar(*right, tail, offset)?;
                // VOPC relation offsets: LT 1, EQ 2, LE 3, GT 4, NE 5, GE 6.
                let relation = [2, 5, 4, 6, 1, 3][usize::from(op % 6)];
                let comparison = Comparison {
                    offset: relation,
                    signed: *op < 6,
                };
                let op = if relation == 2 {
                    Op::CompareEqual(left, right)
                } else {
                    Op::ScalarCompare(comparison, left, right)
                };
                (op, left_length.max(right_length))
            }
            // SOPC bit tests (guide §12.4): opcodes 12-13 B32, 14-15 B64.
            [left, right, op @ 12..=15, 0xbf, ..]
                if (*op < 14 && *left <= 105
                    || *op >= 14 && *left <= 104 && left.is_multiple_of(2))
                    && *right <= 105 =>
            {
                (
                    Op::ScalarBitTest {
                        expected_bit: !op.is_multiple_of(2),
                        wide: *op >= 14,
                        src0: *left,
                        src1: *right,
                    },
                    4,
                )
            }
            // SOPC 64-bit unsigned equality compares (guide §12.4): opcodes 18-19.
            [left, right, op @ 18..=19, 0xbf, ..]
                if *left <= 104
                    && left.is_multiple_of(2)
                    && *right <= 104
                    && right.is_multiple_of(2) =>
            {
                (
                    Op::ScalarCompare64 {
                        not_equal: *op == 19,
                        src0: *left,
                        src1: *right,
                    },
                    4,
                )
            }
            // SOPK (guide 13.1.2): ENCODING 0b1011 in bits 28-31, OP 23-27,
            // SDST 16-22 (s0-s105 only), SIMM16 0-15. The format never takes
            // a literal dword (guide 12.2), so the word is always 4 bytes.
            [lo, hi, low, high @ 0xb0..=0xb8, ..]
                if low & 0x7f <= 105 && matches!((high & 0xf) << 1 | low >> 7, 0 | 2..=16) =>
            {
                let kind = match (high & 0xf) << 1 | low >> 7 {
                    0 => ScalarImmediate::Move,
                    2 => ScalarImmediate::ConditionalMove,
                    // EQ, LG, GT, GE, LT, LE as VOPC relation offsets (see SOPC).
                    op @ 3..=14 => ScalarImmediate::Compare(Comparison {
                        offset: [2, 5, 4, 6, 1, 3][usize::from((op - 3) % 6)],
                        signed: op <= 8,
                    }),
                    15 => ScalarImmediate::Add,
                    _ => ScalarImmediate::Multiply,
                };
                let simm16 = u16::from_le_bytes([*lo, *hi]);
                (Op::ScalarImmediate(kind, low & 0x7f, simm16), 4)
            }
            // SOP2: OP in bits 23-29, SDST in bits 16-22, SSRC1, SSRC0.
            [left, right, low, high @ 0x80..=0xbf, tail @ ..]
                if (*left, *right) != (255, 255)
                    && low & 0x7f <= 105
                    && matches!(
                        (high & 0x3f) << 1 | low >> 7,
                        0..=10 | 14 | 16 | 18 | 20 | 22 | 24 | 26 | 28 | 30 | 32 | 34
                            | 36 | 38..=40 | 44 | 46..=49 | 53 | 54
                    ) =>
            {
                let kind = match (high & 0x3f) << 1 | low >> 7 {
                    0 => ScalarAlu::Add,
                    1 => ScalarAlu::Subtract,
                    2 => ScalarAlu::AddSigned,
                    3 => ScalarAlu::SubtractSigned,
                    4 => ScalarAlu::AddWithCarry,
                    5 => ScalarAlu::SubtractWithBorrow,
                    6 => ScalarAlu::Minimum { signed: true },
                    7 => ScalarAlu::Minimum { signed: false },
                    8 => ScalarAlu::Maximum { signed: true },
                    9 => ScalarAlu::Maximum { signed: false },
                    10 => ScalarAlu::Select,
                    14 => ScalarAlu::And,
                    16 => ScalarAlu::Or,
                    18 => ScalarAlu::Xor,
                    20 => ScalarAlu::AndNot,
                    22 => ScalarAlu::OrNot,
                    24 => ScalarAlu::Nand,
                    26 => ScalarAlu::Nor,
                    28 => ScalarAlu::Xnor,
                    30 => ScalarAlu::ShiftLeft,
                    32 => ScalarAlu::ShiftRight,
                    34 => ScalarAlu::ArithmeticShiftRight,
                    36 => ScalarAlu::BitfieldMask,
                    38 => ScalarAlu::Multiply,
                    39 => ScalarAlu::BitfieldExtract { signed: false },
                    40 => ScalarAlu::BitfieldExtract { signed: true },
                    44 => ScalarAlu::AbsoluteDifference,
                    op @ 46..=49 => ScalarAlu::ShiftLeftAdd(op - 45),
                    53 => ScalarAlu::MultiplyHigh { signed: false },
                    _ => ScalarAlu::MultiplyHigh { signed: true },
                };
                let (left, left_length) = decode_scalar(*left, tail, offset)?;
                let (right, right_length) = decode_scalar(*right, tail, offset)?;
                (
                    Op::Scalar(kind, low & 0x7f, left, right),
                    left_length.max(right_length),
                )
            }
            [
                lo,
                hi,
                opcode @ (0x82 | 0x84 | 0x86 | 0x87 | 0x88 | 0x89),
                0xbf,
                ..,
            ] => {
                let words = i16::from_le_bytes([*lo, *hi]);
                let target = usize::try_from(offset as i64 + 4 + i64::from(words) * 4)
                    .map_err(|_| error(offset, "branch target is outside the stream"))?;
                (
                    Op::Branch {
                        target,
                        condition: match opcode {
                            0x84 => BranchCondition::SccZero,
                            0x86 => BranchCondition::VccZero,
                            0x87 => BranchCondition::VccNonzero,
                            0x88 => BranchCondition::ExecZero,
                            0x89 => BranchCondition::ExecNonzero,
                            _ => BranchCondition::Always,
                        },
                    },
                    4,
                )
            }
            [first, second, third, opcode, ..]
                if matches!(opcode & 0xfe, 0x2c | 0x30 | 0x34 | 0x36 | 0x38 | 0x3a)
                    && second & 1 != 0 =>
            {
                let kind = match opcode & 0xfe {
                    0x34 => VectorAlu::ShiftLeft,
                    0x2c => VectorAlu::ShiftRight,
                    0x30 => VectorAlu::ArithmeticShiftRight,
                    0x36 => VectorAlu::And,
                    0x38 => VectorAlu::Or,
                    _ => VectorAlu::Xor,
                };
                let dst = (third >> 1) | ((opcode & 1) << 7);
                let src1 = (second >> 1) | ((third & 1) << 7);
                (Op::Vector(kind, dst, *first, src1), 4)
            }
            // VOP3 V_MED3_F32 (opcode 343): three narrowed float sources with
            // per-source ABS/NEG; OP_SEL, CLAMP and OMOD are refused.
            [
                dst,
                modifier_byte,
                0x57,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                if modifier_byte & 0xf8 != 0 || flags & 0x18 != 0 {
                    return Err(error(offset, "unsupported VOP3 output modifiers"));
                }
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                    u16::from(hi >> 2) | (u16::from(flags & 7) << 6),
                ];
                let mut sources = [None, None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 float source"));
                }
                (
                    Op::VectorTernaryVop3(
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        sources[2].unwrap(),
                        abs,
                        neg,
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 V_MUL_LEGACY_F32 (opcode 263 = VOP2 opcode 7 + 0x100):
            // the scoped form accepts VGPR, normal SGPR/vcc_lo and one literal
            // source, transports per-source ABS/NEG and refuses OP_SEL, CLAMP,
            // OMOD, inline constants, two literals and a nonzero SRC2 field.
            [
                dst,
                modifier_byte,
                7,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                if modifier_byte & 0xf8 != 0 || flags & 0x18 != 0 {
                    return Err(error(offset, "unsupported VOP3 output modifiers"));
                }
                if abs & 4 != 0 || neg & 4 != 0 {
                    return Err(error(offset, "unsupported VOP3 SRC2 modifier"));
                }
                // SRC2 is unused by this two-source form and must select inline zero.
                if u16::from(hi >> 2) | (u16::from(flags & 7) << 6) != 128 {
                    return Err(error(offset, "unsupported VOP3 SRC2 source"));
                }
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ];
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 float source"));
                }
                (
                    Op::VectorFloatVop3(
                        VectorFloat::MultiplyLegacy,
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        abs,
                        neg,
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 arithmetic (opcodes 306-309): default modifier
            // fields only, narrowed float sources and SRC2 inline zero.
            [
                dst,
                modifier_byte,
                op_low @ (0x32..=0x3a),
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags & 0xf8 != 0 || hi & 0xfc != 0 || flags & 7 != 2 {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let kind = match op_low {
                    0x32 => VectorF16::Add,
                    0x33 => VectorF16::Subtract,
                    0x34 => VectorF16::SubtractReverse,
                    0x35 => VectorF16::Multiply,
                    0x36 => VectorF16::MultiplyAdd,
                    0x39 => VectorF16::Maximum,
                    0x3a => VectorF16::Minimum,
                    _ => return Err(error(offset, "unsupported VOP3 binary16 opcode")),
                };
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ];
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorF16Vop3(kind, *dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 three-source binary16 fused multiply-add (opcode 843):
            // default modifier fields and the narrowed float source domain.
            [
                dst,
                modifier_byte,
                op_low @ (0x4b | 0x51 | 0x54 | 0x57),
                0xd7,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags & 0xf8 != 0 {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let kind = match op_low {
                    0x4b => VectorF16Triple::Fma,
                    0x51 => VectorF16Triple::Min3,
                    0x54 => VectorF16Triple::Max3,
                    _ => VectorF16Triple::Med3,
                };
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                    u16::from(hi >> 2) | (u16::from(flags & 7) << 6),
                ];
                let mut sources = [None, None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorF16TernaryVop3(
                        kind,
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        sources[2].unwrap(),
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 bitwise pack (opcode 785): default modifier fields,
            // narrowed float sources and SRC2 inline zero.
            [
                dst,
                modifier_byte,
                0x11,
                0xd7,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags & 0xf8 != 0 || hi & 0xfc != 0 || flags & 7 != 2 {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ]
                .into_iter()
                .enumerate()
                {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorPackF16Vop3(*dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 multiply by a power of two (opcode 315): default
            // modifier fields and the narrowed float source domain.
            [
                dst,
                modifier_byte,
                0x3b,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags & 0xf8 != 0 || hi & 0xfc != 0 || flags & 7 != 2 {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ]
                .into_iter()
                .enumerate()
                {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorLdexpF16Vop3(*dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // Guide §§12.7.1, 12.9.1, 12.12 and 13.3.4: VOP3A extends
            // VOP2 by 0x100 and preserves the VOPC opcode. This subset
            // fixes unused SRC2 to inline 0 and excludes FP ABS/NEG/OMOD,
            // halfword OP_SEL, and CLAMP (integer saturation or FP compare
            // exceptions, §6.5).
            [
                dst,
                modifier_byte,
                op,
                tag @ 0xd4..=0xd7,
                lo,
                middle,
                hi,
                flags,
                ..,
            ] if middle & 1 != 0 => {
                let src0 = CompareSource::Vector(*lo);
                let src1 = (middle >> 1) | ((hi & 1) << 7);
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                let float = matches!(op, 0..=15);
                let opcode = u16::from(*op) | (u16::from(*tag & 3) << 8);
                let src2 = (hi >> 2) | ((flags & 3) << 6);
                let int3_valid =
                    *modifier_byte == 0 && flags >> 3 == 0 && hi & 2 != 0 && flags & 4 != 0;
                // SRC2 is inline zero, OMOD/CLAMP/OP_SEL are clear, and the
                // unused third input has neither ABS nor NEG. For integer
                // compares every input modifier is clear as well.
                let modifiers_valid = flags & 0x9f == 0x02
                    && hi & 0xfc == 0
                    && modifier_byte & 0xf8 == 0
                    && abs & 4 == 0
                    && neg & 4 == 0
                    && (float || (abs == 0 && neg == 0));
                // FP arithmetic ops tolerate CLAMP (modifier_byte bit 7):
                // per §6.5 clamp is integer saturation / FP-compare
                // exception behaviour, a no-op on FP ALU results — the
                // decoder's vop3_vgpr2_sources admits it there for guest
                // LLPC output. Compares and integer ops stay strict.
                let modifiers_valid_float_clamp = matches!(flags & 0x9f, 0x00 | 0x02)
                    && hi & 0xfc == 0
                    && modifier_byte & 0x78 == 0
                    && abs & 4 == 0
                    && neg & 4 == 0
                    && (float || (abs == 0 && neg == 0));
                match tag {
                    0xd5 if opcode == 257
                        && *modifier_byte == 0
                        && flags >> 3 == 0
                        && hi & 2 != 0
                        && src2 == 106 =>
                    {
                        (
                            Op::VectorInteger(VectorInteger::Select, *dst, src0, src1),
                            8,
                        )
                    }
                    0xd5 if matches!(opcode, 296..=298)
                        && *modifier_byte == 106
                        && flags >> 3 == 0
                        && hi & 2 != 0
                        && src2 == 106 =>
                    {
                        (
                            Op::VectorInteger(
                                VectorInteger::from_opcode(*op)
                                    .ok_or_else(|| error(offset, "unsupported VOP3SDST opcode"))?,
                                *dst,
                                src0,
                                src1,
                            ),
                            8,
                        )
                    }
                    0xd4 if modifiers_valid
                        && hi & 2 != 0
                        && matches!(
                            op,
                            128..=135 | 137..=142 | 160..=167 | 169..=174 | 192..=199 | 224..=231
                        )
                        && *dst <= 106
                        && (!matches!(op, 160..=167 | 224..=231)
                            || (*lo != 255 && src1 != 255)) =>
                    {
                        let (width, signed) = match op {
                            128..=135 => (CompareWidth::Word, true),
                            137..=142 => (CompareWidth::Half, true),
                            160..=167 => (CompareWidth::Double, true),
                            169..=174 => (CompareWidth::Half, false),
                            224..=231 => (CompareWidth::Double, false),
                            _ => (CompareWidth::Word, false),
                        };
                        (
                            Op::CompareVop3 {
                                dst: *dst,
                                comparison: Comparison {
                                    offset: op & 7,
                                    signed,
                                },
                                width,
                                src0,
                                src1,
                                abs,
                                neg,
                            },
                            8,
                        )
                    }
                    0xd4 if modifiers_valid && hi & 2 != 0 && float && *dst <= 106 => (
                        Op::CompareVop3 {
                            dst: *dst,
                            comparison: Comparison {
                                offset: *op,
                                signed: false,
                            },
                            width: CompareWidth::Binary32,
                            src0,
                            src1,
                            abs,
                            neg,
                        },
                        8,
                    ),
                    0xd5..=0xd7
                        if int3_valid && VectorIntegerTernary::from_opcode(opcode).is_some() =>
                    {
                        (
                            Op::VectorIntegerTernary(
                                VectorIntegerTernary::from_opcode(opcode).unwrap(),
                                *dst,
                                *lo,
                                src1,
                                src2,
                            ),
                            8,
                        )
                    }
                    0xd5 if modifiers_valid_float_clamp
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && matches!(op, 3..=5 | 8 | 15 | 16) =>
                    {
                        let kind = VectorFloat::from_opcode(*op)
                            .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?;
                        (
                            Op::VectorFloatVop3(
                                kind,
                                *dst,
                                CompareSource::Vector(*lo),
                                CompareSource::Vector(src1),
                                0,
                                0,
                            ),
                            8,
                        )
                    }
                    0xd5 if modifiers_valid
                        && abs == 0
                        && neg == 0
                        && matches!(
                            op,
                            133 | 134 | 138..=141 | 145..=148 | 161..=164 | 183..=187
                                | 208..=211 | 217..=223
                        )
                        && middle >> 1 == 0
                        && hi & 3 == 1 =>
                    {
                        let kind = VectorUnary::from_opcode(*op - 128)
                            .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?;
                        (Op::VectorUnary(kind, *dst, src0), 8)
                    }
                    0xd5 if modifiers_valid
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && matches!(op, 22 | 24 | 26..=29) =>
                    {
                        let operator = match op {
                            22 => VectorAlu::ShiftRight,
                            24 => VectorAlu::ArithmeticShiftRight,
                            26 => VectorAlu::ShiftLeft,
                            27 => VectorAlu::And,
                            28 => VectorAlu::Or,
                            _ => VectorAlu::Xor,
                        };
                        (Op::Vector(operator, *dst, *lo, src1), 8)
                    }
                    0xd5 if modifiers_valid && hi & 2 != 0 && abs == 0 && neg == 0 && *op == 37 => {
                        (Op::Add(*dst, *lo, src1), 8)
                    }
                    0xd5 if modifiers_valid
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && !matches!(opcode, 257 | 296..=298) =>
                    {
                        (
                            Op::VectorInteger(
                                VectorInteger::from_opcode(*op)
                                    .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?,
                                *dst,
                                src0,
                                src1,
                            ),
                            8,
                        )
                    }
                    _ => return Err(error(offset, "unsupported VOP3 opcode or destination")),
                }
            }
            // VOPC (bits 31-25 = 0b0111110): SRC0 bits 0-8, VSRC1 bits 9-16, OP bits 17-24.
            [lo, packed, upper, tag @ 0x7c..=0x7d, tail @ ..]
                if CompareWidth::from_opcode(
                    (u16::from(*tag & 1) << 7) | u16::from(*upper >> 1),
                )
                .is_some()
                    || matches!(
                        (u16::from(*tag & 1) << 7) | u16::from(*upper >> 1),
                        17..=20 | 22
                    ) =>
            {
                let opcode = (u16::from(*tag & 1) << 7) | u16::from(*upper >> 1);
                let kill_compare = matches!(opcode, 17..=20 | 22);
                let (comparison, width) =
                    CompareWidth::from_opcode(if kill_compare { opcode - 16 } else { opcode })
                        .unwrap();
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                // docs/shaders/vector-compare.md subset: no literal for 16-bit;
                // 64-bit takes v[n:n+1] (n <= 254), s[2k:2k+1] (k <= 52) or
                // an inline integer, with VSRC1 v[m:m+1] (m <= 254).
                let accepted = if kill_compare && selector < 256 {
                    false
                } else {
                    match width {
                        CompareWidth::Half => selector != 255,
                        CompareWidth::Word => true,
                        // No integer inline constant for a float compare (#786).
                        CompareWidth::Binary32 => !(128..=208).contains(&selector),
                        CompareWidth::Double => {
                            vsrc1 != 255
                                && matches!(selector, 0..=104 | 128..=208 | 256..=510)
                                && (selector >= 128 || selector % 2 == 0)
                        }
                    }
                };
                if !accepted {
                    return Err(error(offset, "unsupported VOPC source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOPC source")?;
                let op = if kill_compare {
                    Op::GraphicsCompareExec(comparison, width, src0, vsrc1)
                } else if width == CompareWidth::Word {
                    Op::Compare(comparison, src0, vsrc1)
                } else {
                    Op::WideCompare(comparison, width, src0, vsrc1)
                };
                (op, length)
            }
            // VOP2 binary32 forms (bit 31 = 0), same fields as the integer forms.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorFloat::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorFloat::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary32 source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorFloat(kind, dst, src0, vsrc1), length)
            }
            // VOP2 binary16 forms: same fields; inline integer constants are
            // refused for the float source.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorF16::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorF16::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary16 source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorF16(kind, dst, src0, vsrc1), length)
            }
            // VOP2 integer forms (bit 31 = 0): OP bits 25-30, VDST 17-24,
            // VSRC1 9-16, SRC0 0-8.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorInteger::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorInteger::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorInteger(kind, dst, src0, vsrc1), length)
            }
            // PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2 (bits 9-16), SDST in
            // bits 17-24 (s0-s105 only, as for the SOP1 forms).
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if (packed >> 1) | ((upper & 1) << 7) == 2
                    && ((upper >> 1) | ((tag & 1) << 7)) <= 105 =>
            {
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP1 source")?;
                (Op::ReadFirstLane(dst, src0), length)
            }            // VOP1 integer forms (bits 31-25 = 0b0111111): VDST bits 17-24,
            // OP 9-16, SRC0 0-8.
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if VectorUnary::from_opcode((packed >> 1) | ((upper & 1) << 7)).is_some() =>
            {
                let kind = VectorUnary::from_opcode((packed >> 1) | ((upper & 1) << 7)).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if kind.is_float() && (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary32 source"));
                }
                let (src0, length) = decode_vop1_source(kind, *lo, *packed, tail, offset)?;
                (Op::VectorUnary(kind, dst, src0), length)
            }
            // v_swap_b32: SRC0 must be a VGPR (256-511), since it is written.
            [lo, packed, upper, tag @ 0x7e..=0x7f, ..]
                if (packed >> 1) | ((upper & 1) << 7) == 101 =>
            {
                if packed & 1 == 0 {
                    return Err(error(offset, "v_swap_b32 SRC0 is not a VGPR"));
                }
                (Op::Swap((upper >> 1) | ((tag & 1) << 7), *lo), 4)
            }
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if packed & 0xfe == 2 && upper & 1 == 0 =>
            {
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if selector <= 106 {
                    // VOP1 SRC0 0-105 selects a normal SGPR, 106 vcc_lo.
                    program.push(DecodedInstruction {
                        offset,
                        byte_len: 4,
                        op: Op::MoveScalar(dst, *lo),
                    });
                    offset += 4;
                    continue;
                }
                let (src, length) = match selector {
                    128..=192 => (Source::Immediate(u32::from(selector - 128)), 4),
                    193..=208 => (
                        Source::Immediate(0_u32.wrapping_sub(u32::from(selector - 192))),
                        4,
                    ),
                    240 => (Source::Immediate(0.5f32.to_bits()), 4),
                    242 => (Source::Immediate(1.0f32.to_bits()), 4),
                    255 => {
                        let literal = tail
                            .first_chunk::<4>()
                            .ok_or_else(|| error(offset, "truncated literal"))?;
                        (Source::Immediate(u32::from_le_bytes(*literal)), 8)
                    }
                    256..=511 => (Source::Register(*lo), 4),
                    _ => return Err(error(offset, "unsupported VOP1 source")),
                };
                (Op::Move(dst, src), length)
            }
            // VOP3P (guide 13.3.6, printed pages 263-265): ENCODING 0b110011
            // in byte 3, VDST in byte 0, the modifier byte 1 (OP_SEL_HI2
            // default 1, NEG_HI/OP_SEL/CLAMP clear), OP[6:0] in byte 2 and the
            // three 9-bit selectors, OP_SEL_HI and NEG in the second dword.
            [dst, mods, op, 0xcc..=0xcf, lo, middle, high, flags, ..] => {
                let f16 = matches!(op, 14..=18);
                let dot = matches!(op, 20..=25);
                // Byte 1 of the first word is bits 15:8: NEG_HI in 10:8,
                // OP_SEL in 13:11 (bit 3-5), OP_SEL_HI2 in 14 (bit 6) and
                // CLAMP in 15 (bit 7). The second word's flags byte carries
                // OP_SEL_HI for SRC1 (bit 4) and SRC2 (bit 3) and NEG in 5-7.
                let select_low = (*mods >> 3) & 7;
                let select_high =
                    ((*flags >> 3) & 1) | (((*flags >> 4) & 1) << 1) | (((*mods >> 6) & 1) << 2);
                let clamp = *mods & 0x80 != 0;
                let low_neg = (*flags >> 5) & 7;
                let high_neg = *mods & 7;
                if dot {
                    if *mods != 0x40 || *flags >> 3 != 3 {
                        return Err(error(offset, "unsupported VOP3P selection or clamp fields"));
                    }
                } else {
                    if !f16 && (low_neg != 0 || high_neg != 0) {
                        return Err(error(offset, "unsupported VOP3P negate modifiers"));
                    }
                    if clamp && !matches!(op, 0 | 2 | 3 | 9 | 10 | 11 | 14..=18) {
                        return Err(error(offset, "unsupported VOP3P clamp"));
                    }
                }
                let (select_low, select_high) = if !dot && !matches!(op, 0 | 9 | 14) {
                    (select_low & 0b011, (select_high & 0b011) | 0b100)
                } else {
                    (select_low, select_high)
                };
                let select = PackedSelect {
                    low: select_low,
                    high: select_high,
                    clamp,
                };
                let src0 = u16::from(*lo) | (u16::from(*middle & 1) << 8);
                let src1 = u16::from(*middle >> 1) | (u16::from(*high & 3) << 7);
                let src2 = u16::from(*high >> 2) | (u16::from(*flags & 7) << 6);
                // The batches read VGPRs only; the two-source forms keep the
                // unused SRC2 selector fields and source at their defaults.
                if src0 < 256 || src1 < 256 {
                    return Err(error(offset, "unsupported VOP3P source"));
                }
                if !dot && !matches!(op, 0 | 9 | 14) && src2 != 128 {
                    return Err(error(offset, "unsupported VOP3P SRC2 source"));
                }
                if f16 {
                    let kind = match op {
                        14 => None,
                        15 => Some(PackedF16::Add),
                        16 => Some(PackedF16::Mul),
                        17 => Some(PackedF16::Min),
                        18 => Some(PackedF16::Max),
                        _ => unreachable!("the VOP3P FP16 opcodes are 14-18"),
                    };
                    if let Some(kind) = kind {
                        (
                            Op::PackedF16(
                                kind, *dst, src0 as u8, src1 as u8, low_neg, high_neg, select,
                            ),
                            8,
                        )
                    } else {
                        if src2 < 256 {
                            return Err(error(offset, "unsupported VOP3P source"));
                        }
                        (
                            Op::PackedF16Fma(
                                *dst, src0 as u8, src1 as u8, src2 as u8, low_neg, high_neg, select,
                            ),
                            8,
                        )
                    }
                } else {
                    let dot = match op {
                        20 => Some(PackedDot::Dot2I16),
                        21 => Some(PackedDot::Dot2U16),
                        22 => Some(PackedDot::Dot4I8),
                        23 => Some(PackedDot::Dot4U8),
                        24 => Some(PackedDot::Dot8I4),
                        25 => Some(PackedDot::Dot8U4),
                        _ => None,
                    };
                    if let Some(dot) = dot {
                        if src2 < 256 {
                            return Err(error(offset, "unsupported VOP3P source"));
                        }
                        (
                            Op::PackedDot(dot, *dst, src0 as u8, src1 as u8, src2 as u8),
                            8,
                        )
                    } else {
                        let mad = matches!(op, 0 | 9);
                        let kind = match op {
                            0 => PackedAlu::MultiplyAddI16,
                            1 => PackedAlu::MultiplyLowU16,
                            2 => PackedAlu::AddI16,
                            3 => PackedAlu::SubI16,
                            4 => PackedAlu::ShiftLeftB16,
                            5 => PackedAlu::ShiftRightB16,
                            6 => PackedAlu::ArithmeticShiftRightI16,
                            7 => PackedAlu::MaxI16,
                            8 => PackedAlu::MinI16,
                            9 => PackedAlu::MultiplyAddU16,
                            10 => PackedAlu::AddU16,
                            11 => PackedAlu::SubU16,
                            12 => PackedAlu::MaxU16,
                            13 => PackedAlu::MinU16,
                            _ => return Err(error(offset, "unsupported VOP3P opcode")),
                        };
                        if mad {
                            if src2 < 256 {
                                return Err(error(offset, "unsupported VOP3P source"));
                            }
                            (
                                Op::PackedMad(
                                    kind, *dst, src0 as u8, src1 as u8, src2 as u8, select,
                                ),
                                8,
                            )
                        } else {
                            (Op::Packed(kind, *dst, src0 as u8, src1 as u8, select), 8)
                        }
                    }
                }
            }
            // DS indexed forms (guide 13.5): bit 16 is reserved clear and bit
            // 17 GDS is outside the LDS subset. The second word is byte-wise
            // ADDR, DATA0, DATA1, VDST.
            [offset0, offset1, op_lo, op_hi, addr, data0, data1, vdst, ..]
                if op_hi & 0xfc == 0xd8 && op_lo & 3 == 0 =>
            {
                let opcode = ((op_hi & 3) << 6) | (op_lo >> 2);
                let combined = u16::from_le_bytes([*offset0, *offset1]);
                let op = match opcode {
                    53 if *data0 == 0 && *data1 == 0 => {
                        if combined >> 13 == 6 && combined % 32 != 0 {
                            return Err(error(offset, "unsupported masked DS_SWIZZLE rotate"));
                        }
                        Op::DataShareSwizzle {
                            dst: *vdst,
                            data: *addr,
                            pattern: combined,
                        }
                    }
                    178 | 179 if *data1 == 0 => Op::DataSharePermute {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        scatter: opcode == 178,
                    },
                    176 if *addr == 0 && *data1 == 0 && *vdst == 0 => Op::DataShareWriteAddTid {
                        data0: *data0,
                        offset: combined,
                    },
                    177 if *addr == 0 && *data0 == 0 && *data1 == 0 => Op::DataShareReadAddTid {
                        dst: *vdst,
                        offset: combined,
                    },
                    12 | 16 | 17 | 44 | 45 | 48 | 49
                        if (opcode != 45 || *data1 == 0) && (opcode >= 44 || *vdst == 0) =>
                    {
                        let op = match opcode {
                            12 | 44 => DataShareExchangeOp::MaskedOr,
                            16 | 48 => DataShareExchangeOp::CompareStore,
                            17 | 49 => DataShareExchangeOp::CompareStoreF32,
                            _ => DataShareExchangeOp::Exchange,
                        };
                        Op::DataShareAtomicExchange {
                            op,
                            dst: (opcode >= 44).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            data1: (opcode != 45).then_some(*data1),
                            offset: combined,
                        }
                    }
                    1..=4 | 33..=36 if *data1 == 0 && (opcode >= 33 || *vdst == 0) => {
                        let op = match opcode {
                            1 | 33 => DataShareArithmeticOp::Sub,
                            2 | 34 => DataShareArithmeticOp::Rsub,
                            3 | 35 => DataShareArithmeticOp::Inc,
                            _ => DataShareArithmeticOp::Dec,
                        };
                        Op::DataShareAtomicArithmetic {
                            op,
                            dst: (opcode >= 33).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    5..=8 | 37..=40 if *data1 == 0 && (opcode >= 37 || *vdst == 0) => {
                        let op = match opcode {
                            5 | 37 => DataShareMinMaxOp::MinI32,
                            6 | 38 => DataShareMinMaxOp::MaxI32,
                            7 | 39 => DataShareMinMaxOp::MinU32,
                            _ => DataShareMinMaxOp::MaxU32,
                        };
                        Op::DataShareAtomicMinMax {
                            op,
                            dst: (opcode >= 37).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    9..=11 | 41..=43 if *data1 == 0 && (opcode >= 41 || *vdst == 0) => {
                        let op = match opcode {
                            9 | 41 => DataShareBitwiseOp::And,
                            10 | 42 => DataShareBitwiseOp::Or,
                            _ => DataShareBitwiseOp::Xor,
                        };
                        Op::DataShareAtomicBitwise {
                            op,
                            dst: (opcode >= 41).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    0 => Op::DataShareAtomicAdd {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    21 | 85 if *data1 == 0 && (opcode == 85 || *vdst == 0) => {
                        Op::DataShareAtomicAddF32 {
                            dst: (opcode == 85).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    13 => Op::DataShareWrite {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    30 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteNarrow {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: DataShareWriteWidth::Byte,
                    },
                    31 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteNarrow {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: DataShareWriteWidth::Halfword,
                    },
                    160 | 161 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteD16High {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: if opcode == 160 {
                            DataShareWriteWidth::Byte
                        } else {
                            DataShareWriteWidth::Halfword
                        },
                    },
                    14 | 15 if opcode == 14 || *vdst == 0 => Op::DataShareWrite2 {
                        addr: *addr,
                        data0: *data0,
                        data1: *data1,
                        offset0: *offset0,
                        offset1: *offset1,
                        stride_bytes: if opcode == 15 { 256 } else { 4 },
                    },
                    32 => Op::DataShareAtomicAddReturn {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    54 => Op::DataShareRead {
                        dst: *vdst,
                        addr: *addr,
                        offset: combined,
                    },
                    57..=60 => {
                        if *data0 != 0 || *data1 != 0 {
                            return Err(error(
                                offset,
                                "DS narrow read opcode requires DATA0 == 0 && DATA1 == 0",
                            ));
                        }
                        Op::DataShareReadNarrow {
                            dst: *vdst,
                            addr: *addr,
                            offset: combined,
                            width: match opcode {
                                57 => DataShareReadWidth::I8,
                                58 => DataShareReadWidth::U8,
                                59 => DataShareReadWidth::I16,
                                60 => DataShareReadWidth::U16,
                                _ => unreachable!(),
                            },
                        }
                    }
                    162..=167 if *data0 == 0 && *data1 == 0 => Op::DataShareReadD16 {
                        dst: *vdst,
                        addr: *addr,
                        offset: combined,
                        width: match opcode {
                            162 | 163 => DataShareReadWidth::U8,
                            164 | 165 => DataShareReadWidth::I8,
                            166 | 167 => DataShareReadWidth::U16,
                            _ => unreachable!(),
                        },
                        high: opcode & 1 != 0,
                    },
                    46 | 47 if *vdst != u8::MAX => Op::DataShareAtomicExchange2 {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        data1: *data1,
                        offset0: *offset0,
                        offset1: *offset1,
                        stride_bytes: if opcode == 47 { 256 } else { 4 },
                    },
                    77 | 222 | 223 if *data1 == 0 && *vdst == 0 => {
                        let dwords = match opcode {
                            77 => 2,
                            222 => 3,
                            _ => 4,
                        };
                        if u16::from(*data0) + u16::from(dwords) > 256 {
                            return Err(error(offset, "wide DS store source exceeds v255"));
                        }
                        Op::DataShareWriteWide {
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                            dwords,
                        }
                    }
                    118 | 254 | 255 if *data0 == 0 && *data1 == 0 => {
                        let dwords = match opcode {
                            118 => 2,
                            254 => 3,
                            _ => 4,
                        };
                        if u16::from(*vdst) + u16::from(dwords) > 256 {
                            return Err(error(offset, "wide DS load destination exceeds v255"));
                        }
                        Op::DataShareReadWide {
                            dst: *vdst,
                            addr: *addr,
                            offset: combined,
                            dwords,
                        }
                    }
                    78 | 79 if *vdst == 0 => {
                        if *data0 == u8::MAX || (*offset0 != *offset1 && *data1 == u8::MAX) {
                            return Err(error(offset, "qword DS source pair exceeds v255"));
                        }
                        Op::DataShareWrite2Wide {
                            addr: *addr,
                            data0: *data0,
                            data1: *data1,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 79 { 512 } else { 8 },
                        }
                    }
                    119 | 120 if *data0 == 0 && *data1 == 0 && *vdst <= 252 => {
                        Op::DataShareRead2Wide {
                            dst: *vdst,
                            addr: *addr,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 120 { 512 } else { 8 },
                        }
                    }
                    55 | 56 if *vdst != u8::MAX && (opcode == 55 || *data0 == 0 && *data1 == 0) => {
                        Op::DataShareRead2 {
                            dst: *vdst,
                            addr: *addr,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 56 { 256 } else { 4 },
                        }
                    }
                    _ => return Err(error(offset, "unsupported DS opcode or destination")),
                };
                (op, 8)
            }
            [_, _, _, tag, ..] if tag & 0xfc == 0xd8 => {
                return Err(error(offset, "unsupported DS encoding"));
            }
            [0, 0, 0x8a, 0xbf, ..] => (Op::Barrier, 4),
            // MIMG (guide 8.2 and 13.9 Table 100, printed page 277): byte 3
            // carries the ENCODING 0b111100 and opcode bit 6; byte 2 the low
            // six bits and byte 0 its high bit. Non-NSA is two dwords.
            [low, flags, op_lo, encoding, vaddr, vdata, srsrc, ssamp, ..]
                if encoding & 0xfe == 0xf0 =>
            {
                let opcode = u16::from(*low & 1) << 7
                    | u16::from(encoding & 1) << 6
                    | u16::from(*op_lo >> 2);
                enum MimgKind {
                    Load { explicit_mip: bool },
                    Store { explicit_mip: bool },
                    ResInfo,
                    Sample { explicit_lod: bool, biased: bool },
                    SampleD,
                    Gather4,
                    Comparison,
                }
                let kind = match opcode {
                    0 => MimgKind::Load {
                        explicit_mip: false,
                    },
                    1 => MimgKind::Load { explicit_mip: true },
                    8 => MimgKind::Store {
                        explicit_mip: false,
                    },
                    9 => MimgKind::Store { explicit_mip: true },
                    14 => MimgKind::ResInfo,
                    36 => MimgKind::Sample {
                        explicit_lod: true,
                        biased: false,
                    },
                    34 => MimgKind::SampleD,
                    37 => MimgKind::Sample {
                        explicit_lod: true,
                        biased: true,
                    },
                    39 => MimgKind::Sample {
                        explicit_lod: false,
                        biased: false,
                    },
                    64 => MimgKind::Gather4,
                    40 | 44 | 47 => MimgKind::Comparison,
                    _ => return Err(error(offset, "unsupported MIMG opcode")),
                };
                let typed = matches!(
                    kind,
                    MimgKind::Load { .. } | MimgKind::Store { .. } | MimgKind::ResInfo
                );
                // Bounded scope (guide Table 41, printed page 69): non-NSA,
                // 2D, cube or 2D array DIM for graphics-compatible forms,
                // DLC/GLC/DA/R128/TFE/LWE clear, a nonzero DMASK, and clear
                // reserved/A16/D16 bits. Samples require normalized addressing
                // (UNORM clear); integer texel loads require UNORM set.
                let dmask = *flags & 0xf;
                let expected_flags = if typed { 0x10 } else { 0 };
                let dimension = (*low >> 3) & 7;
                let multidimensional = dimension != 1;
                let extended = multidimensional || matches!(kind, MimgKind::Comparison);
                if !matches!(dimension, 1 | 3 | 5)
                    || *low & 0xc6 != 0
                    || (multidimensional
                        && !matches!(
                            kind,
                            MimgKind::Sample { biased: false, .. }
                                | MimgKind::Gather4
                                | MimgKind::ResInfo
                                | MimgKind::Comparison
                        ))
                    || (matches!(kind, MimgKind::Comparison) && dmask != 1)
                    || *flags & 0xf0 != expected_flags
                    || dmask == 0
                    || (matches!(kind, MimgKind::ResInfo) && dmask != 0xf)
                    || (matches!(kind, MimgKind::Gather4) && !dmask.is_power_of_two())
                    || *op_lo & 0x3 != 0
                    || *ssamp & 0xfc != 0
                {
                    return Err(error(offset, "unsupported MIMG encoding or data mask"));
                }
                let resource = (*srsrc & 0x1f) * 4;
                let sampler = ((*srsrc >> 5) | ((*ssamp & 0x3) << 3)) * 4;
                if resource > 98 || (!typed && sampler > 102) || (typed && sampler != 0) {
                    return Err(error(offset, "unsupported MIMG descriptor registers"));
                }
                let address_dwords =
                    match kind {
                        MimgKind::Load { explicit_mip } if explicit_mip => 3,
                        MimgKind::Load { .. } => 2,
                        MimgKind::Store { explicit_mip } if explicit_mip => 3,
                        MimgKind::Store { .. } => 2,
                        MimgKind::ResInfo => 1,
                        MimgKind::Gather4 => 2,
                        MimgKind::SampleD => 6,
                        MimgKind::Sample { explicit_lod, .. } if explicit_lod => 3,
                        MimgKind::Sample { .. } => 2,
                        MimgKind::Comparison => {
                            if opcode == 44 {
                                4
                            } else {
                                3
                            }
                        }
                    } + u32::from(multidimensional && !matches!(kind, MimgKind::ResInfo));
                let data_dwords = if matches!(kind, MimgKind::Gather4) {
                    4
                } else {
                    dmask.count_ones()
                };
                let data_end = u32::from(*vdata) + data_dwords;
                let address_end = u32::from(*vaddr) + address_dwords;
                if data_end > 256 || address_end > 256 {
                    return Err(error(offset, "unsupported MIMG register span"));
                }
                (
                    match kind {
                        MimgKind::Load { explicit_mip } => Op::ImageLoad {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                            explicit_mip,
                        },
                        MimgKind::Store { explicit_mip } => Op::ImageStore {
                            data: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                            explicit_mip,
                        },
                        MimgKind::ResInfo if multidimensional => Op::ImageGetResInfoGraphics {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                            dimension,
                        },
                        MimgKind::ResInfo => Op::ImageGetResInfo {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                        },
                        MimgKind::SampleD => Op::ImageSampleD {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                        },
                        MimgKind::Gather4 | MimgKind::Sample { .. } | MimgKind::Comparison
                            if extended =>
                        {
                            Op::ImageSampleGraphics {
                                dst: *vdata,
                                coord: *vaddr,
                                resource,
                                sampler,
                                dmask,
                                dimension,
                                opcode: opcode as u8,
                            }
                        }
                        MimgKind::Comparison => unreachable!(),
                        MimgKind::Gather4 => Op::ImageGather4 {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                        },
                        MimgKind::Sample {
                            explicit_lod,
                            biased,
                        } => Op::ImageSample {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                            explicit_lod,
                            biased,
                        },
                    },
                    8,
                )
            }
            _ => {
                return Err(error(
                    offset,
                    "unsupported or truncated gfx1030 instruction",
                ));
            }
        };
        program.push(DecodedInstruction {
            offset,
            byte_len: length,
            op,
        });
        offset += length;
    }
    for instruction in &program {
        if let Op::Branch { target, .. } = instruction.op
            && program
                .binary_search_by_key(&target, |item| item.offset)
                .is_err()
        {
            return Err(error(
                instruction.offset,
                "branch target is not an instruction boundary",
            ));
        }
    }
    Ok(program)
}

fn decode_scalar(
    selector: u8,
    tail: &[u8],
    offset: usize,
) -> Result<(Source, usize), ReferenceError> {
    match selector {
        0..=107 => Ok((Source::Register(selector), 4)),
        128..=192 => Ok((Source::Immediate(u32::from(selector - 128)), 4)),
        193..=208 => Ok((
            Source::Immediate(0u32.wrapping_sub(u32::from(selector - 192))),
            4,
        )),
        255 => {
            let literal = tail
                .first_chunk::<4>()
                .ok_or_else(|| error(offset, "truncated scalar literal"))?;
            Ok((Source::Immediate(u32::from_le_bytes(*literal)), 8))
        }
        _ => Err(error(offset, "unsupported scalar source")),
    }
}

/// A vector SRC0 selector (bits 0-8: `lo` and bit 0 of `packed`): s0-s105 or
/// `vcc_lo` (106), an inline integer, a literal dword from `tail`, or a VGPR.
/// The SRC0 of a VOP1 unary form. On top of the generic vector sources it
/// carries `vcc_hi`, `m0`, `null` and the inline float selectors 240-248 with
/// the bit pattern of the source width (guide Table 20).
fn decode_vop1_source(
    kind: VectorUnary,
    lo: u8,
    packed: u8,
    tail: &[u8],
    offset: usize,
) -> Result<(CompareSource, usize), ReferenceError> {
    let selector = u16::from(lo) | (u16::from(packed & 1) << 8);
    if kind.is_float()
        && let Some(bits) = vop1_inline_float(kind.reads_half_source(), selector)
    {
        return Ok((CompareSource::Immediate(bits), 4));
    }
    Ok(match selector {
        107 => (CompareSource::Scalar(VCC_HI as u8), 4),
        124 => (CompareSource::Scalar(M0 as u8), 4),
        125 => (CompareSource::Immediate(0), 4),
        _ => decode_vector_source(lo, packed, tail, offset, "unsupported VOP1 source")?,
    })
}

/// Binary32 (or binary16) bit pattern of inline float selectors 240-248. The
/// guide pins the binary16 pattern of 1/(2*pi) to 0x3118.
fn vop1_inline_float(half: bool, selector: u16) -> Option<u32> {
    let single = match selector {
        240 => 0x3f00_0000,
        241 => 0xbf00_0000,
        242 => 0x3f80_0000,
        243 => 0xbf80_0000,
        244 => 0x4000_0000,
        245 => 0xc000_0000,
        246 => 0x4080_0000,
        247 => 0xc080_0000,
        248 => 0x3e22_f983,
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
        _ => 0x3118,
    })
}

fn decode_vector_source(
    lo: u8,
    packed: u8,
    tail: &[u8],
    offset: usize,
    unsupported: &'static str,
) -> Result<(CompareSource, usize), ReferenceError> {
    let selector = u16::from(lo) | (u16::from(packed & 1) << 8);
    Ok(match selector {
        0..=106 => (CompareSource::Scalar(lo), 4),
        128..=192 => (CompareSource::Immediate(u32::from(selector - 128)), 4),
        193..=208 => (
            CompareSource::Immediate(0_u32.wrapping_sub(u32::from(selector - 192))),
            4,
        ),
        255 => {
            let literal = tail
                .first_chunk::<4>()
                .ok_or_else(|| error(offset, "truncated literal"))?;
            (CompareSource::Immediate(u32::from_le_bytes(*literal)), 8)
        }
        256..=511 => (CompareSource::Vector(lo), 4),
        _ => return Err(error(offset, unsupported)),
    })
}

fn vector_alu(op: VectorAlu, a: u32, b: u32) -> u32 {
    match op {
        VectorAlu::ShiftLeft => b << (a & 31),
        VectorAlu::ShiftRight => b >> (a & 31),
        VectorAlu::ArithmeticShiftRight => ((b as i32) >> (a & 31)) as u32,
        VectorAlu::And => a & b,
        VectorAlu::Or => a | b,
        VectorAlu::Xor => a ^ b,
    }
}

const VCC_LO: usize = 106;
const VCC_HI: usize = 107;
const M0: usize = 124;
const EXEC_LO: usize = 126;

/// Translates a byte address in the bounded 1024-byte LDS allocation. Guide
/// 3.6.1: out-of-range writes are discarded and reads return zero. The bounded
/// Xenora contract rejects a non-dword-aligned b32 access because the guide's
/// trap behaviour for misaligned indexed DS access is outside this subset.
type PendingDsReturn = Vec<[Option<(u8, u32)>; 4]>;

struct Unaligned;

fn apply_lds_atomic(
    lds: &mut [u32; 256],
    addr: u32,
    offset: u16,
    update: impl FnOnce(u32) -> u32,
) -> Result<u32, Unaligned> {
    let address = u64::from(addr) + u64::from(offset);

    // Reject misalignment before bounds.
    if (address & 3) != 0 {
        return Err(Unaligned);
    }

    let word_idx = (address >> 2) as usize;

    // Checked array indexing without checking the same bound twice.
    let Some(slot) = lds.get_mut(word_idx) else {
        return Ok(0);
    };

    let prior = *slot;
    *slot = update(prior);
    Ok(prior)
}

fn select_minmax(op: DataShareMinMaxOp, prior: u32, operand: u32) -> u32 {
    match op {
        DataShareMinMaxOp::MinI32 => {
            let prior_s = prior as i32;
            let operand_s = operand as i32;
            if operand_s < prior_s { operand } else { prior }
        }
        DataShareMinMaxOp::MaxI32 => {
            let prior_s = prior as i32;
            let operand_s = operand as i32;
            if operand_s > prior_s { operand } else { prior }
        }
        DataShareMinMaxOp::MinU32 => {
            if operand < prior {
                operand
            } else {
                prior
            }
        }
        DataShareMinMaxOp::MaxU32 => {
            if operand > prior {
                operand
            } else {
                prior
            }
        }
    }
}

fn arithmetic_word(op: DataShareArithmeticOp, word: u32, operand: u32) -> u32 {
    match op {
        DataShareArithmeticOp::Sub => word.wrapping_sub(operand),
        DataShareArithmeticOp::Rsub => operand.wrapping_sub(word),
        DataShareArithmeticOp::Inc => {
            if word >= operand {
                0
            } else {
                word + 1
            }
        }
        DataShareArithmeticOp::Dec => {
            if word == 0 || word > operand {
                operand
            } else {
                word - 1
            }
        }
    }
}

fn ds_index(address: u64, offset: usize) -> Result<Option<usize>, ReferenceError> {
    if address & 3 != 0 {
        return Err(error(offset, "misaligned data-share address"));
    }
    if address >= 1024 {
        return Ok(None);
    }
    Ok(Some((address / 4) as usize))
}

fn ds_wide_index(address: u64, dwords: u8, offset: usize) -> Result<Option<usize>, ReferenceError> {
    let index = ds_index(address, offset)?;
    if index.is_some_and(|first| first + usize::from(dwords) > 256) {
        return Err(error(
            offset,
            "wide data-share access crosses the LDS allocation",
        ));
    }
    Ok(index)
}

fn ds_addtid_base(
    m0: Option<u32>,
    dynamic_m0: bool,
    immediate: u16,
    offset: usize,
) -> Result<u64, ReferenceError> {
    let m0 = m0
        .filter(|_| !dynamic_m0)
        .ok_or_else(|| error(offset, "LDS ADDTID requires a statically known M0"))?;
    let m0_base = u64::from(m0 as u16);
    if m0_base & 3 != 0 {
        return Err(error(offset, "LDS ADDTID requires aligned M0"));
    }
    let base = m0_base + u64::from(immediate);
    if base & 3 != 0 || base + 127 >= 1024 {
        return Err(error(
            offset,
            "unaligned or out-of-range LDS ADDTID address",
        ));
    }
    Ok(base)
}

fn swizzle_source_lane(lane: usize, pattern: u16) -> usize {
    let pattern = usize::from(pattern);
    match pattern {
        0..=0x7fff => {
            let and_mask = pattern & 31;
            let or_mask = (pattern >> 5) & 31;
            let xor_mask = (pattern >> 10) & 31;
            ((lane & and_mask) | or_mask) ^ xor_mask
        }
        0x8000..=0xbfff => (lane & 28) + ((pattern >> ((lane % 4) * 2)) & 3),
        0xc000..=0xdfff => {
            let count = (pattern >> 5) & 31;
            let rotated = if pattern & 0x400 == 0 {
                lane + count
            } else {
                lane + 32 - count
            };
            rotated % 32
        }
        _ => {
            let mask = pattern & 31;
            let reverse_five = ((lane as u8).reverse_bits() >> 3) as usize;
            (reverse_five >> mask.count_ones()) | (lane & mask)
        }
    }
}

fn ds_write(
    lds: &mut [u32; 256],
    writes: &mut [bool; 256],
    address: u64,
    value: u32,
    offset: usize,
) -> Result<(), ReferenceError> {
    if let Some(index) = ds_index(address, offset)? {
        if std::mem::replace(&mut writes[index], true) {
            return Err(error(offset, "overlapping ordinary data-share writes"));
        }
        lds[index] = value;
    }
    Ok(())
}

fn ds_read(lds: &[u32; 256], address: u64, offset: usize) -> Result<u32, ReferenceError> {
    Ok(ds_index(address, offset)?
        .map(|index| lds[index])
        .unwrap_or(0))
}

/// Runs one Wave32 wave in lockstep. Scalar state is shared by the lanes;
/// VGPRs, transfers and outputs are per lane.
/// `input` is the wave's words and `buffer` those of the whole dispatch, which a
/// scalar load addresses.
/// Values of one outstanding vector-memory read or returning atomic, completed
/// by `s_waitcnt vmcnt(0)`. Values are captured when the instruction issues;
/// the input buffer is immutable and atomically read memory cannot be changed
/// by the same bounded program before the wait.
struct PendingVmem {
    writes: Vec<(usize, u8, u32)>,
}

fn pending_vmem_contains(pending: &Option<PendingVmem>, register: u8) -> bool {
    pending
        .as_ref()
        .is_some_and(|pending| pending.writes.iter().any(|(_, dst, _)| *dst == register))
}

fn uses_indexed_buffer_memory(program: &[DecodedInstruction]) -> bool {
    program.iter().any(|instruction| match instruction.op {
        Op::Load { index, width, .. } if index != 0 || load_dword_span(width) != 1 => true,
        Op::Store { index, width, .. } if index != 0 || store_dword_span(width) != 1 => true,
        Op::TypedLoad { .. } | Op::TypedStore { .. } => true,
        Op::AtomicAdd { .. } | Op::AtomicCmpSwap { .. } => true,
        _ => false,
    })
}

// A separate address proof uses the first and last of the 4096 possible
// dispatch indices. For a nonnegative affine expression, checked addition
// and constant scaling of both endpoints prove every intermediate lane.
#[derive(Clone, Copy)]
struct AddressRange {
    first: u32,
    last: u32,
}

impl AddressRange {
    fn constant(value: u32) -> Self {
        Self {
            first: value,
            last: value,
        }
    }

    fn add(self, other: Self) -> Option<Self> {
        Some(Self {
            first: self.first.checked_add(other.first)?,
            last: self.last.checked_add(other.last)?,
        })
    }

    fn scale(self, count: Self) -> Option<Self> {
        if count.first != count.last {
            return None;
        }
        let factor = 1_u32.checked_shl(count.first)?;
        Some(Self {
            first: self.first.checked_mul(factor)?,
            last: self.last.checked_mul(factor)?,
        })
    }
}

struct OutputProof {
    registers: [Option<AddressRange>; 256],
    written: std::collections::HashSet<u64>,
}

impl OutputProof {
    fn new() -> Self {
        let mut registers = [None; 256];
        registers[0] = Some(AddressRange {
            first: 0,
            last: (MAX_INPUT_WORDS - 1) as u32,
        });
        Self {
            registers,
            written: Default::default(),
        }
    }

    fn write(&mut self, index: u8, width: u8, offset: usize) -> Result<(), ReferenceError> {
        let range = self.registers[usize::from(index)].ok_or_else(|| {
            error(
                offset,
                "output index is not a provably affine lane expression",
            )
        })?;
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1);
        if step < u64::from(width) {
            return Err(error(offset, "output lanes are not statically disjoint"));
        }
        for lane in 0..MAX_INPUT_WORDS as u64 {
            let start = u64::from(range.first) + step * lane;
            for component in 0..u64::from(width) {
                if !self.written.insert(start + component) {
                    return Err(error(offset, "overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn write_scaled(
        &mut self,
        index: u8,
        memory_words: u8,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        let range = self.registers[usize::from(index)].ok_or_else(|| {
            error(
                offset,
                "output index is not a provably affine lane expression",
            )
        })?;
        // The affine record index has already been proven not to wrap in u32.
        // Its memory footprint is wider and may exceed the bounded buffer.
        let width = u64::from(memory_words);
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1) * width;
        if step < width {
            return Err(error(offset, "output lanes are not statically disjoint"));
        }
        for lane in 0..MAX_INPUT_WORDS as u64 {
            let start = u64::from(range.first) * width + lane * step;
            for word in 0..width {
                if !self.written.insert(start + word) {
                    return Err(error(offset, "overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn prove_flat(
        &self,
        addr: u8,
        width: u8,
        store: bool,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        let aperture = self.registers[usize::from(addr) + 1]
            .ok_or_else(|| error(offset, "flat aperture selector is not a constant"))?;
        let expected = u32::from(store);
        if aperture.first != expected || aperture.last != expected {
            return Err(error(
                offset,
                if store {
                    "flat store outside the output aperture"
                } else {
                    "flat load outside the input aperture"
                },
            ));
        }
        let range = self.registers[usize::from(addr)].ok_or_else(|| {
            error(
                offset,
                "flat address is not a provably affine lane expression",
            )
        })?;
        let width = u64::from(width) * 4;
        let start = u64::from(range.first);
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1);
        if !start.is_multiple_of(width)
            || !step.is_multiple_of(width)
            || start + width > 16
            || step > 16
            || (store && step < width)
        {
            return Err(error(
                offset,
                "flat address is not provably aligned, in range and disjoint",
            ));
        }
        Ok(())
    }

    fn clear(&mut self, dst: u8, width: usize) {
        let start = usize::from(dst);
        self.registers[start..start + width].fill(None);
    }

    fn step(
        &mut self,
        op: Op,
        exec: u32,
        scalar: impl Fn(u8) -> Option<u32>,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        if exec != u32::MAX
            && matches!(
                op,
                Op::Load { .. }
                    | Op::Store { .. }
                    | Op::TypedLoad { .. }
                    | Op::TypedStore { .. }
                    | Op::FlatLoad { .. }
                    | Op::FlatStore { .. }
                    | Op::ScratchLoad { .. }
                    | Op::ScratchStore { .. }
                    | Op::AtomicAdd { .. }
                    | Op::AtomicCmpSwap { .. }
            )
        {
            return Err(error(
                offset,
                "vector-memory operation requires statically full EXEC",
            ));
        }
        if exec == 0 {
            return Ok(());
        }
        let get = |slot: u8| self.registers[usize::from(slot)];
        let (dst, proven) = match op {
            Op::Store { index, width, .. } => {
                return self.write(index, store_dword_span(width), offset);
            }
            Op::TypedStore {
                index,
                memory_words,
                ..
            } => {
                return self.write_scaled(index, memory_words, offset);
            }
            Op::TypedLoad {
                data, components, ..
            } => {
                self.clear(data, usize::from(components));
                return Ok(());
            }
            Op::FlatLoad { data, addr, dwords } => {
                self.prove_flat(addr, dwords, false, offset)?;
                self.clear(data, usize::from(dwords));
                return Ok(());
            }
            Op::FlatStore { addr, dwords, .. } => {
                return self.prove_flat(addr, dwords, true, offset);
            }
            Op::ScratchLoad { data, kind, .. } => {
                self.clear(data, usize::from(kind.span()));
                return Ok(());
            }
            Op::ScratchStore { .. } => {
                return Ok(());
            }
            Op::AtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Op::AtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                self.write(index, 1, offset)?;
                if returning {
                    self.clear(data, 1);
                }
                return Ok(());
            }
            Op::Load { data, width, .. } => {
                self.clear(data, usize::from(load_dword_span(width)));
                return Ok(());
            }
            Op::DataShareReadNarrow { dst, .. }
            | Op::DataShareReadD16 { dst, .. }
            | Op::DataShareRead { dst, .. }
            | Op::DataShareReadAddTid { dst, .. }
            | Op::DataSharePermute { dst, .. }
            | Op::DataShareSwizzle { dst, .. }
            | Op::DataShareAtomicAddReturn { dst, .. }
            | Op::DataShareAtomicAddF32 { dst: Some(dst), .. }
            | Op::DataShareAtomicBitwise { dst: Some(dst), .. }
            | Op::DataShareAtomicMinMax { dst: Some(dst), .. }
            | Op::DataShareAtomicArithmetic { dst: Some(dst), .. }
            | Op::DataShareAtomicExchange { dst: Some(dst), .. } => {
                self.clear(dst, 1);
                return Ok(());
            }
            Op::DataShareRead2 { dst, .. } | Op::DataShareAtomicExchange2 { dst, .. } => {
                self.clear(dst, 2);
                return Ok(());
            }
            Op::DataShareReadWide { dst, dwords, .. } => {
                self.clear(dst, usize::from(dwords));
                return Ok(());
            }
            Op::DataShareRead2Wide { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::ImageSample { dst, dmask, .. } | Op::ImageLoad { dst, dmask, .. } => {
                self.clear(dst, dmask.count_ones() as usize);
                return Ok(());
            }
            Op::ImageGather4 { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::ImageGetResInfo { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::Swap(dst, src) => {
                if exec == u32::MAX {
                    self.registers.swap(usize::from(dst), usize::from(src));
                } else {
                    self.clear(dst, 1);
                    self.clear(src, 1);
                }
                return Ok(());
            }
            Op::Move(dst, Source::Immediate(bits)) => (dst, Some(AddressRange::constant(bits))),
            Op::Move(dst, Source::Register(src)) => (dst, get(src)),
            Op::MoveScalar(dst, src) => (dst, scalar(src).map(AddressRange::constant)),
            Op::Add(dst, left, right) => (dst, get(left).and_then(|left| left.add(get(right)?))),
            Op::VectorInteger(VectorInteger::Add, dst, source, right) => {
                let left = match source {
                    CompareSource::Vector(src) => get(src),
                    CompareSource::Immediate(bits) => Some(AddressRange::constant(bits)),
                    CompareSource::Scalar(src) => scalar(src).map(AddressRange::constant),
                };
                (dst, left.and_then(|left| left.add(get(right)?)))
            }
            Op::Vector(VectorAlu::ShiftLeft, dst, count, value) => {
                (dst, get(value).and_then(|value| value.scale(get(count)?)))
            }
            Op::Vector(_, dst, ..)
            | Op::VectorInteger(_, dst, ..)
            | Op::VectorIntegerTernary(_, dst, ..)
            | Op::VectorFloat(_, dst, ..)
            | Op::VectorF16(_, dst, ..)
            | Op::VectorF16Vop3(_, dst, ..)
            | Op::VectorF16TernaryVop3(_, dst, ..)
            | Op::VectorPackF16Vop3(dst, ..)
            | Op::VectorLdexpF16Vop3(dst, ..)
            | Op::VectorFloatVop3(_, dst, ..)
            | Op::VectorTernaryVop3(dst, ..)
            | Op::Packed(_, dst, ..)
            | Op::PackedMad(_, dst, ..)
            | Op::PackedDot(_, dst, ..)
            | Op::PackedF16(_, dst, ..)
            | Op::PackedF16Fma(dst, ..)
            | Op::VectorUnary(_, dst, ..) => (dst, None),
            _ => return Ok(()),
        };
        self.registers[usize::from(dst)] = if exec == u32::MAX { proven } else { None };
        Ok(())
    }
}

fn loop_has_countdown(program: &[DecodedInstruction], start: usize, end: usize) -> bool {
    program.iter().any(|instruction| {
        (start..end).contains(&instruction.offset)
            && match instruction.op {
                Op::Scalar(
                    ScalarAlu::Subtract,
                    dst,
                    Source::Register(src),
                    Source::Immediate(1),
                ) => dst == src,
                Op::VectorInteger(VectorInteger::Subtract, dst, CompareSource::Vector(src), _) => {
                    dst == src
                }
                _ => false,
            }
    })
}

fn verify_backward_loop_structure(program: &[DecodedInstruction]) -> Result<(), ReferenceError> {
    for instruction in program {
        let Op::Branch { target, .. } = instruction.op else {
            continue;
        };
        if target <= instruction.offset && !loop_has_countdown(program, target, instruction.offset)
        {
            let lane_mask_control = matches!(
                instruction.op,
                Op::Branch {
                    condition: BranchCondition::VccZero
                        | BranchCondition::VccNonzero
                        | BranchCondition::ExecZero
                        | BranchCondition::ExecNonzero,
                    ..
                }
            );
            let crossed_by_forward_region = program.iter().any(|outer| {
                matches!(outer.op, Op::Branch { target: outer_target, .. }
                    if outer.offset < instruction.offset
                        && outer_target > instruction.offset
                        && (outer.offset..outer_target).contains(&target))
            });
            if lane_mask_control || crossed_by_forward_region {
                return Err(error(
                    instruction.offset,
                    "runtime loop termination is not provable in the structured subset",
                ));
            }
        }
    }
    Ok(())
}

fn execute_wave(
    program: &[DecodedInstruction],
    wave_input: &[u32],
    buffer: &[u32],
    wave_start: usize,
    memory: &mut [u32],
    normal_writes: &mut [bool],
    atomic_writes: &mut [bool],
) -> Result<(), ReferenceError> {
    let lanes = wave_input.len();
    let mut registers = vec![[None::<u32>; 256]; lanes];
    let expose_index = uses_indexed_buffer_memory(program)
        || program.iter().any(|instruction| {
            matches!(instruction.op, Op::FlatLoad { .. } | Op::FlatStore { .. })
        });
    let mut output_proof = expose_index.then(OutputProof::new);
    let mut scalar_dynamic = [false; 128];
    let mut runtime_masks = [false; 128];
    let mut mask_scc = false;
    let mut proof_scc_dynamic = false;
    let mut proof_region_end = 0;
    let mut runtime_branches = Vec::new();
    for (lane, lane_registers) in registers.iter_mut().enumerate() {
        if expose_index {
            lane_registers[0] = Some((wave_start + lane) as u32);
        }
    }
    let mut scalars = [None; 128];
    let mut exec = u32::MAX;
    scalars[EXEC_LO] = Some(exec);
    let mut scc = None;
    // SGPRs holding a loaded value, or one computed from such, and whether SCC
    // came from one. Only the rules for skipped code depend on this.
    let mut loaded = [false; 128];
    let mut runtime_scc = false;
    // Whether VCC_LO was last written by a compare with nonzero EXEC.
    let mut lane_derived_vcc = false;
    let mut pending_read: Option<PendingVmem> = None;
    // Destinations of scalar loads without a completed wait, and their values.
    let mut pending_scalars: Vec<(usize, u32)> = Vec::new();
    let mut pending_write = vec![false; lanes];
    let mut store_executed = vec![false; lanes];
    // Per-lane values of one outstanding returning DS instruction, completed
    // by `s_waitcnt lgkmcnt(0)`. The first tuple is the first destination.
    let mut pending_ds_return: Option<PendingDsReturn> = None;
    // The bounded synthetic workgroup has one 1024-byte LDS allocation,
    // zero-initialized before the wave starts.
    let mut lds = [0_u32; 256];
    // Xenora's bounded scratch allocation is 64 zero-initialized private bytes
    // per work-item. It is thread memory, so lanes never share or alias it.
    let mut scratch = vec![[0_u8; 64]; lanes];
    // Typed-image stores mutate an overlay of the descriptor backing bytes so a
    // completed store can be observed by a later typed load in the same wave.
    let mut image_texture = None::<Vec<u8>>;
    // Index-based control flow so backward branches can rewind the cursor;
    // the fuel bound turns non-terminating loops into execution errors.
    let mut fuel = 1_000_000usize;
    verify_backward_loop_structure(program)?;
    let mut pc = 0;
    while pc < program.len() {
        fuel = fuel.checked_sub(1).ok_or_else(|| {
            error(
                program[pc].offset,
                "loop does not terminate within the execution budget",
            )
        })?;
        let position = pc;
        let DecodedInstruction { offset, op, .. } = program[pc];
        pc += 1;
        let read_scalar = |source| match source {
            Source::Register(register) => {
                let index = usize::from(register);
                if pending_scalars.iter().any(|(slot, _)| *slot == index) {
                    return Err(error(offset, "SGPR read before scalar load wait"));
                }
                scalars[index].ok_or_else(|| error(offset, "read from uninitialized SGPR"))
            }
            Source::Immediate(value) => Ok(value),
        };
        let runtime_exec = scalar_dynamic[EXEC_LO];
        let mask_source = scalar_sources(op).any(|slot| runtime_masks[slot]);
        let reads_mask_scc = matches!(
            op,
            Op::Scalar(
                ScalarAlu::Select | ScalarAlu::AddWithCarry | ScalarAlu::SubtractWithBorrow,
                ..
            ) | Op::ScalarImmediate(ScalarImmediate::ConditionalMove, ..)
        );
        let saveexec = matches!(
            op,
            Op::ScalarUnary(
                ScalarUnary::AndSaveExec
                    | ScalarUnary::OrSaveExec
                    | ScalarUnary::XorSaveExec
                    | ScalarUnary::Andn1SaveExec,
                ..
            )
        );
        let restore = matches!(op, Op::ScalarMove(dst, Source::Register(src))
            if usize::from(dst) == EXEC_LO && usize::from(src) != VCC_LO && runtime_masks[usize::from(src)]);
        if (mask_source && !saveexec && !restore) || (reads_mask_scc && mask_scc) {
            return Err(error(
                offset,
                "scalar arithmetic on a run-time mask is unsupported",
            ));
        }
        if let Op::ScalarMove(dst, Source::Register(src)) = op
            && usize::from(dst) == EXEC_LO
            && scalar_dynamic[usize::from(src)]
            && !restore
        {
            return Err(error(offset, "EXEC restore requires a saved run-time mask"));
        }
        if saveexec && scalar_sources(op).any(|slot| scalar_dynamic[slot] && !runtime_masks[slot]) {
            return Err(error(
                offset,
                "EXEC-writing form requires a known or run-time mask source",
            ));
        }
        if runtime_exec
            && matches!(
                op,
                Op::Load { .. }
                    | Op::Store { .. }
                    | Op::FlatLoad { .. }
                    | Op::FlatStore { .. }
                    | Op::ScratchLoad { .. }
                    | Op::ScratchStore { .. }
                    | Op::AtomicAdd { .. }
                    | Op::AtomicCmpSwap { .. }
                    | Op::ScalarLoad { .. }
                    | Op::WaitRead
                    | Op::WaitWrite
                    | Op::WaitScalar
                    | Op::ImageSample { .. }
                    | Op::ImageLoad { .. }
                    | Op::ImageStore { .. }
                    | Op::DataShareWrite { .. }
                    | Op::DataShareWriteAddTid { .. }
                    | Op::DataSharePermute { .. }
                    | Op::DataShareSwizzle { .. }
                    | Op::DataShareReadAddTid { .. }
                    | Op::DataShareWriteNarrow { .. }
                    | Op::DataShareWriteD16High { .. }
                    | Op::DataShareWrite2 { .. }
                    | Op::DataShareWriteWide { .. }
                    | Op::DataShareWrite2Wide { .. }
                    | Op::DataShareReadNarrow { .. }
                    | Op::DataShareReadD16 { .. }
                    | Op::DataShareRead { .. }
                    | Op::DataShareRead2 { .. }
                    | Op::DataShareReadWide { .. }
                    | Op::DataShareRead2Wide { .. }
                    | Op::DataShareAtomicExchange2 { .. }
                    | Op::DataShareAtomicAdd { .. }
                    | Op::DataShareAtomicAddReturn { .. }
                    | Op::DataShareAtomicAddF32 { .. }
                    | Op::DataShareAtomicBitwise { .. }
                    | Op::DataShareAtomicMinMax { .. }
                    | Op::DataShareAtomicArithmetic { .. }
                    | Op::DataShareAtomicExchange { .. }
                    | Op::Barrier
            )
        {
            return Err(error(
                offset,
                "memory and waits require a compile-time EXEC mask",
            ));
        }
        if runtime_exec
            && matches!(
                op,
                Op::VectorFloat(..)
                    | Op::VectorF16(..)
                    | Op::VectorF16Vop3(..)
                    | Op::VectorF16TernaryVop3(..)
                    | Op::VectorPackF16Vop3(..)
                    | Op::VectorLdexpF16Vop3(..)
                    | Op::VectorFloatVop3(..)
                    | Op::VectorTernaryVop3(..)
                    | Op::Packed(..)
                    | Op::PackedMad(..)
                    | Op::PackedDot(..)
                    | Op::PackedF16(..)
                    | Op::PackedF16Fma(..)
                    | Op::VectorUnary(..)
                    | Op::Swap(..)
                    | Op::VectorIntegerTernary(..)
            )
        {
            return Err(error(
                offset,
                "instruction is outside the bounded run-time EXEC subset",
            ));
        }
        if runtime_exec
            && let Op::VectorInteger(kind, ..) = op
            && !matches!(
                kind,
                VectorInteger::Add
                    | VectorInteger::Subtract
                    | VectorInteger::SubtractReverse
                    | VectorInteger::Select
                    | VectorInteger::AddCarry
                    | VectorInteger::SubtractBorrow { .. }
            )
        {
            return Err(error(
                offset,
                "instruction is outside the bounded run-time EXEC subset",
            ));
        }
        if let Op::ScalarUnary(kind, _, source) = op {
            use ScalarUnary::*;
            let saveexec = matches!(
                kind,
                AndSaveExec
                    | OrSaveExec
                    | XorSaveExec
                    | Andn2SaveExec
                    | Orn2SaveExec
                    | NandSaveExec
                    | NorSaveExec
                    | XnorSaveExec
                    | Andn1SaveExec
                    | Orn1SaveExec
                    | Andn1Wrexec
                    | Andn2Wrexec
            );
            let dynamic_source =
                matches!(source, Source::Register(src) if scalar_dynamic[usize::from(src)]);
            if saveexec
                && (runtime_exec || dynamic_source)
                && !matches!(kind, AndSaveExec | OrSaveExec | XorSaveExec | Andn1SaveExec)
            {
                return Err(error(offset, "unsupported run-time EXEC-writing form"));
            }
        }
        if let Some(proof) = &mut output_proof {
            // An input-dependent branch cannot establish a known address for
            // a destination written on only one runtime path.
            let conditional_target = match op {
                Op::Branch {
                    target,
                    condition: BranchCondition::SccZero,
                } if proof_scc_dynamic => Some(target),
                Op::Branch {
                    target,
                    condition: BranchCondition::VccZero | BranchCondition::VccNonzero,
                } if scalar_dynamic[VCC_LO] => Some(target),
                Op::Branch {
                    target,
                    condition: BranchCondition::ExecZero | BranchCondition::ExecNonzero,
                } if scalar_dynamic[EXEC_LO] => Some(target),
                _ => None,
            };
            if let Some(end) = conditional_target {
                let following = &program[position + 1..];
                proof_region_end = following
                    .iter()
                    .take_while(|insn| insn.offset < end)
                    .filter_map(|insn| match insn.op {
                        Op::Branch {
                            target,
                            condition: BranchCondition::Always,
                        } => Some(target),
                        _ => None,
                    })
                    .fold(end, usize::max);
                for instruction in following
                    .iter()
                    .take_while(|insn| insn.offset < proof_region_end)
                {
                    proof.step(instruction.op, 1, |_| None, instruction.offset)?;
                }
            }
            let proof_exec = if scalar_dynamic[EXEC_LO] || offset < proof_region_end {
                1
            } else {
                exec
            };
            proof.step(
                op,
                proof_exec,
                |src| {
                    if scalar_dynamic[usize::from(src)] {
                        None
                    } else {
                        scalars[usize::from(src)]
                    }
                },
                offset,
            )?;
        }
        let proof_exec = if runtime_exec { 1 } else { exec };
        {
            let source_dynamic = scalar_sources(op).any(|slot| scalar_dynamic[slot]);
            let old_exec_dynamic = scalar_dynamic[EXEC_LO];
            if let Some(destination) = scalar_destination(op) {
                runtime_masks[destination] = match op {
                    Op::CompareVop3 { dst, .. } => usize::from(dst) != VCC_LO || proof_exec != 0,
                    _ => restore,
                };
                scalar_dynamic[destination] = source_dynamic || runtime_masks[destination];
            }
            match op {
                Op::ScalarLoad { data, dwords, .. } => {
                    let start = usize::from(data);
                    scalar_dynamic[start..start + usize::from(dwords)].fill(true);
                    runtime_masks[start..start + usize::from(dwords)].fill(false);
                }
                Op::ReadFirstLane(dst, CompareSource::Vector(_)) => {
                    // The SGPR holds lane 0's vector value, which varies by
                    // wave even when this wave's concrete value is known.
                    scalar_dynamic[usize::from(dst)] = true;
                    runtime_masks[usize::from(dst)] = false;
                }
                Op::ScalarUnary(kind, dst, _) => {
                    use ScalarUnary::*;
                    match kind {
                        AndSaveExec | OrSaveExec | XorSaveExec | Andn2SaveExec | Orn2SaveExec
                        | NandSaveExec | NorSaveExec | XnorSaveExec | Andn1SaveExec
                        | Orn1SaveExec | Andn1Wrexec | Andn2Wrexec => {
                            let dynamic = source_dynamic || old_exec_dynamic;
                            scalar_dynamic[usize::from(dst)] =
                                if matches!(kind, Andn1Wrexec | Andn2Wrexec) {
                                    dynamic
                                } else {
                                    old_exec_dynamic
                                };
                            scalar_dynamic[EXEC_LO] = dynamic;
                            runtime_masks[usize::from(dst)] = old_exec_dynamic;
                            runtime_masks[EXEC_LO] = dynamic;
                            mask_scc = dynamic;
                            proof_scc_dynamic = dynamic;
                        }
                        Not | CountZeros | CountOnes | Absolute => {
                            proof_scc_dynamic = source_dynamic;
                            mask_scc = false;
                        }
                        _ => {}
                    }
                }
                Op::Scalar(kind, dst, ..) => {
                    use ScalarAlu::*;
                    let reads_scc = matches!(kind, AddWithCarry | SubtractWithBorrow | Select);
                    let dynamic = source_dynamic || (reads_scc && proof_scc_dynamic);
                    scalar_dynamic[usize::from(dst)] = dynamic;
                    if !matches!(kind, Select | Multiply | MultiplyHigh { .. } | BitfieldMask) {
                        proof_scc_dynamic = dynamic;
                        mask_scc = false;
                    }
                }
                Op::ScalarImmediate(kind, dst, ..) => match kind {
                    ScalarImmediate::ConditionalMove => {
                        scalar_dynamic[usize::from(dst)] |= proof_scc_dynamic
                    }
                    ScalarImmediate::Compare(_) | ScalarImmediate::Add => {
                        proof_scc_dynamic = source_dynamic;
                        mask_scc = false;
                    }
                    _ => {}
                },
                Op::CompareEqual(..)
                | Op::ScalarCompare(..)
                | Op::ScalarCompare64 { .. }
                | Op::ScalarBitTest { .. } => {
                    proof_scc_dynamic = source_dynamic;
                    mask_scc = false;
                }
                Op::Compare(..)
                | Op::WideCompare(..)
                | Op::VectorInteger(
                    VectorInteger::AddCarry | VectorInteger::SubtractBorrow { .. },
                    ..,
                ) => {
                    scalar_dynamic[VCC_LO] = proof_exec != 0;
                    runtime_masks[VCC_LO] = proof_exec != 0;
                }
                _ => {}
            }
        }
        let runtime = scalar_sources(op).any(|slot| loaded[slot]);
        if let Some(destination) = scalar_destination(op) {
            if pending_scalars.iter().any(|(slot, _)| *slot == destination) {
                return Err(error(offset, "SGPR write before scalar load wait"));
            }
            loaded[destination] = runtime;
        }
        let read = |lane: usize, register: u8| {
            if pending_vmem_contains(&pending_read, register) {
                return Err(error(offset, "VGPR read before load wait"));
            }
            registers[lane][usize::from(register)]
                .ok_or_else(|| error(offset, "read from uninitialized VGPR"))
        };
        // Lanes that execute a vector ALU instruction under the current EXEC.
        let executes = |lane: usize| exec & (1 << lane) != 0;
        if exec == 0
            && matches!(
                op,
                Op::DataSharePermute { .. } | Op::DataShareSwizzle { .. }
            )
        {
            continue;
        }
        let ds_returning = matches!(
            op,
            Op::DataShareReadNarrow { .. }
                | Op::DataShareReadD16 { .. }
                | Op::DataShareRead { .. }
                | Op::DataShareReadAddTid { .. }
                | Op::DataSharePermute { .. }
                | Op::DataShareSwizzle { .. }
                | Op::DataShareRead2 { .. }
                | Op::DataShareReadWide { .. }
                | Op::DataShareRead2Wide { .. }
                | Op::DataShareAtomicExchange2 { .. }
                | Op::DataShareAtomicAddReturn { .. }
                | Op::DataShareAtomicAddF32 { dst: Some(_), .. }
                | Op::DataShareAtomicBitwise { dst: Some(_), .. }
                | Op::DataShareAtomicMinMax { dst: Some(_), .. }
                | Op::DataShareAtomicArithmetic { dst: Some(_), .. }
                | Op::DataShareAtomicExchange { dst: Some(_), .. }
        );
        if ds_returning {
            let (dst, width) = match op {
                Op::DataShareReadWide { dst, dwords, .. } => (dst, usize::from(dwords)),
                Op::DataShareRead2Wide { dst, .. } => (dst, 4),
                Op::DataShareReadNarrow { dst, .. }
                | Op::DataShareReadD16 { dst, .. }
                | Op::DataShareReadAddTid { dst, .. } => (dst, 1),
                Op::DataShareRead { dst, .. }
                | Op::DataSharePermute { dst, .. }
                | Op::DataShareSwizzle { dst, .. }
                | Op::DataShareAtomicAddReturn { dst, .. }
                | Op::DataShareAtomicAddF32 { dst: Some(dst), .. }
                | Op::DataShareAtomicBitwise { dst: Some(dst), .. }
                | Op::DataShareAtomicMinMax { dst: Some(dst), .. }
                | Op::DataShareAtomicArithmetic { dst: Some(dst), .. }
                | Op::DataShareAtomicExchange { dst: Some(dst), .. } => (dst, 1),
                Op::DataShareRead2 { dst, .. } | Op::DataShareAtomicExchange2 { dst, .. } => {
                    (dst, 2)
                }
                _ => unreachable!(),
            };
            if pending_ds_return.is_some() {
                return Err(error(offset, "overlapping data-share return"));
            }
            for slot in usize::from(dst)..usize::from(dst) + width {
                let register = u8::try_from(slot)
                    .map_err(|_| error(offset, "data-share destination exceeds v255"))?;
                if register == 0 || pending_vmem_contains(&pending_read, register) {
                    return Err(error(
                        offset,
                        "data-share return writes immutable or pending VGPR",
                    ));
                }
            }
        }
        if exec != u32::MAX || runtime_exec {
            match op {
                Op::Move(dst, _)
                | Op::MoveScalar(dst, _)
                | Op::Add(dst, ..)
                | Op::Vector(_, dst, ..)
                | Op::VectorInteger(_, dst, ..)
                | Op::VectorFloat(_, dst, ..)
                | Op::VectorUnary(_, dst, _)
                | Op::Packed(_, dst, ..)
                | Op::PackedMad(_, dst, ..)
                | Op::PackedDot(_, dst, ..)
                | Op::PackedF16(_, dst, ..)
                | Op::PackedF16Fma(dst, ..)
                | Op::Swap(dst, _) => {
                    if (exec != 0 || runtime_exec)
                        && registers
                            .iter()
                            .any(|lane| lane[usize::from(dst)].is_none())
                    {
                        return Err(error(offset, "partial EXEC requires an initialized VGPR"));
                    }
                    // As in translation, an SGPR source must be known even for an inactive lane.
                    if let Op::MoveScalar(_, src) = op
                        && (exec != 0 || runtime_exec)
                    {
                        read_scalar(Source::Register(src))?;
                    }
                }
                Op::Load { .. }
                | Op::Store { .. }
                | Op::FlatLoad { .. }
                | Op::FlatStore { .. }
                | Op::AtomicAdd { .. }
                | Op::AtomicCmpSwap { .. } => {
                    return Err(error(offset, "vector memory requires full Wave32 EXEC"));
                }
                Op::DataShareWrite { .. }
                | Op::DataShareWriteAddTid { .. }
                | Op::DataShareReadAddTid { .. }
                | Op::DataShareWriteNarrow { .. }
                | Op::DataShareWriteD16High { .. }
                | Op::DataShareWrite2 { .. }
                | Op::DataShareWriteWide { .. }
                | Op::DataShareWrite2Wide { .. }
                | Op::DataShareReadNarrow { .. }
                | Op::DataShareReadD16 { .. }
                | Op::DataShareRead { .. }
                | Op::DataShareRead2 { .. }
                | Op::DataShareReadWide { .. }
                | Op::DataShareRead2Wide { .. }
                | Op::DataShareAtomicExchange2 { .. }
                | Op::DataShareAtomicAdd { .. }
                | Op::DataShareAtomicAddReturn { .. }
                | Op::DataShareAtomicAddF32 { .. }
                | Op::DataShareAtomicBitwise { .. }
                | Op::DataShareAtomicMinMax { .. }
                | Op::DataShareAtomicArithmetic { .. }
                | Op::DataShareAtomicExchange { .. }
                | Op::Barrier => {
                    return Err(error(
                        offset,
                        "data-share memory or barrier requires full Wave32 EXEC",
                    ));
                }
                _ => {}
            }
        }
        if runtime_exec {
            let vgprs = match op {
                Op::Move(_, Source::Register(src)) => vec![src],
                Op::Add(_, left, right) | Op::Vector(_, _, left, right) => vec![left, right],
                Op::VectorInteger(_, _, source, right) => {
                    let mut registers = vec![right];
                    match source {
                        CompareSource::Vector(src) => registers.push(src),
                        CompareSource::Scalar(src) => {
                            read_scalar(Source::Register(src))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    registers
                }
                Op::Compare(_, source, right) => {
                    let mut registers = vec![right];
                    match source {
                        CompareSource::Vector(src) => registers.push(src),
                        CompareSource::Scalar(src) => {
                            read_scalar(Source::Register(src))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    registers
                }
                _ => Vec::new(),
            };
            for register in vgprs {
                for lane in 0..lanes {
                    read(lane, register)?;
                }
            }
        }
        // Per-lane results of a vector ALU instruction, applied after all lanes read.
        let mut results: Vec<Option<(u8, u32)>> = vec![None; lanes];
        // Multi-dword LDS instructions publish all components after the same wait.
        let mut extra_ds_results = vec![[None; 3]; if ds_returning { lanes } else { 0 }];
        match op {
            Op::Load {
                data: dst,
                index,
                width,
                ..
            } => {
                let ds_pending = pending_ds_return.as_ref().is_some_and(|returned| {
                    let span =
                        usize::from(dst)..usize::from(dst) + usize::from(load_dword_span(width));
                    returned
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|(register, _)| span.contains(&usize::from(*register)))
                });
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                if ds_pending {
                    return Err(error(
                        offset,
                        "load overlaps an outstanding data-share return",
                    ));
                }
                let dwords = load_dword_span(width);
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let word = usize::try_from(index_value).ok();
                    for component in 0..dwords {
                        let slot = word.and_then(|word| word.checked_add(usize::from(component)));
                        let raw = slot.and_then(|slot| buffer.get(slot)).copied().unwrap_or(0);
                        writes.push((lane, dst + component, load_subword(width, raw)));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::TypedLoad {
                data: dst,
                index,
                components,
                memory_words,
                conversion,
                ..
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = u64::from(index_value) * u64::from(memory_words);
                    let in_range = base + u64::from(memory_words) <= buffer.len() as u64;
                    for component in 0..components {
                        let component_bits = u32::from(conversion.bits());
                        let bit_offset = u32::from(component) * component_bits;
                        let word_index = u64::from(bit_offset / 32);
                        let shift = bit_offset % 32;
                        let raw = if in_range {
                            let word = buffer[(base + word_index) as usize];
                            if conversion == TypedBufferConversion::Identity {
                                word
                            } else {
                                let mask = (1_u32 << component_bits) - 1;
                                (word >> shift) & mask
                            }
                        } else {
                            0
                        };
                        writes.push((lane, dst + component, load_typed_component(conversion, raw)));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::ScratchLoad {
                data: dst,
                addr,
                kind,
                imm,
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid scratch load destination or overlapping load",
                    ));
                }
                if pending_write.iter().any(|pending| *pending) {
                    return Err(error(offset, "scratch load before the store wait"));
                }
                for component in 0..kind.span() {
                    if pending_ds_return.as_ref().is_some_and(|returned| {
                        returned
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|(register, _)| *register == dst + component)
                    }) {
                        return Err(error(offset, "VGPR writes pending a data-share wait"));
                    }
                }
                let width_bytes = kind.bytes();
                let mut writes = Vec::new();
                for (lane, lane_memory) in scratch.iter().enumerate().take(lanes) {
                    let signed_byte = i64::from(read(lane, addr)?) + i64::from(imm);
                    let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
                    let byte = signed_byte.max(0) as u64;
                    for component in 0..kind.span() {
                        let component_bytes = if kind.dword_components() {
                            4
                        } else {
                            kind.bytes()
                        };
                        let base = byte
                            + if kind.dword_components() {
                                u64::from(component) * 4
                            } else {
                                0
                            };
                        let mut raw = 0_u32;
                        if in_range {
                            for byte_index in 0..component_bytes {
                                raw |= u32::from(lane_memory[(base + byte_index) as usize])
                                    << (byte_index * 8);
                            }
                        }
                        let value = match kind {
                            ScratchLoadKind::S8 if raw & 0x80 != 0 => raw | 0xffff_ff00,
                            ScratchLoadKind::S16 if raw & 0x8000 != 0 => raw | 0xffff_0000,
                            _ => raw,
                        };
                        writes.push((lane, dst + component, value));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::ScratchStore {
                data: src,
                addr,
                kind,
                imm,
            } => {
                if pending_read.is_some() {
                    return Err(error(offset, "scratch store before the load wait"));
                }
                let width_bytes = kind.bytes();
                for lane in 0..lanes {
                    let signed_byte = i64::from(read(lane, addr)?) + i64::from(imm);
                    let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
                    let byte = signed_byte.max(0) as u64;
                    let mut values = Vec::new();
                    for component in 0..kind.span() {
                        values.push(read(lane, src + component)?);
                    }
                    if in_range {
                        for (component, value) in values.into_iter().enumerate() {
                            let component_bytes = if kind.dword_components() {
                                4
                            } else {
                                kind.bytes()
                            };
                            let base = byte
                                + if kind.dword_components() {
                                    component as u64 * 4
                                } else {
                                    0
                                };
                            for byte_index in 0..component_bytes {
                                scratch[lane][(base + byte_index) as usize] =
                                    (value >> (byte_index * 8)) as u8;
                            }
                        }
                    }
                    pending_write[lane] = true;
                }
            }
            Op::FlatLoad {
                data: dst,
                addr,
                dwords,
            } => {
                if dst == 0 || pending_read.is_some() {
                    return Err(error(
                        offset,
                        "invalid load destination or overlapping load",
                    ));
                }
                for component in 0..dwords {
                    if pending_ds_return.as_ref().is_some_and(|returned| {
                        returned
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|(register, _)| *register == dst + component)
                    }) {
                        return Err(error(offset, "VGPR writes pending a data-share wait"));
                    }
                }
                let width_bytes = u32::from(dwords) * 4;
                let aperture_words = buffer.len() * 4;
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let low = read(lane, addr)?;
                    let high = read(lane, addr + 1)?;
                    if high != 0 {
                        return Err(error(offset, "flat load outside the input aperture"));
                    }
                    if !low.is_multiple_of(width_bytes) {
                        return Err(error(offset, "misaligned flat address"));
                    }
                    let word = u64::from(low / 4);
                    for component in 0..u64::from(dwords) {
                        let slot = word + component;
                        if slot >= aperture_words as u64 {
                            return Err(error(offset, "flat address outside the aperture"));
                        }
                        let value = buffer.get(slot as usize).copied().unwrap_or(0);
                        writes.push((lane, dst + component as u8, value));
                    }
                }
                pending_read = Some(PendingVmem { writes });
            }
            Op::FlatStore {
                data: src,
                addr,
                dwords,
            } => {
                let width_bytes = u32::from(dwords) * 4;
                for (lane, lane_pending) in pending_write.iter_mut().enumerate() {
                    let low = read(lane, addr)?;
                    let high = read(lane, addr + 1)?;
                    if high != 1 {
                        return Err(error(offset, "flat store outside the output aperture"));
                    }
                    if !low.is_multiple_of(width_bytes) {
                        return Err(error(offset, "misaligned flat address"));
                    }
                    let word = u64::from(low / 4);
                    let mut values = Vec::new();
                    for component in 0..dwords {
                        values.push(read(lane, src + component)?);
                    }
                    for (component, value) in values.into_iter().enumerate() {
                        let slot = word + component as u64;
                        if slot >= memory.len() as u64 {
                            return Err(error(offset, "flat address outside the aperture"));
                        }
                        let slot = slot as usize;
                        if normal_writes[slot] {
                            return Err(error(offset, "overlapping flat output writes"));
                        }
                        normal_writes[slot] = true;
                        memory[slot] = value;
                    }
                    if *lane_pending {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    *lane_pending = true;
                    store_executed[lane] = true;
                }
            }
            Op::Store {
                data: src,
                index,
                width,
                ..
            } => {
                for lane in 0..lanes {
                    if store_executed[lane] {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = usize::try_from(index_value).ok();
                    let dwords = store_dword_span(width);
                    for component in 0..dwords {
                        let value = read(lane, src + component)?;
                        if let Some(word) =
                            base.and_then(|base| base.checked_add(usize::from(component)))
                            && word < memory.len()
                        {
                            if normal_writes[word] || atomic_writes[word] {
                                return Err(error(offset, "overlapping output memory writes"));
                            }
                            normal_writes[word] = true;
                            memory[word] = store_subword(width, memory[word], value);
                        }
                    }
                    pending_write[lane] = true;
                    store_executed[lane] = true;
                }
            }
            Op::TypedStore {
                data: src,
                index,
                components,
                memory_words,
                conversion,
                ..
            } => {
                for lane in 0..lanes {
                    if store_executed[lane] {
                        return Err(error(offset, "multiple writes to the output"));
                    }
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let base = u64::from(index_value) * u64::from(memory_words);
                    let in_range = base + u64::from(memory_words) <= memory.len() as u64;
                    // Every supported record covers a whole number of dwords.
                    // Pack the low component first without touching memory until
                    // the entire record has been checked.
                    let mut packed = [0_u32; 4];
                    let component_bits = u32::from(conversion.bits());
                    for component in 0..components {
                        let value = read(lane, src + component)?;
                        let converted = store_typed_component(conversion, value);
                        let bit_offset = u32::from(component) * component_bits;
                        let word_index = (bit_offset / 32) as usize;
                        let shift = bit_offset % 32;
                        packed[word_index] |= converted << shift;
                    }
                    if in_range {
                        let base = base as usize;
                        let count = usize::from(memory_words);
                        let words = base..base + count;
                        if normal_writes[words.clone()].iter().any(|written| *written)
                            || atomic_writes[words.clone()].iter().any(|written| *written)
                        {
                            return Err(error(offset, "overlapping output memory writes"));
                        }
                        normal_writes[words.clone()].fill(true);
                        memory[words].copy_from_slice(&packed[..count]);
                    }
                    pending_write[lane] = true;
                    store_executed[lane] = true;
                }
            }
            Op::WaitRead => {
                if let Some(pending) = pending_read.take() {
                    for (lane, dst, value) in pending.writes {
                        if dst == 0 {
                            return Err(error(offset, "write to immutable or pending VGPR"));
                        }
                        registers[lane][usize::from(dst)] = Some(value);
                    }
                }
            }
            Op::ScalarLoad {
                data,
                offset: immediate,
                register,
                dwords,
                ..
            } => {
                if data < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let extra = match register {
                    Some(register) => read_scalar(Source::Register(register))?,
                    None => 0,
                };
                // Guide 7.2.1: the two low bits of the address are ignored.
                let byte = u64::from(immediate) + u64::from(extra);
                let mut values = Vec::new();
                for index in 0..u64::from(dwords) {
                    let slot = usize::from(data) + index as usize;
                    let old = read_scalar(Source::Register(slot as u8))?;
                    // Guide 7.5: an out-of-range word is not loaded.
                    let word = usize::try_from(byte / 4 + index).ok();
                    let value = word.and_then(|word| buffer.get(word)).copied();
                    values.push((slot, value.unwrap_or(old)));
                }
                pending_scalars.extend(values);
            }
            Op::WaitScalar => {
                for (slot, value) in pending_scalars.drain(..) {
                    scalars[slot] = Some(value);
                    loaded[slot] = true;
                }
                // LGKM_CNT also returns LDS read/atomic values (guide 4.4).
                if let Some(returned) = pending_ds_return.take() {
                    for (lane, entry) in returned.into_iter().enumerate() {
                        for (dst, value) in entry.into_iter().flatten() {
                            registers[lane][usize::from(dst)] = Some(value);
                        }
                    }
                }
            }
            Op::WaitWrite => {
                pending_write.fill(false);
            }
            Op::AtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Op::AtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                let cmpswap = matches!(op, Op::AtomicCmpSwap { .. });
                if returning && data == 0 {
                    return Err(error(
                        offset,
                        "returning atomic writes immutable index VGPR",
                    ));
                }
                if returning && pending_read.is_some() {
                    return Err(error(offset, "overlapping vector-memory read"));
                }
                let mut writes = Vec::new();
                for lane in 0..lanes {
                    let index_value = if index == 0 {
                        (wave_start + lane) as u32
                    } else {
                        read(lane, index)?
                    };
                    let word = usize::try_from(index_value).ok();
                    let source = read(lane, data)?;
                    let comparand = if cmpswap { read(lane, data + 1)? } else { 0 };
                    let old = word.and_then(|word| memory.get(word)).copied().unwrap_or(0);
                    let new = if cmpswap {
                        if old == comparand { source } else { old }
                    } else {
                        old.wrapping_add(source)
                    };
                    if let Some(word) = word
                        && word < memory.len()
                    {
                        if normal_writes[word] || atomic_writes[word] {
                            return Err(error(offset, "overlapping output memory writes"));
                        }
                        atomic_writes[word] = true;
                        memory[word] = new;
                    }
                    if returning {
                        writes.push((lane, data, old));
                    } else {
                        *pending_write.get_mut(lane).expect("lane within the wave") = true;
                    }
                }
                if returning {
                    pending_read = Some(PendingVmem { writes });
                }
            }
            Op::DataShareWrite {
                addr,
                data0,
                offset: immediate,
            } => {
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    let value = read(lane, data0)?;
                    ds_write(&mut lds, &mut writes, u64::from(address), value, offset)?;
                }
            }
            Op::DataShareWriteAddTid {
                data0,
                offset: immediate,
            } => {
                let base = ds_addtid_base(scalars[M0], scalar_dynamic[M0], immediate, offset)?;
                let mut writes = [false; 256];
                for lane in 0..lanes {
                    let value = read(lane, data0)?;
                    ds_write(&mut lds, &mut writes, base + 4 * lane as u64, value, offset)?;
                }
            }
            Op::DataShareWriteNarrow {
                addr,
                data0,
                offset: immediate,
                width,
            }
            | Op::DataShareWriteD16High {
                addr,
                data0,
                offset: immediate,
                width,
            } => {
                let high = matches!(op, Op::DataShareWriteD16High { .. });
                let mut occupied = [false; 1024];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = u64::from(read(lane, addr)?) + u64::from(immediate);
                    let value = read(lane, data0)? >> if high { 16 } else { 0 };
                    let width_bytes: u64 = match width {
                        DataShareWriteWidth::Byte => 1,
                        DataShareWriteWidth::Halfword => 2,
                    };
                    if matches!(width, DataShareWriteWidth::Halfword) && (base & 1) != 0 {
                        return Err(error(
                            offset,
                            "DS narrow store address must be halfword-aligned",
                        ));
                    }
                    if base + width_bytes > 1024 {
                        continue;
                    }
                    let start = base as usize;
                    let end = start + width_bytes as usize;
                    if occupied[start..end].iter().any(|&used| used) {
                        return Err(error(offset, "DS narrow store bytes overlap"));
                    }
                    occupied[start..end].fill(true);
                    let word_index = start / 4;
                    let byte_in_word = start % 4;
                    let shift = (byte_in_word * 8) as u32;
                    let mask = match width {
                        DataShareWriteWidth::Byte => 0xFFu32 << shift,
                        DataShareWriteWidth::Halfword => 0xFFFFu32 << shift,
                    };
                    let store_value = match width {
                        DataShareWriteWidth::Byte => (value & 0xFF) << shift,
                        DataShareWriteWidth::Halfword => (value & 0xFFFF) << shift,
                    };
                    lds[word_index] = (lds[word_index] & !mask) | store_value;
                }
            }
            Op::DataShareWriteWide { addr, data0, .. }
            | Op::DataShareWrite2Wide { addr, data0, .. } => {
                let (first, count, second) = match op {
                    Op::DataShareWriteWide {
                        offset: immediate,
                        dwords,
                        ..
                    } => (u64::from(immediate), dwords, None),
                    Op::DataShareWrite2Wide {
                        data1,
                        offset0,
                        offset1,
                        stride_bytes,
                        ..
                    } => (
                        u64::from(offset0) * u64::from(stride_bytes),
                        2,
                        (offset0 != offset1)
                            .then_some((data1, u64::from(offset1) * u64::from(stride_bytes))),
                    ),
                    _ => unreachable!(),
                };
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?);
                    for (data, immediate) in std::iter::once((data0, first)).chain(second) {
                        let base = ds_wide_index(address + immediate, count, offset)?;
                        for component in 0..count {
                            let value = read(lane, data + component)?;
                            if let Some(index) = base {
                                ds_write(
                                    &mut lds,
                                    &mut writes,
                                    (index as u64 + u64::from(component)) * 4,
                                    value,
                                    offset,
                                )?;
                            }
                        }
                    }
                }
            }
            Op::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride_bytes,
            } => {
                let mut writes = [false; 256];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let first = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let second = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    ds_write(&mut lds, &mut writes, first, read(lane, data0)?, offset)?;
                    // Guide 12.13: equal OFFSET0/OFFSET1 perform only the first access.
                    if first != second {
                        ds_write(&mut lds, &mut writes, second, read(lane, data1)?, offset)?;
                    }
                }
            }
            Op::DataSharePermute { dst, .. } | Op::DataShareSwizzle { dst, .. } => {
                let (address, data, immediate, scatter) = match op {
                    Op::DataSharePermute {
                        addr,
                        data0,
                        offset,
                        scatter,
                        ..
                    } => (Some(addr), data0, offset, scatter),
                    Op::DataShareSwizzle { data, pattern, .. } => (None, data, pattern, false),
                    _ => unreachable!(),
                };
                let mut payloads = [0; 32];
                let mut selectors = [0; 32];
                let mut scattered = [0; 32];
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    payloads[lane] = read(lane, data)?;
                    selectors[lane] = if let Some(addr) = address {
                        let effective = read(lane, addr)?.wrapping_add(u32::from(immediate));
                        ((effective >> 2) & 31) as usize
                    } else {
                        swizzle_source_lane(lane, immediate)
                    };
                    // Resolve ties deterministically to a sender. The synthetic
                    // policy uses the highest lane number in the wave.
                    scattered[selectors[lane]] = payloads[lane];
                }
                for (lane, result) in results.iter_mut().enumerate() {
                    let value = if !executes(lane) {
                        read(lane, dst)?
                    } else if scatter {
                        scattered[lane]
                    } else {
                        payloads[selectors[lane]]
                    };
                    *result = Some((dst, value));
                }
            }
            Op::DataShareReadAddTid {
                dst,
                offset: immediate,
            } => {
                let base = ds_addtid_base(scalars[M0], scalar_dynamic[M0], immediate, offset)?;
                for (lane, result) in results.iter_mut().enumerate() {
                    let address = base + 4 * lane as u64;
                    *result = Some((dst, ds_read(&lds, address, offset)?));
                }
            }
            Op::DataShareReadNarrow {
                dst,
                addr,
                offset: immediate,
                width,
            }
            | Op::DataShareReadD16 {
                dst,
                addr,
                offset: immediate,
                width,
                ..
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?) + u64::from(immediate);
                    let is_halfword =
                        matches!(width, DataShareReadWidth::U16 | DataShareReadWidth::I16);
                    if is_halfword && (address & 1) != 0 {
                        return Err(error(
                            offset,
                            "DS narrow halfword read address is not 2-byte aligned",
                        ));
                    }
                    let size = if is_halfword { 2u64 } else { 1u64 };
                    let value = if address + size > 1024 {
                        0u32
                    } else {
                        let address = address as usize;
                        let word_index = address / 4;
                        let byte_shift = (address % 4) * 8;
                        let word = lds[word_index];
                        match width {
                            DataShareReadWidth::U8 => (word >> byte_shift) & 0xff,
                            DataShareReadWidth::I8 => {
                                (((word >> byte_shift) & 0xff) as u8) as i8 as i32 as u32
                            }
                            DataShareReadWidth::U16 => (word >> byte_shift) & 0xffff,
                            DataShareReadWidth::I16 => {
                                (((word >> byte_shift) & 0xffff) as u16) as i16 as i32 as u32
                            }
                        }
                    };
                    let value = if let Op::DataShareReadD16 { high, .. } = op {
                        let shift = if high { 16 } else { 0 };
                        let previous = read(lane, dst)?;
                        (previous & !(0xffffu32 << shift)) | ((value & 0xffff) << shift)
                    } else {
                        value
                    };
                    results[lane] = Some((dst, value));
                }
            }
            Op::DataShareRead {
                dst,
                addr,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    results[lane] = Some((dst, ds_read(&lds, u64::from(address), offset)?));
                }
            }
            Op::DataShareReadWide { dst, addr, .. } | Op::DataShareRead2Wide { dst, addr, .. } => {
                let (first, count, second) = match op {
                    Op::DataShareReadWide {
                        offset: immediate,
                        dwords,
                        ..
                    } => (u64::from(immediate), dwords, None),
                    Op::DataShareRead2Wide {
                        offset0,
                        offset1,
                        stride_bytes,
                        ..
                    } => (
                        u64::from(offset0) * u64::from(stride_bytes),
                        2,
                        Some(u64::from(offset1) * u64::from(stride_bytes)),
                    ),
                    _ => unreachable!(),
                };
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = u64::from(read(lane, addr)?);
                    let first_start = ds_wide_index(address + first, count, offset)?;
                    let mut words = [0; 4];
                    if let Some(base) = first_start {
                        let count = usize::from(count);
                        words[..count].copy_from_slice(&lds[base..base + count]);
                    }
                    let mut total = count;
                    if let Some(second) = second {
                        if first == second {
                            words.copy_within(..2, 2);
                        } else if let Some(base) = ds_wide_index(address + second, 2, offset)? {
                            words[2..].copy_from_slice(&lds[base..base + 2]);
                        }
                        total = 4;
                    }
                    results[lane] = Some((dst, words[0]));
                    for (component, &word) in words[1..usize::from(total)].iter().enumerate() {
                        extra_ds_results[lane][component] = Some((dst + 1 + component as u8, word));
                    }
                }
            }
            Op::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                stride_bytes,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let first = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let second = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    let first_value = ds_read(&lds, first, offset)?;
                    results[lane] = Some((dst, first_value));
                    let second_value = if first == second {
                        first_value
                    } else {
                        ds_read(&lds, second, offset)?
                    };
                    extra_ds_results[lane][0] = Some((dst + 1, second_value));
                }
            }
            Op::DataShareAtomicExchange2 {
                dst,
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride_bytes,
            } => {
                if offset0 == offset1 {
                    return Err(error(
                        offset,
                        "DS exchange pair requires distinct addresses",
                    ));
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let base = read(lane, addr)?;
                    let low = u64::from(base) + u64::from(offset0) * u64::from(stride_bytes);
                    let high = u64::from(base) + u64::from(offset1) * u64::from(stride_bytes);
                    let slots = [ds_index(low, offset)?, ds_index(high, offset)?];
                    let replacements = [read(lane, data0)?, read(lane, data1)?];
                    let [old_low, old_high] = slots.map(|slot| slot.map_or(0, |index| lds[index]));
                    for (slot, word) in slots.into_iter().zip(replacements) {
                        if let Some(index) = slot {
                            lds[index] = word;
                        }
                    }
                    results[lane] = Some((dst, old_low));
                    extra_ds_results[lane][0] = Some((dst + 1, old_high));
                }
            }
            Op::DataShareAtomicAdd {
                addr,
                data0,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    if let Some(index) = ds_index(u64::from(address), offset)? {
                        lds[index] = lds[index].wrapping_add(read(lane, data0)?);
                    }
                }
            }
            Op::DataShareAtomicAddReturn {
                dst,
                addr,
                data0,
                offset: immediate,
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?.wrapping_add(u32::from(immediate));
                    let addend = read(lane, data0)?;
                    let old = if let Some(index) = ds_index(u64::from(address), offset)? {
                        let old = lds[index];
                        lds[index] = old.wrapping_add(addend);
                        old
                    } else {
                        0
                    };
                    results[lane] = Some((dst, old));
                }
            }
            Op::DataShareAtomicAddF32 {
                dst,
                addr,
                data0,
                offset: immediate,
            }
            | Op::DataShareAtomicBitwise {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicMinMax {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicArithmetic {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Op::DataShareAtomicExchange {
                dst,
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let address = read(lane, addr)?;
                    let operand = read(lane, data0)?;
                    let second = match op {
                        Op::DataShareAtomicExchange {
                            data1: Some(reg), ..
                        } => Some(read(lane, reg)?),
                        _ => None,
                    };
                    let old = apply_lds_atomic(&mut lds, address, immediate, |word| match op {
                        Op::DataShareAtomicAddF32 { .. } => lds_f32_add(word, operand),
                        Op::DataShareAtomicBitwise { op, .. } => match op {
                            DataShareBitwiseOp::And => word & operand,
                            DataShareBitwiseOp::Or => word | operand,
                            DataShareBitwiseOp::Xor => word ^ operand,
                        },
                        Op::DataShareAtomicMinMax { op, .. } => select_minmax(op, word, operand),
                        Op::DataShareAtomicArithmetic { op, .. } => {
                            arithmetic_word(op, word, operand)
                        }
                        Op::DataShareAtomicExchange { op, .. } => match op {
                            DataShareExchangeOp::MaskedOr => {
                                (word & !operand) | second.expect("MSKOR has DATA1")
                            }
                            DataShareExchangeOp::CompareStore if word == operand => {
                                second.expect("CMPST has DATA1")
                            }
                            DataShareExchangeOp::CompareStoreF32
                                if !f32_nan(word)
                                    && !f32_nan(operand)
                                    && (word == operand || (word | operand) & 0x7fff_ffff == 0) =>
                            {
                                second.expect("CMPST F32 has DATA1")
                            }
                            DataShareExchangeOp::CompareStore
                            | DataShareExchangeOp::CompareStoreF32 => word,
                            DataShareExchangeOp::Exchange => operand,
                        },
                        _ => unreachable!("only DS dword atomics reach this branch"),
                    })
                    .map_err(|_| error(offset, "misaligned data-share address"))?;
                    if let Some(dst) = dst {
                        results[lane] = Some((dst, old));
                    }
                }
            }
            Op::Barrier => {}
            Op::Move(dst, source) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = match source {
                        Source::Register(src) => read(lane, src)?,
                        Source::Immediate(value) => value,
                    };
                    results[lane] = Some((dst, value));
                }
            }
            Op::Add(dst, lhs, rhs) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = read(lane, lhs)?.wrapping_add(read(lane, rhs)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::MoveScalar(dst, src) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    results[lane] = Some((dst, read_scalar(Source::Register(src))?));
                }
            }
            Op::Vector(operator, dst, lhs, rhs) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = vector_alu(operator, read(lane, lhs)?, read(lane, rhs)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorIntegerTernary(kind, dst, src0, src1, src2) => {
                if exec != 0 {
                    for register in [src0, src1, src2] {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?;
                    }
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, read(lane, src2)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorInteger(kind, dst, src0, src1) => {
                if exec != 0 {
                    // As for a compare, sources are checked once for the wave,
                    // whichever present lanes are active.
                    let check = |register: u8| {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                    };
                    match src0 {
                        CompareSource::Vector(register) => check(register)?,
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    check(src1)?;
                }
                let incoming = if exec != 0 && kind.reads_vcc() {
                    read_scalar(Source::Register(VCC_LO as u8))?
                } else {
                    0
                };
                let mut outgoing = 0;
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let s1 = read(lane, src1)?;
                    let value = if kind.reads_vcc() {
                        let (value, carry) = kind.apply_vcc(s0, s1, (incoming >> lane) & 1);
                        outgoing |= u32::from(carry) << lane;
                        value
                    } else {
                        kind.apply(s0, s1)
                    };
                    results[lane] = Some((dst, value));
                }
                // Guide 3.9: only executing lanes can contribute a carry.
                if kind.writes_vcc() {
                    scalars[VCC_LO] = Some(outgoing);
                    scalars[VCC_HI] = None;
                    lane_derived_vcc = exec != 0 || runtime_exec;
                }
            }
            Op::VectorFloat(kind, dst, src0, src1) => {
                if exec != 0 {
                    // Sources are checked once for the wave, as for VOP2 integers.
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    (0..lanes).try_for_each(|lane| read(lane, src1).map(|_| ()))?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let value = kind.apply(s0, read(lane, src1)?).ok_or_else(|| {
                        error(offset, "binary32 operand or result outside domain")
                    })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorF16(kind, dst, src0, src1) => {
                if exec != 0 {
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    (0..lanes).try_for_each(|lane| read(lane, src1).map(|_| ()))?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let second = (read(lane, src1)? & 0xffff) as u16;
                    let value = if kind == VectorF16::MultiplyAdd {
                        let accumulator = (read(lane, dst)? & 0xffff) as u16;
                        f16_fma_parts(
                            Half::parse((s0 & 0xffff) as u16),
                            Half::parse(second),
                            Half::parse(accumulator),
                        )
                    } else {
                        kind.apply((s0 & 0xffff) as u16, second)
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorF16Vop3(kind, dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = (read_source(src0)? & 0xffff) as u16;
                    let second = (read_source(src1)? & 0xffff) as u16;
                    let value = if kind == VectorF16::MultiplyAdd {
                        let accumulator = (read(lane, dst)? & 0xffff) as u16;
                        f16_fma_parts(
                            Half::parse(first),
                            Half::parse(second),
                            Half::parse(accumulator),
                        )
                    } else {
                        kind.apply(first, second)
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorF16TernaryVop3(kind, dst, src0, src1, src2) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = Half::parse((read_source(src0)? & 0xffff) as u16);
                    let second = Half::parse((read_source(src1)? & 0xffff) as u16);
                    let third = Half::parse((read_source(src2)? & 0xffff) as u16);
                    let value = match kind {
                        VectorF16Triple::Fma => f16_fma_parts(first, second, third),
                        VectorF16Triple::Min3 => f16_min_parts(
                            Half::parse(
                                f16_min_parts(first, second)
                                    .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?,
                            ),
                            third,
                        ),
                        VectorF16Triple::Max3 => f16_max_parts(
                            Half::parse(
                                f16_max_parts(first, second)
                                    .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?,
                            ),
                            third,
                        ),
                        VectorF16Triple::Med3 => {
                            let high =
                                f16_max_parts(
                                    Half::parse(f16_max_parts(first, second).ok_or_else(|| {
                                        error(offset, "binary16 NaN outside domain")
                                    })?),
                                    third,
                                )
                                .ok_or_else(|| error(offset, "binary16 NaN outside domain"))?;
                            if high == first.bits {
                                f16_max_parts(second, third)
                            } else if high == second.bits {
                                f16_max_parts(first, third)
                            } else {
                                f16_max_parts(first, second)
                            }
                        }
                    }
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorPackF16Vop3(dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let first = read_source(src0)? & 0xffff;
                    let second = read_source(src1)? & 0xffff;
                    results[lane] = Some((dst, first | (second << 16)));
                }
            }
            Op::VectorLdexpF16Vop3(dst, src0, src1) => {
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let value = f16_ldexp(
                        (read_source(src0)? & 0xffff) as u16,
                        (read_source(src1)? & 0xffff) as u16,
                    )
                    .ok_or_else(|| error(offset, "binary16 NaN operand outside domain"))?;
                    results[lane] = Some((dst, u32::from(value)));
                }
            }
            Op::VectorFloatVop3(kind, dst, src0, src1, abs, neg) => {
                let check_source = |source: CompareSource| -> Result<(), ReferenceError> {
                    match source {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register)).map(|_| ())
                        }
                        CompareSource::Immediate(_) => Ok(()),
                    }
                };
                if exec != 0 {
                    check_source(src0)?;
                    check_source(src1)?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let modify = |value: u32, bit: u8| {
                        let mut value = value;
                        if abs & (1 << bit) != 0 {
                            value &= 0x7fff_ffff;
                        }
                        if neg & (1 << bit) != 0 {
                            value ^= 0x8000_0000;
                        }
                        value
                    };
                    let left = modify(read_source(src0)?, 0);
                    let right = modify(read_source(src1)?, 1);
                    let value = kind.apply(left, right).ok_or_else(|| {
                        error(offset, "binary32 operand or result outside domain")
                    })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::VectorTernaryVop3(dst, src0, src1, src2, abs, neg) => {
                let check_source = |source: CompareSource| -> Result<(), ReferenceError> {
                    match source {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register)).map(|_| ())
                        }
                        CompareSource::Immediate(_) => Ok(()),
                    }
                };
                if exec != 0 {
                    check_source(src0)?;
                    check_source(src1)?;
                    check_source(src2)?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let read_source = |source: CompareSource| match source {
                        CompareSource::Vector(register) => read(lane, register),
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register)),
                        CompareSource::Immediate(bits) => Ok(bits),
                    };
                    let modify = |value: u32, bit: u8| {
                        let mut value = value;
                        if abs & (1 << bit) != 0 {
                            value &= 0x7fff_ffff;
                        }
                        if neg & (1 << bit) != 0 {
                            value ^= 0x8000_0000;
                        }
                        value
                    };
                    let first = modify(read_source(src0)?, 0);
                    let second = modify(read_source(src1)?, 1);
                    let third = modify(read_source(src2)?, 2);
                    let value = f32_median(first, second, third)
                        .ok_or_else(|| error(offset, "binary32 operand outside median domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::Packed(kind, dst, src0, src1, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, select);
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedMad(kind, dst, src0, src1, src2, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = PackedAlu::multiply_add(
                        read(lane, src0)?,
                        read(lane, src1)?,
                        read(lane, src2)?,
                        kind == PackedAlu::MultiplyAddI16,
                        select,
                    );
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedDot(kind, dst, src0, src1, src2) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind.apply(read(lane, src0)?, read(lane, src1)?, read(lane, src2)?);
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedF16(kind, dst, src0, src1, low_neg, high_neg, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = kind
                        .apply(
                            read(lane, src0)?,
                            read(lane, src1)?,
                            low_neg,
                            high_neg,
                            select,
                        )
                        .ok_or_else(|| {
                            error(offset, "binary16 operand or result outside domain")
                        })?;
                    results[lane] = Some((dst, value));
                }
            }
            Op::PackedF16Fma(dst, src0, src1, src2, low_neg, high_neg, select) => {
                if exec != 0 {
                    (0..lanes).try_for_each(|lane| {
                        read(lane, src0)?;
                        read(lane, src1)?;
                        read(lane, src2)?;
                        Ok::<(), ReferenceError>(())
                    })?;
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let value = PackedF16::apply_fma(
                        read(lane, src0)?,
                        read(lane, src1)?,
                        read(lane, src2)?,
                        low_neg,
                        high_neg,
                        select,
                    )
                    .ok_or_else(|| error(offset, "binary16 operand or result outside domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            // PHOENIX_V70_READFIRSTLANE: the destination field is an SGPR
            // (s0-s105); it receives the lane-0 value of the source, read
            // unconditionally as for a scalar write (uniform sources copy
            // identically; varying sources take lane 0's register). The
            // pending-scalar write check runs before this match through
            // `scalar_destination`, as for the other SGPR writers.
            Op::ReadFirstLane(dst, src0) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = match src0 {
                    CompareSource::Vector(register) => read(0, register)?,
                    CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                    CompareSource::Immediate(bits) => bits,
                };
                scalars[usize::from(dst)] = Some(value);
            }            Op::VectorUnary(kind, dst, src0) => {
                if exec != 0 {
                    // Sources are checked once for the wave, as for VOP2.
                    match src0 {
                        CompareSource::Vector(register) => {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?
                        }
                        CompareSource::Scalar(register) => {
                            read_scalar(Source::Register(register))?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                }
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let s0 = match src0 {
                        CompareSource::Vector(register) => read(lane, register)?,
                        CompareSource::Scalar(register) => read_scalar(Source::Register(register))?,
                        CompareSource::Immediate(bits) => bits,
                    };
                    let value = kind
                        .apply(s0)
                        .ok_or_else(|| error(offset, "binary32 input outside rounding domain"))?;
                    results[lane] = Some((dst, value));
                }
            }
            // Guide 12.8: tmp = D; D = S0; S0 = tmp, in each active lane.
            Op::Swap(dst, src0) => {
                if exec != 0 {
                    for register in [dst, src0] {
                        (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))?;
                    }
                }
                let mut swapped = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    swapped.push((lane, read(lane, dst)?, read(lane, src0)?));
                }
                if !swapped.is_empty()
                    && (dst == 0
                        || src0 == 0
                        || pending_vmem_contains(&pending_read, dst)
                        || pending_vmem_contains(&pending_read, src0))
                {
                    return Err(error(offset, "write to immutable or pending VGPR"));
                }
                for (lane, old_dst, old_src0) in swapped {
                    registers[lane][usize::from(dst)] = Some(old_src0);
                    registers[lane][usize::from(src0)] = Some(old_dst);
                }
            }
            Op::ScalarMove(dst, src) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = read_scalar(src)?;
                if usize::from(dst) == EXEC_LO {
                    exec = value;
                }
                if usize::from(dst) == VCC_LO {
                    lane_derived_vcc = false;
                }
                scalars[usize::from(dst)] = Some(value);
            }
            Op::ScalarUnary(kind, dst, src) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let value = read_scalar(src)?;
                // -1 (all ones) when no bit is found.
                let found = |index: u32| if index == 32 { u32::MAX } else { index };
                // The destination value and, for the EXEC-writing forms of
                // guide 12.3 (printed pages 120-122), the new EXEC_LO. The ten
                // SAVEEXEC forms leave the previous EXEC_LO in the
                // destination, the two WREXEC forms the new one.
                let (result, new_exec) = match kind {
                    ScalarUnary::Not => (!value, None),
                    ScalarUnary::ReverseBits => (value.reverse_bits(), None),
                    ScalarUnary::CountZeros => (value.count_zeros(), None),
                    ScalarUnary::CountOnes => (value.count_ones(), None),
                    ScalarUnary::FindFirstZero => (found(value.trailing_ones()), None),
                    ScalarUnary::FindFirstOne => (found(value.trailing_zeros()), None),
                    ScalarUnary::FindLastBit => (found(value.leading_zeros()), None),
                    ScalarUnary::FindLastSignBit => {
                        let same = if value >> 31 == 1 {
                            value.leading_ones()
                        } else {
                            value.leading_zeros()
                        };
                        (found(same), None)
                    }
                    ScalarUnary::SignExtendByte => (value as u8 as i8 as i32 as u32, None),
                    ScalarUnary::SignExtendShort => (value as u16 as i16 as i32 as u32, None),
                    ScalarUnary::Absolute => ((value as i32).wrapping_abs() as u32, None),
                    ScalarUnary::AndSaveExec => (exec, Some(value & exec)),
                    ScalarUnary::OrSaveExec => (exec, Some(value | exec)),
                    ScalarUnary::XorSaveExec => (exec, Some(value ^ exec)),
                    ScalarUnary::Andn2SaveExec => (exec, Some(value & !exec)),
                    ScalarUnary::Orn2SaveExec => (exec, Some(value | !exec)),
                    ScalarUnary::NandSaveExec => (exec, Some(!(value & exec))),
                    ScalarUnary::NorSaveExec => (exec, Some(!(value | exec))),
                    ScalarUnary::XnorSaveExec => (exec, Some(!(value ^ exec))),
                    ScalarUnary::Andn1SaveExec => (exec, Some(!value & exec)),
                    ScalarUnary::Orn1SaveExec => (exec, Some(!value | exec)),
                    ScalarUnary::Andn1Wrexec => {
                        let exec = !value & exec;
                        (exec, Some(exec))
                    }
                    ScalarUnary::Andn2Wrexec => {
                        let exec = value & !exec;
                        (exec, Some(exec))
                    }
                };
                scalars[usize::from(dst)] = Some(result);
                if let Some(new_exec) = new_exec {
                    // The mask does not gate this instruction, but it does
                    // gate the vector work that follows it.
                    exec = new_exec;
                    scalars[EXEC_LO] = Some(new_exec);
                    runtime_scc = runtime;
                    scc = Some(new_exec != 0);
                } else if matches!(
                    kind,
                    ScalarUnary::Not
                        | ScalarUnary::CountZeros
                        | ScalarUnary::CountOnes
                        | ScalarUnary::Absolute
                ) {
                    runtime_scc = runtime;
                    scc = Some(result != 0);
                }
            }
            Op::CompareEqual(lhs, rhs) => {
                runtime_scc = runtime;
                scc = Some(read_scalar(lhs)? == read_scalar(rhs)?);
            }
            // Guide 12.4: SCC = (S0 <relation> S1); no SGPR is written.
            Op::ScalarCompare(comparison, lhs, rhs) => {
                runtime_scc = runtime;
                scc = Some(comparison.holds(read_scalar(lhs)?, read_scalar(rhs)?));
            }
            Op::ScalarCompare64 {
                not_equal,
                src0,
                src1,
            } => {
                runtime_scc = runtime;
                let left_lo = read_scalar(Source::Register(src0))?;
                let left_hi = read_scalar(Source::Register(src0 + 1))?;
                let right_lo = read_scalar(Source::Register(src1))?;
                let right_hi = read_scalar(Source::Register(src1 + 1))?;
                let equal = left_lo == right_lo && left_hi == right_hi;
                scc = Some(if not_equal { !equal } else { equal });
            }
            Op::ScalarBitTest {
                expected_bit,
                wide,
                src0,
                src1,
            } => {
                runtime_scc = runtime;
                let lo = read_scalar(Source::Register(src0))?;
                let hi = if wide {
                    read_scalar(Source::Register(src0 + 1))?
                } else {
                    0
                };
                let index = read_scalar(Source::Register(src1))?;
                let bit = if wide && index & 32 != 0 { hi } else { lo };
                let bit_is_one = (bit >> (index & 31)) & 1 != 0;
                scc = Some(bit_is_one == expected_bit);
            }
            // Guide 12.2: SDST is also the second source; SIMM16 is
            // sign-extended except by the unsigned compares.
            Op::ScalarImmediate(kind, dst, simm16) => {
                let extended = i32::from(simm16 as i16);
                if let ScalarImmediate::Compare(comparison) = kind {
                    let constant = if comparison.signed {
                        extended as u32
                    } else {
                        u32::from(simm16)
                    };
                    let value = read_scalar(Source::Register(dst))?;
                    runtime_scc = runtime;
                    scc = Some(comparison.holds(value, constant));
                } else {
                    if dst < 8 {
                        return Err(error(offset, "write to a reserved resource SGPR"));
                    }
                    let value = match kind {
                        ScalarImmediate::ConditionalMove
                            if !scc
                                .ok_or_else(|| error(offset, "move on uninitialized SCC"))? =>
                        {
                            None
                        }
                        ScalarImmediate::Add => {
                            let exact = i64::from(read_scalar(Source::Register(dst))? as i32)
                                + i64::from(extended);
                            // SCC = the exact signed sum does not fit in i32.
                            runtime_scc = runtime;
                            scc = Some(i32::try_from(exact).is_err());
                            Some(exact as u32)
                        }
                        ScalarImmediate::Multiply => {
                            let exact = i64::from(read_scalar(Source::Register(dst))? as i32)
                                * i64::from(extended);
                            Some(exact.rem_euclid(1 << 32) as u32)
                        }
                        _ => Some(extended as u32),
                    };
                    if let Some(value) = value {
                        scalars[usize::from(dst)] = Some(value);
                    }
                }
            }
            Op::Scalar(kind, dst, lhs, rhs) => {
                if dst < 8 {
                    return Err(error(offset, "write to a reserved resource SGPR"));
                }
                let (lhs, rhs) = (i64::from(read_scalar(lhs)?), i64::from(read_scalar(rhs)?));
                let carry = match kind {
                    ScalarAlu::AddWithCarry | ScalarAlu::SubtractWithBorrow => i64::from(
                        scc.ok_or_else(|| error(offset, "carry-in from uninitialized SCC"))?,
                    ),
                    ScalarAlu::Select => {
                        i64::from(scc.ok_or_else(|| error(offset, "select on uninitialized SCC"))?)
                    }
                    _ => 0,
                };
                let (signed_lhs, signed_rhs) =
                    (i64::from(lhs as u32 as i32), i64::from(rhs as u32 as i32));
                // Exact integer arithmetic, then reduction modulo 2^32.
                let (exact, flag) = match kind {
                    ScalarAlu::Add | ScalarAlu::AddWithCarry => {
                        let sum = lhs + rhs + carry;
                        (sum, sum >= 1 << 32)
                    }
                    ScalarAlu::Subtract | ScalarAlu::SubtractWithBorrow => {
                        let difference = lhs - rhs - carry;
                        (difference, difference < 0)
                    }
                    // The exact signed result must fit in i32, else SCC = overflow.
                    ScalarAlu::AddSigned | ScalarAlu::SubtractSigned => {
                        let signed = |value: i64| i64::from(value as u32 as i32);
                        let exact = if kind == ScalarAlu::AddSigned {
                            signed(lhs) + signed(rhs)
                        } else {
                            signed(lhs) - signed(rhs)
                        };
                        (exact, i32::try_from(exact).is_err())
                    }
                    ScalarAlu::And | ScalarAlu::Or | ScalarAlu::Xor => {
                        let bits = match kind {
                            ScalarAlu::And => lhs & rhs,
                            ScalarAlu::Or => lhs | rhs,
                            _ => lhs ^ rhs,
                        };
                        (bits, bits != 0)
                    }
                    // Guide 12.1: strict comparisons, so equal operands give
                    // S1 (the same value) and SCC = 0.
                    ScalarAlu::Minimum { signed } | ScalarAlu::Maximum { signed } => {
                        let (a, b) = if signed {
                            (signed_lhs, signed_rhs)
                        } else {
                            (lhs, rhs)
                        };
                        let first = if matches!(kind, ScalarAlu::Minimum { .. }) {
                            a < b
                        } else {
                            a > b
                        };
                        (if first { lhs } else { rhs }, first)
                    }
                    // The SCC-less forms; `flag` is unused for them below.
                    ScalarAlu::Select => (if carry == 1 { lhs } else { rhs }, false),
                    ScalarAlu::BitfieldMask => (((1 << (lhs & 0x1f)) - 1) << (rhs & 0x1f), false),
                    ScalarAlu::Multiply => (signed_lhs * signed_rhs, false),
                    ScalarAlu::MultiplyHigh { signed } => {
                        // The unsigned product fits only in u64.
                        let high = if signed {
                            (signed_lhs * signed_rhs) >> 32
                        } else {
                            ((lhs as u64 * rhs as u64) >> 32) as i64
                        };
                        (high, false)
                    }
                    // Offset S1[4:0], width S1[22:16] (0-127). A width of 32 or
                    // more keeps every bit of the shifted word.
                    ScalarAlu::BitfieldExtract { signed } => {
                        let (shift, width) = (rhs & 0x1f, (rhs >> 16) & 0x7f);
                        let data = if signed { signed_lhs } else { lhs };
                        let shifted = data >> shift;
                        let value = if width == 0 {
                            0
                        } else if width >= 32 {
                            shifted
                        } else {
                            let field = shifted & ((1 << width) - 1);
                            if signed && field >> (width - 1) == 1 {
                                field - (1 << width)
                            } else {
                                field
                            }
                        };
                        (value, value.rem_euclid(1 << 32) != 0)
                    }
                    // The 32-bit difference first (guide examples), then |D|.
                    ScalarAlu::AbsoluteDifference => {
                        let difference = (signed_lhs - signed_rhs) as u32 as i32;
                        let value = difference.unsigned_abs();
                        (i64::from(value), value != 0)
                    }
                    // The carry out of the exact (S0 << N) + S1.
                    ScalarAlu::ShiftLeftAdd(n) => {
                        let sum = (lhs << n) + rhs;
                        (sum, sum >= 1 << 32)
                    }
                    // Guide 12.1: shifts use only S1[4:0]; all set SCC = (D != 0).
                    _ => {
                        let (a, b) = (lhs as u32, rhs as u32);
                        let bits = match kind {
                            ScalarAlu::AndNot => a & !b,
                            ScalarAlu::OrNot => a | !b,
                            ScalarAlu::Nand => !(a & b),
                            ScalarAlu::Nor => !(a | b),
                            ScalarAlu::Xnor => !(a ^ b),
                            ScalarAlu::ShiftLeft => a << (b & 0x1f),
                            ScalarAlu::ShiftRight => a >> (b & 0x1f),
                            _ => ((a as i32) >> (b & 0x1f)) as u32,
                        };
                        (i64::from(bits), bits != 0)
                    }
                };
                let value = exact.rem_euclid(1 << 32) as u32;
                scalars[usize::from(dst)] = Some(value);
                // Guide 12.1 and Tables 11, 12, 14: these forms leave SCC unchanged.
                if !matches!(
                    kind,
                    ScalarAlu::Select
                        | ScalarAlu::BitfieldMask
                        | ScalarAlu::Multiply
                        | ScalarAlu::MultiplyHigh { .. }
                ) {
                    runtime_scc = runtime;
                    scc = Some(flag);
                }
            }
            // RDNA 2 ISA section 3.9: VCC[n] = EXEC[n] & test(n), fully written.
            Op::Compare(..) | Op::WideCompare(..) | Op::CompareVop3 { .. } => {
                let (dst, comparison, width, src0, src1) = match op {
                    Op::Compare(comparison, src0, src1) => {
                        (VCC_LO, comparison, CompareWidth::Word, src0, src1)
                    }
                    Op::CompareVop3 {
                        dst,
                        comparison,
                        width,
                        src0,
                        src1,
                        ..
                    } => (usize::from(dst), comparison, width, src0, src1),
                    Op::WideCompare(comparison, width, src0, src1) => {
                        (VCC_LO, comparison, width, src0, src1)
                    }
                    _ => unreachable!(),
                };
                let mut mask = 0u32;
                if exec != 0 {
                    // The registers each source occupies: a pair for 64-bit forms.
                    let span = |register: u8| {
                        if width == CompareWidth::Double {
                            vec![register, register + 1]
                        } else {
                            vec![register]
                        }
                    };
                    // Sources are checked once for the wave, even if no present lane is active.
                    let check = |register: u8| {
                        span(register).into_iter().try_for_each(|register| {
                            (0..lanes).try_for_each(|lane| read(lane, register).map(|_| ()))
                        })
                    };
                    let join = |values: Vec<u32>| {
                        values
                            .iter()
                            .rev()
                            .fold(0u64, |acc, &value| (acc << 32) | u64::from(value))
                    };
                    let read_pair = |lane: usize, register: u8| {
                        span(register)
                            .into_iter()
                            .map(|register| read(lane, register))
                            .collect::<Result<Vec<_>, _>>()
                            .map(join)
                    };
                    let read_scalar_pair = |register: u8| {
                        span(register)
                            .into_iter()
                            .map(|register| read_scalar(Source::Register(register)))
                            .collect::<Result<Vec<_>, _>>()
                            .map(join)
                    };
                    match src0 {
                        CompareSource::Vector(register) => check(register)?,
                        CompareSource::Scalar(register) => {
                            read_scalar_pair(register)?;
                        }
                        CompareSource::Immediate(_) => {}
                    }
                    check(src1)?;
                    for lane in (0..lanes).filter(|&lane| executes(lane)) {
                        let s0 = match src0 {
                            CompareSource::Vector(register) => read_pair(lane, register)?,
                            CompareSource::Scalar(register) => read_scalar_pair(register)?,
                            // Table 20: an inline integer is the value 0..64 or
                            // -1..-16 at the operand's width (sign extended).
                            CompareSource::Immediate(bits) => bits as i32 as i64 as u64,
                        };
                        let mut left = s0;
                        let mut right = read_pair(lane, src1)?;
                        if width == CompareWidth::Binary32
                            && let Op::CompareVop3 { abs, neg, .. } = op
                        {
                            let modify = |value: u64, bit: u8| {
                                let mut value = value as u32;
                                if abs & (1 << bit) != 0 {
                                    value &= 0x7fff_ffff;
                                }
                                if neg & (1 << bit) != 0 {
                                    value ^= 0x8000_0000;
                                }
                                u64::from(value)
                            };
                            left = modify(left, 0);
                            right = modify(right, 1);
                        }
                        if comparison.holds_at(width, left, right) {
                            mask |= 1 << lane;
                        }
                    }
                }
                scalars[dst] = Some(mask);
                if dst == VCC_LO {
                    scalars[VCC_HI] = None;
                    lane_derived_vcc = exec != 0 || runtime_exec;
                }
            }
            Op::Branch {
                target: destination,
                condition,
            } => {
                let tests_vcc = matches!(
                    condition,
                    BranchCondition::VccZero | BranchCondition::VccNonzero
                );
                if tests_vcc && scalars[VCC_LO].is_none() {
                    return Err(error(offset, "branch with uninitialized VCC_LO"));
                }
                let tests_runtime_scc =
                    condition == BranchCondition::SccZero && (runtime_scc || proof_scc_dynamic);
                let tests_runtime_exec = matches!(
                    condition,
                    BranchCondition::ExecZero | BranchCondition::ExecNonzero
                ) && runtime_exec;
                let runtime_branch =
                    (tests_vcc && lane_derived_vcc) || tests_runtime_scc || tests_runtime_exec;
                if runtime_branch {
                    let loop_escape = destination > offset
                        && program.iter().any(|instruction| {
                            (offset..destination).contains(&instruction.offset)
                                && matches!(
                                    instruction.op,
                                    Op::Branch { target, .. } if target < instruction.offset
                                )
                        });
                    let inside_loop = program.iter().any(|instruction| {
                        matches!(
                            instruction.op,
                            Op::Branch { target, .. }
                                if target < instruction.offset
                                    && (target..instruction.offset).contains(&offset)
                        )
                    });
                    if !loop_escape && !inside_loop {
                        runtime_branches.push(offset);
                        check_runtime_region(
                            &program[position + 1..],
                            destination,
                            &registers,
                            &scalars,
                            if runtime_exec { u32::MAX } else { exec },
                            pending_read.is_some()
                                || !pending_scalars.is_empty()
                                || pending_ds_return.is_some(),
                            tests_runtime_scc,
                            offset,
                        )?;
                    }
                }
                if destination <= offset
                    && condition == BranchCondition::SccZero
                    && proof_scc_dynamic
                    && !loop_has_countdown(program, destination, offset)
                {
                    return Err(error(
                        offset,
                        "runtime loop termination is not provable in the structured subset",
                    ));
                }
                let take_branch = match condition {
                    BranchCondition::Always => true,
                    BranchCondition::SccZero => {
                        !scc.ok_or_else(|| error(offset, "branch with uninitialized SCC"))?
                    }
                    BranchCondition::VccZero => scalars[VCC_LO] == Some(0),
                    BranchCondition::VccNonzero => scalars[VCC_LO] != Some(0),
                    BranchCondition::ExecZero => exec == 0,
                    BranchCondition::ExecNonzero => exec != 0,
                };
                if take_branch {
                    pc = program
                        .binary_search_by_key(&destination, |instruction| instruction.offset)
                        .map_err(|_| {
                            error(offset, "branch target is not an instruction boundary")
                        })?;
                }
            }
            Op::End => {
                if !pending_scalars.is_empty()
                    || pending_read.is_some()
                    || pending_ds_return.is_some()
                    || pending_write.iter().any(|pending| *pending)
                {
                    return Err(error(offset, "outstanding transfer at termination"));
                }
                return if memory.len() == 4 * buffer.len()
                    || store_executed.iter().all(|stored| *stored)
                {
                    Ok(())
                } else {
                    Err(error(offset, "lane did not write its output"))
                };
            }
            Op::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } => {
                if dmask != 0xf {
                    return Err(error(
                        offset,
                        "resource-information queries require dmask:0xf in the bounded contract",
                    ));
                }
                if dst > 252 {
                    return Err(error(
                        offset,
                        "resource-information destination span exceeds the register file",
                    ));
                }
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, _base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;

                // Read every mip source before writing any destination: the
                // destination range may overlap the coordinate register. An
                // out-of-range mip is outside the public hardware contract, so
                // Xenora's bounded query contract deterministically reads zero.
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let mip = read(lane, coord)?;
                    let valid = mip < desc.mips;
                    let layout = valid.then(|| desc.mip_layouts[mip as usize]);
                    let values = [
                        layout.map_or(0, |layout| layout.width as u32),
                        layout.map_or(0, |layout| layout.height as u32),
                        if valid { 1 } else { 0 },
                        if valid { desc.mips } else { 0 },
                    ];
                    for (component, value) in values.into_iter().enumerate() {
                        writes.push((lane, dst + component as u8, value));
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageStore {
                data,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                if image_texture.is_none() {
                    let bytes = buffer
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .collect::<Vec<u8>>();
                    let required = desc
                        .required_size()
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let data = bytes
                        .get(base..base.saturating_add(required))
                        .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                    image_texture = Some(data.to_vec());
                }

                // Validate every active lane before any mutation so a refusal
                // never exposes a partial store. DMASK-selected source data is
                // packed consecutively in R,G,B,A order.
                let mut writes = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let x = read(lane, coord)?;
                    let y = read(lane, coord + 1)?;
                    let mip = if explicit_mip {
                        read(lane, coord + 2)?
                    } else {
                        0
                    };
                    if texture_sampling::load_rgba8_2d(
                        image_texture.as_ref().expect("image overlay initialized"),
                        &desc,
                        mip,
                        x,
                        y,
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?
                    .is_none()
                    {
                        return Err(error(offset, "typed image store is outside the resource"));
                    }
                    let mut components = [0u8; 4];
                    let mut slot = data;
                    for (component, output) in components.iter_mut().enumerate() {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        let bits = read(lane, slot)?;
                        *output = texture_sampling::store_unorm8_component(bits)
                            .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                        slot += 1;
                    }
                    writes.push((lane, mip, x, y, components));
                }
                for (lane, mip, x, y, components) in writes {
                    texture_sampling::store_rgba8_2d(
                        image_texture.as_mut().expect("image overlay initialized"),
                        &desc,
                        mip,
                        x,
                        y,
                        components,
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    pending_write[lane] = true;
                }
            }
            Op::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                if pending_write.iter().any(|pending| *pending) {
                    return Err(error(offset, "image load before the store wait"));
                }
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                if image_texture.is_none() {
                    let bytes = buffer
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .collect::<Vec<u8>>();
                    let required = desc
                        .required_size()
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let data = bytes
                        .get(base..base.saturating_add(required))
                        .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                    image_texture = Some(data.to_vec());
                }
                let data = image_texture.as_ref().expect("image overlay initialized");

                // Every source is read before any destination write. Out-of-range
                // coordinates and mip levels deterministically read zero in this
                // bounded typed-load contract.
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let x = read(lane, coord)?;
                    let y = read(lane, coord + 1)?;
                    let mip = if explicit_mip {
                        read(lane, coord + 2)?
                    } else {
                        0
                    };
                    let texel = texture_sampling::load_rgba8_2d(data, &desc, mip, x, y)
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        let value = texel.map_or(0, |texel| {
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits()
                        });
                        writes.push((lane, slot, value));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;
                let component = usize::try_from(dmask.trailing_zeros()).unwrap();
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let u = read(lane, coord)?;
                    let v = read(lane, coord + 1)?;
                    let texels = texture_sampling::gather4_rgba8_2d(
                        data,
                        &desc,
                        f32::from_bits(u),
                        f32::from_bits(v),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    for (index, texel) in texels.iter().enumerate() {
                        writes.push((
                            lane,
                            dst + index as u8,
                            (f32::from(texel[component]) / 255.0).to_bits(),
                        ));
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;

                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let derivatives = [
                        read(lane, coord)?,
                        read(lane, coord + 1)?,
                        read(lane, coord + 2)?,
                        read(lane, coord + 3)?,
                    ];
                    let mip = texture_sampling::derivative_mip(derivatives, &desc)
                        .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let texel = texture_sampling::sample_rgba8_2d(
                        data,
                        &desc,
                        mip,
                        f32::from_bits(read(lane, coord + 4)?),
                        f32::from_bits(read(lane, coord + 5)?),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        writes.push((
                            lane,
                            slot,
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits(),
                        ));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::ImageSample {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                explicit_lod,
                biased,
            } => {
                // The T# and S# descriptors are wave-uniform: read and validate
                // them once, then sample for each active lane.
                let resource_words = read_descriptor_words(&scalars, resource, 8, offset)?;
                let sampler_words = read_descriptor_words(&scalars, sampler, 4, offset)?;
                let (desc, base) = texture_sampling::parse_resource_descriptor(
                    resource_words[..8].try_into().unwrap(),
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                texture_sampling::validate_sampler_descriptor(
                    sampler_words.try_into().unwrap(),
                    desc.mips - 1,
                )
                .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let bytes = buffer
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<u8>>();
                let required = desc
                    .required_size()
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                let data = bytes
                    .get(base..base.saturating_add(required))
                    .ok_or_else(|| error(offset, "texture data outside the input buffer"))?;

                // Active lanes sample and write one VGPR per DMASK component.
                // All sources are read before any destination is written, so a
                // destination may overlap a coordinate register. A biased sample
                // is bounded to wave-uniform coordinate bits: then the derivative
                // LOD is zero and the instruction bias is the explicit mip level.
                if biased {
                    let mut uniform_coordinates = None;
                    for lane in (0..lanes).filter(|&lane| executes(lane)) {
                        let coordinates = (read(lane, coord + 1)?, read(lane, coord + 2)?);
                        if let Some(expected) = uniform_coordinates {
                            if coordinates != expected {
                                return Err(error(
                                    offset,
                                    "biased image sample coordinates are not wave-uniform",
                                ));
                            }
                        } else {
                            uniform_coordinates = Some(coordinates);
                        }
                    }
                }
                let mut writes: Vec<(usize, u8, u32)> = Vec::new();
                for lane in (0..lanes).filter(|&lane| executes(lane)) {
                    let (u, v) = if biased {
                        (read(lane, coord + 1)?, read(lane, coord + 2)?)
                    } else {
                        (read(lane, coord)?, read(lane, coord + 1)?)
                    };
                    let mip = if explicit_lod {
                        let lod_word = if biased {
                            read(lane, coord)?
                        } else {
                            read(lane, coord + 2)?
                        };
                        texture_sampling::lod_to_mip(lod_word, &desc)
                            .map_err(|detail| error(offset, descriptor_detail(detail)))?
                    } else {
                        0
                    };
                    let texel = texture_sampling::sample_rgba8_2d(
                        data,
                        &desc,
                        mip,
                        f32::from_bits(u),
                        f32::from_bits(v),
                    )
                    .map_err(|detail| error(offset, descriptor_detail(detail)))?;
                    let mut slot = dst;
                    for component in 0..4u8 {
                        if dmask & (1 << component) == 0 {
                            continue;
                        }
                        writes.push((
                            lane,
                            slot,
                            (f32::from(texel[usize::from(component)]) / 255.0).to_bits(),
                        ));
                        slot += 1;
                    }
                }
                for (lane, dst, value) in writes {
                    if dst == 0 || pending_vmem_contains(&pending_read, dst) {
                        return Err(error(offset, "write to immutable or pending VGPR"));
                    }
                    registers[lane][usize::from(dst)] = Some(value);
                }
            }
            Op::GraphicsExport { .. }
            | Op::GraphicsInterpolate { .. }
            | Op::ImageSampleGraphics { .. }
            | Op::ImageGetResInfoGraphics { .. }
            | Op::GraphicsCompareExec(..) => {
                return Err(error(
                    offset,
                    "graphics-only instruction in compute execution",
                ));
            }
        }
        if ds_returning {
            let mut returned = Vec::with_capacity(lanes);
            for (lane, (first, extra)) in results.into_iter().zip(extra_ds_results).enumerate() {
                let [second, third, fourth] = extra;
                let values = [first, second, third, fourth];
                for (register, _) in values.iter().flatten() {
                    registers[lane][usize::from(*register)] = None;
                }
                returned.push(values);
            }
            pending_ds_return = Some(returned);
            continue;
        }
        for (lane, result) in results.into_iter().enumerate() {
            if let Some((dst, value)) = result {
                let ds_pending = pending_ds_return
                    .as_ref()
                    .and_then(|returned| returned.get(lane))
                    .is_some_and(|values| {
                        values
                            .iter()
                            .flatten()
                            .any(|(register, _)| *register == dst)
                    });
                if dst == 0 || pending_vmem_contains(&pending_read, dst) || ds_pending {
                    return Err(error(offset, "write to immutable or pending VGPR"));
                }
                registers[lane][usize::from(dst)] = Some(value);
            }
        }
    }
    Err(error(0, "missing decoded termination"))
}

/// docs/shaders/vector-compare.md section 6: code skipped by `s_cbranch_vccz`
/// on a lane-derived VCC_LO may hold only integer vector ALU instructions
/// whose destinations and sources are ready at the branch. Checked on the
/// code itself, whether or not the branch is taken.
/// The normal SGPR an operation writes, apart from a scalar load.
fn scalar_destination(op: Op) -> Option<usize> {
    match op {
        Op::ScalarMove(dst, _)
        | Op::ScalarUnary(_, dst, _)
        | Op::Scalar(_, dst, ..)
        | Op::CompareVop3 { dst, .. }
        | Op::ReadFirstLane(dst, _) => Some(usize::from(dst)),
        Op::ScalarImmediate(kind, dst, _) if !matches!(kind, ScalarImmediate::Compare(_)) => {
            Some(usize::from(dst))
        }
        _ => None,
    }
}

/// The normal SGPRs a scalar operation reads, as far as their origin matters.
fn scalar_sources(op: Op) -> impl Iterator<Item = usize> {
    let reg = |r| Some(Source::Register(r));
    let sources = match op {
        Op::ScalarMove(_, source) | Op::ScalarUnary(_, _, source) => {
            [Some(source), None, None, None]
        }
        Op::Scalar(_, _, left, right)
        | Op::CompareEqual(left, right)
        | Op::ScalarCompare(_, left, right) => [Some(left), Some(right), None, None],
        Op::ScalarCompare64 { src0, src1, .. } => {
            [reg(src0), reg(src0 + 1), reg(src1), reg(src1 + 1)]
        }
        Op::ScalarBitTest {
            wide, src0, src1, ..
        } => [
            reg(src0),
            wide.then_some(Source::Register(src0 + 1)),
            reg(src1),
            None,
        ],
        Op::ScalarImmediate(kind, register, _) if kind != ScalarImmediate::Move => {
            [reg(register), None, None, None]
        }
        Op::ReadFirstLane(_, CompareSource::Scalar(src)) => [reg(src), None, None, None],
        _ => [None, None, None, None],
    };
    sources
        .into_iter()
        .flatten()
        .filter_map(|source| match source {
            Source::Register(register) => Some(usize::from(register)),
            Source::Immediate(_) => None,
        })
}

#[allow(clippy::too_many_arguments)]
fn check_runtime_region(
    following: &[DecodedInstruction],
    end: usize,
    registers: &[[Option<u32>; 256]],
    scalars: &[Option<u32>; 128],
    exec: u32,
    load_pending: bool,
    allow_else: bool,
    branch: usize,
) -> Result<(), ReferenceError> {
    if load_pending {
        return Err(error(branch, "runtime branch with an outstanding load"));
    }
    // An `s_branch` that ends the skipped part makes the code up to its target
    // an `else` part, under the same rules.
    let mut end = end;
    let mut has_else = false;
    let ready = |register: u8| {
        registers
            .iter()
            .all(|lane| lane[usize::from(register)].is_some())
    };
    for instruction in following {
        let offset = instruction.offset;
        if offset >= end {
            break;
        }
        if let Op::Branch {
            target,
            condition: BranchCondition::Always,
        } = instruction.op
            && allow_else
            && !has_else
            && offset + instruction.byte_len == end
        {
            if target < end {
                return Err(error(offset, "runtime else requires a forward target"));
            }
            (end, has_else) = (target, true);
            continue;
        }
        let (dst, vector_sources, scalar_source) = match instruction.op {
            Op::Move(dst, Source::Register(src)) => (dst, vec![src], None),
            Op::Move(dst, Source::Immediate(_)) => (dst, vec![], None),
            Op::MoveScalar(dst, src) => (dst, vec![], Some(src)),
            Op::Add(dst, lhs, rhs) => (dst, vec![lhs, rhs], None),
            Op::Vector(_, dst, lhs, rhs) => (dst, vec![lhs, rhs], None),
            _ => {
                return Err(error(
                    offset,
                    "runtime branch skips a non-integer-vector instruction",
                ));
            }
        };
        if dst == 0 || !ready(dst) {
            return Err(error(
                offset,
                "runtime branch skips a write to an uninitialized VGPR",
            ));
        }
        if exec == 0 {
            continue;
        }
        if vector_sources.into_iter().any(|register| !ready(register)) {
            return Err(error(offset, "runtime branch skips an unready VGPR read"));
        }
        if let Some(register) = scalar_source
            && scalars[usize::from(register)].is_none()
        {
            return Err(error(offset, "runtime branch skips an unknown SGPR read"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");

    #[test]
    fn computes_the_independent_known_answers() {
        let input = [0, 1, u32::MAX, 0u32.wrapping_sub(0x1234_5678)];
        let expected = [0x1234_5678, 0x1234_5679, 0x1234_5677, 0];
        assert_eq!(execute(FIXTURE, &input), Ok(expected.to_vec()));
    }

    #[test]
    fn readfirstlane_writes_an_sgpr_with_the_lane_zero_value() {
        // buffer_load_dword v1, v0, s[0:3], 0; s_waitcnt lgkmcnt(0);
        // v_readfirstlane_b32 s9, v1 (VOP1 opcode 2; the destination field
        // bits 17-24 are an SGPR index); v_mov_b32 v2, s9;
        // buffer_store_dword v0, v2, s[0:3], 0; s_endpgm.
        let code = [
            0xe030_2000, 0x8000_0100, 0xbf8c_3f70, 0x7e12_0501, 0x7e04_0209, 0xe070_2000, 0x8001_0200,
            0xbbfd_0000, 0xbf81_0000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
        // Every lane stores lane 0's loaded input, read back through the SGPR.
        assert_eq!(
            execute(&code, &[0x1111_2222, 0x3333_4444, 0x5555_6666]),
            Ok(vec![0x1111_2222; 3])
        );
        // The same-numbered VGPR is not written: reading v9 fails instead.
        let mut vgpr_read = code.clone();
        vgpr_read[16..20].copy_from_slice(&0x7e04_0309u32.to_le_bytes()); // v_mov_b32 v2, v9
        assert!(execute(&vgpr_read, &[1, 2]).is_err());
    }

    #[test]
    fn executes_both_scalar_branch_outcomes() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let inputs = [0, u32::MAX, 0x1234_5678];
        assert_eq!(
            execute(fixture, &inputs),
            Ok(vec![0x1234_5678, 0x12cb_5687, 0x1200_5600])
        );
        let mut equal = *fixture;
        equal[17] = 0x87; // Compare s8 with 7, so the SCC-zero edge is not taken.
        assert_eq!(execute(&equal, &inputs), Ok(vec![0; 3]));
    }

    #[test]
    fn rejects_invalid_branch_even_when_not_taken() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let mut invalid = *fixture;
        invalid[17] = 0x87;
        invalid[20] = 3; // Target byte 36, the VOP1 literal.
        assert_eq!(
            execute(&invalid, &[0]).unwrap_err().detail,
            "branch target is not an instruction boundary"
        );
    }

    #[test]
    fn rejects_a_non_terminating_backward_loop() {
        let code = [0xbf82_ffff_u32, 0xbf81_0000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            execute(&code, &[0]).unwrap_err().detail,
            "loop does not terminate within the execution budget"
        );
    }

    #[test]
    fn accepts_untaken_backward_branch() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let mut equal = *fixture;
        equal[17] = 0x87; // SCC set, so the backward s_cbranch_scc0 is not taken.
        equal[20..22].copy_from_slice(&(-1i16).to_le_bytes());
        assert_eq!(execute(&equal, &[0, 1]), Ok(vec![0, 0]));
    }

    #[test]
    fn executes_exact_float_fixture_and_rejects_subnormal_operand() {
        let fixture = include_bytes!("../../../fixtures/rdna2/float-exact.bin");
        assert_eq!(
            execute(fixture, &[0, u32::MAX]),
            Ok(vec![0x410c_0000, 0x4120_0000])
        );
        let mut broken = *fixture;
        broken[36..40].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            execute(&broken, &[0]).unwrap_err().detail,
            "binary32 operand or result outside domain"
        );
    }

    #[test]
    fn rejects_truncated_programs_and_trailing_bytes() {
        for length in 0..FIXTURE.len() {
            assert!(
                execute(&FIXTURE[..length], &[0]).is_err(),
                "length {length}"
            );
        }
        let mut trailing = FIXTURE.to_vec();
        trailing.push(0);
        assert_eq!(execute(&trailing, &[0]).unwrap_err().offset, FIXTURE.len());
    }

    #[test]
    fn rejects_access_before_wait() {
        let mut no_read_wait = FIXTURE.to_vec();
        no_read_wait.drain(8..12);
        assert_eq!(
            execute(&no_read_wait, &[1]).unwrap_err().detail,
            "VGPR read before load wait"
        );
        let mut no_write_wait = FIXTURE.to_vec();
        no_write_wait.drain(36..40);
        assert_eq!(
            execute(&no_write_wait, &[1]).unwrap_err().detail,
            "outstanding transfer at termination"
        );
    }

    #[test]
    fn decodes_high_register_indices() {
        // V_MOV_B32 v255, v254 and V_ADD_NC_U32 v255, v128, v255.
        let code = [
            0xfe, 0x03, 0xfe, 0x7f, 0xff, 0, 0x25, 0xd5, 0x80, 0xff, 0x03, 0x02, 0, 0, 0x81, 0xbf,
        ];
        assert_eq!(
            decode(&code),
            Ok(vec![
                DecodedInstruction {
                    offset: 0,
                    byte_len: 4,
                    op: Op::Move(255, Source::Register(254))
                },
                DecodedInstruction {
                    offset: 4,
                    byte_len: 8,
                    op: Op::Add(255, 128, 255)
                },
                DecodedInstruction {
                    offset: 12,
                    byte_len: 4,
                    op: Op::End
                },
            ])
        );
    }

    const IMAGE_SAMPLE_LZ_FIXTURE: &[u8] =
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask1.bin");
    const IMAGE_SAMPLE_L_LOD1_FIXTURE: &[u8] =
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod1.bin");

    /// The 20 per-lane (u, v) cases. Every value has a zero low 16-bit half so
    /// the fixture can pack both into one word (see `packed`).
    const IMAGE_SAMPLE_CASES: [(f32, f32); 20] = [
        (0.125, 0.125), // mip 0 texel (0, 0) centre
        (0.375, 0.125), // texel (1, 0)
        (0.625, 0.125), // texel (2, 0)
        (0.875, 0.125), // texel (3, 0)
        (0.125, 0.375), // texel (0, 1)
        (0.125, 0.625), // texel (0, 2)
        (0.125, 0.875), // texel (0, 3)
        (0.875, 0.875), // texel (3, 3)
        (0.25, 0.25),   // exactly on the edge: 0.25 * 4 = 1.0
        (0.5, 0.5),     // exactly on the edge: 0.5 * 4 = 2.0
        (-0.5, 0.125),  // u < 0 clamps to x = 0
        (1.5, 0.125),   // u > 1 clamps to x = 3
        (0.125, 1.5),   // v > 1 clamps to y = 3
        (-0.5, -0.5),   // both clamp to the first texel
        (1.5, 1.5),     // both clamp to the last texel
        (0.0, 0.0),     // first texel
        (1.0, 1.0),     // last texel
        (0.75, 0.25),   // texel (3, 1)
        (0.25, 0.75),   // texel (1, 3)
        (0.5, 0.25),    // texel (2, 1)
    ];

    fn packed(u: f32, v: f32) -> u32 {
        (u.to_bits() >> 16) | (v.to_bits() & 0xffff_0000)
    }

    /// Texel byte `(level << 6) | (y << 4) | (x << 2) | channel` makes every
    /// channel of every texel distinct.
    fn texel_byte(level: u32, x: usize, y: usize, channel: usize) -> u8 {
        ((level << 6) | ((y as u32) << 4) | ((x as u32) << 2) | channel as u32) as u8
    }

    /// The 4x4 mip 0 followed by the 2x2 mip 1, packed as little-endian words.
    fn image_sample_texels() -> Vec<u32> {
        let mut bytes = Vec::new();
        for level in 0..2u32 {
            let extent = 4usize >> level;
            for y in 0..extent {
                for x in 0..extent {
                    for channel in 0..4 {
                        bytes.push(texel_byte(level, x, y, channel));
                    }
                }
            }
        }
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect()
    }

    /// The synthetic input: a 4x4 RGBA8 unorm T# with two levels (base field 1
    /// = byte offset 0x100), an S# with point mip filtering and a 1.0 maximum
    /// LOD, the 20 packed coordinate cases at words 12..32, and the texels at
    /// word 64.
    fn image_sample_input() -> Vec<u32> {
        let mut input = vec![
            0x0000_0001, // T# base-address field 1 -> byte offset 0x100
            0xC380_0000, // min lod 0, format 56, width-1 3 high bits
            0x8000_C000, // width-1 3 low bits, height-1 3, resource level 1
            0x9001_0fac, // dst_sel RGBA, base 0, last 1, type 9 (2D)
            0,
            0,
            0,
            0,           // 256-bit extension words (zero for a 2D texture)
            0x0000_0092, // S# clamp_x/y/z = ClampLastTexel (2)
            0x0010_0000, // S# max lod 0x100 = 1.0 (4.8 fixed point)
            0x0400_0000, // S# mip filter point (1) at 91:90
            0,
        ];
        input.extend(IMAGE_SAMPLE_CASES.map(|(u, v)| packed(u, v)));
        input.resize(64, 0);
        input.extend(image_sample_texels());
        input
    }

    fn texel_index(u: f32, v: f32, mip: u32) -> (usize, usize) {
        let extent = 4usize >> mip;
        let x = ((u.clamp(0.0, 1.0) * extent as f32).floor() as usize).min(extent - 1);
        let y = ((v.clamp(0.0, 1.0) * extent as f32).floor() as usize).min(extent - 1);
        (x, y)
    }

    /// One output word per dispatch index. Every lane loads its packed coordinate
    /// word `input[lane]`, splits it into u (low half shifted into the float's
    /// high half) and v (high half), and samples `component` of the mip.
    fn image_sample_expected(input: &[u32], mip: u32, component: usize) -> Vec<u32> {
        input
            .iter()
            .map(|&word| {
                let u = f32::from_bits((word & 0xffff) << 16);
                let v = f32::from_bits(word & 0xffff_0000);
                let (x, y) = texel_index(u, v, mip);
                (f32::from(texel_byte(mip, x, y, component)) / 255.0).to_bits()
            })
            .collect()
    }

    #[test]
    fn decodes_and_executes_image_sample_lz() {
        let program = decode(IMAGE_SAMPLE_LZ_FIXTURE).expect("decode image-sample fixture");
        assert!(program.iter().any(|instruction| matches!(
            instruction.op,
            Op::ImageSample {
                explicit_lod: false,
                ..
            }
        )));
        let input = image_sample_input();
        let output = execute(IMAGE_SAMPLE_LZ_FIXTURE, &input).expect("execute");
        assert_eq!(output, image_sample_expected(&input, 0, 0));
        // The selected red channel differs across the grid; the test would not
        // pass with a single texel or a dropped coordinate.
        assert!(output.windows(2).any(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn decodes_and_executes_image_sample_l_at_lod_one() {
        let program = decode(IMAGE_SAMPLE_L_LOD1_FIXTURE).expect("decode image-sample_l fixture");
        assert!(program.iter().any(|instruction| matches!(
            instruction.op,
            Op::ImageSample {
                explicit_lod: true,
                ..
            }
        )));
        let input = image_sample_input();
        let output = execute(IMAGE_SAMPLE_L_LOD1_FIXTURE, &input).expect("execute");
        assert_eq!(output, image_sample_expected(&input, 1, 0));
        assert_ne!(output, image_sample_expected(&input, 0, 0));
    }

    /// The image-sample program with a partial EXEC mask: the masked lanes
    /// sample and the rest keep the value their destination already held.
    /// The words match the assembled fixture, with `s_mov_b32 exec_lo, mask`
    /// between the destination initialisation and the sample.
    fn image_sample_program(mask: u32) -> Vec<u8> {
        let mut words: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
        words.extend([
            0xf428_0200,
            0xfa00_0000, // s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0
            0xf428_0300,
            0xfa00_0010, // s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10
            0xf428_0400,
            0xfa00_0020, // s_buffer_load_dwordx4 s[16:19], s[0:3], 0x20
            0xbf8c_c07f, // s_waitcnt lgkmcnt(0)
            0xe030_2000,
            0x8000_0100, // buffer_load_dword v1, v0, s[0:3], 0 idxen
            0xbf8c_3f70, // s_waitcnt vmcnt(0)
            0x7e16_0290, // v_mov_b32_e32 v11, 16
            0x3404_030b, // v_lshlrev_b32_e32 v2, v11, v1
            0x7e14_02ff,
            0xffff_0000,        // v_mov_b32_e32 v10, 0xffff0000
            0x3606_030a,        // v_and_b32_e32 v3, v10, v1
            0x7e0a_0290,        // v_mov_b32_e32 v5, 16: the prior destination value
            0xbefe_0380 | mask, // s_mov_b32 exec_lo, mask
            0xf09c_0108,
            0x0082_0502, // image_sample_lz v5, v[2:3], s[8:15], s[16:19] dmask:0x1
            0xbefe_03c1, // s_mov_b32 exec_lo, -1: the store needs a full wave
            0xe070_2000,
            0x8001_0500, // buffer_store_dword v5, v0, s[4:7], 0 idxen
            0xbbfd_0000, // s_waitcnt_vscnt null, 0
            0xbf81_0000, // s_endpgm
        ]);
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// An inactive lane keeps the value its destination already held: the
    /// sample writes only the lanes the EXEC mask selects.
    #[test]
    fn image_sample_keeps_the_prior_destination_in_inactive_lanes() {
        let input = image_sample_input();
        let sampled = image_sample_expected(&input, 0, 0);
        // Lanes 0 and 2 of every wave sample; the rest keep the sixteen the
        // destination was initialised with.
        let expected: Vec<u32> = sampled
            .iter()
            .enumerate()
            .map(|(index, value)| match index % 32 {
                0 | 2 => *value,
                _ => 16,
            })
            .collect();
        let output = execute(&image_sample_program(0b101), &input).expect("execute");
        assert_eq!(output, expected);
        // An active lane holds the sample and an inactive one its prior value.
        assert_eq!(output[0], sampled[0]);
        assert_eq!(output[1], 16);
        assert_eq!(output[3], 16);
    }

    #[test]
    fn image_sample_lz_rejects_invalid_descriptors() {
        let rejects = |input: Vec<u32>, detail: &str| {
            assert_eq!(
                execute(IMAGE_SAMPLE_LZ_FIXTURE, &input).unwrap_err().detail,
                detail
            );
        };
        // A nonzero 256-bit extension word is refused.
        let mut input = image_sample_input();
        input[4] = 1;
        rejects(input, "nonzero 256-bit resource extension words");
        // A sampler that is not point-and-clamp is refused.
        let mut input = image_sample_input();
        input[8] = 0; // clamp_x = Wrap (0), not ClampLastTexel (2)
        rejects(
            input,
            "sampler addressing is not clamp-to-last-texel with normalized coordinates",
        );
        // A resource of the wrong type is refused.
        let mut input = image_sample_input();
        input[3] = 0x8000_0fac; // type 8 (1D), not 9 (2D)
        rejects(input, "resource descriptor is not a 2D image");
        // Reserved width and height bits are refused.
        let mut input = image_sample_input();
        input[2] |= 1 << 12;
        rejects(input, "resource width or height sets a reserved high bit");
        // A swizzled resource is refused.
        let mut input = image_sample_input();
        input[3] |= 1 << 20;
        rejects(input, "resource swizzle mode is not linear");
        // A nonzero resource minimum LOD is refused.
        let mut input = image_sample_input();
        input[1] |= 1 << 8;
        rejects(input, "resource minimum LOD is nonzero");
        // A last level below the base level is refused.
        let mut input = image_sample_input();
        input[3] = (input[3] & !(0xf << 16)) | (1 << 12);
        rejects(input, "resource last level is below base level");
        // A mip filter of none is refused.
        let mut input = image_sample_input();
        input[10] = 0;
        rejects(input, "sampler mip filtering is not point");
        // A nonzero z filter, a mismatched clamp z, a LOD bias, a nonzero
        // minimum LOD and a maximum LOD below the last level are all refused.
        let mut input = image_sample_input();
        input[10] |= 1 << 24;
        rejects(input, "sampler filtering is not point");
        let mut input = image_sample_input();
        input[8] = 0x12;
        rejects(
            input,
            "sampler addressing is not clamp-to-last-texel with normalized coordinates",
        );
        let mut input = image_sample_input();
        input[10] |= 1;
        rejects(input, "sampler sets bits the validator does not support");
        let mut input = image_sample_input();
        input[9] = 1;
        rejects(
            input,
            "sampler LOD range does not cover the resource mip levels",
        );
        let mut input = image_sample_input();
        input[9] = 0;
        rejects(
            input,
            "sampler LOD range does not cover the resource mip levels",
        );
    }
}
