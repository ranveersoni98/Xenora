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

/// Operations decoded independently by the reference interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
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
    /// Non-D16 typed-buffer load in the tightly packed 32-bit subset. The
    /// register index is a record index and is scaled by `components` words.
    TypedLoad {
        data: u8,
        index: u8,
        resource: u8,
        components: u8,
    },
    /// Non-D16 typed-buffer store in the tightly packed 32-bit subset.
    TypedStore {
        data: u8,
        index: u8,
        resource: u8,
        components: u8,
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
    /// VOP3 masked bit count (`V_MBCNT_LO_U32_B32` opcode 869, `hi` false;
    /// `V_MBCNT_HI_U32_B32` opcode 870, `hi` true): destination, the mask
    /// source SRC0 and the accumulator source SRC1 (guide 12.12, printed
    /// page 184). The count reads ThreadPosition, so it is not a per-lane
    /// function of the sources alone; `exec_lo`/`exec_hi` appear here only
    /// when a program selects them as a source.
    VectorMbcnt {
        dst: u8,
        hi: bool,
        src0: CompareSource,
        src1: CompareSource,
    },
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
    ReadFirstLane(u8, CompareSource),
    /// VOP1 `v_swap_b32` (opcode 101): exchanges VDST and the SRC0 VGPR.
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
