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
    VectorFloatAluVop3Op, VectorIntegerTernaryVop3Op, VectorLdexpF16Vop3Op, VectorMbcntOp,
    VectorPackF16Vop3Op, VectorPackedOp, VectorSwapOp, VectorTernaryVop3Op, VectorUnaryOp,
    VectorUnaryVop3Op,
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

include!("lib_parts/operands.rs");
/// Instruction forms accepted by the gfx1030 decoder.
/// Vector operations use VGPR indices and scalar operations use SGPR indices.
/// The buffer `resource` is the first SGPR of its four-word descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub enum Instruction {
    // PHOENIX_NATIVE_BATCH_V9: preserve instruction boundaries for no-ops.
    /// Scalar delay/no-op. No architectural register or memory writes.
    ScalarNop {
        cycles: u16,
    },
    /// Vector no-op, including VOP3 encodings carrying an unused literal.
    VectorNop,
    // PHOENIX_NATIVE_BATCH_V10: instruction-cache hint, not a register write.
    InstructionPrefetch {
        hint: u16,
    },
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
    FlatLoadDword {
        data: u8,
        addr: u8,
    },
    /// Flat 128-bit read of four consecutive dwords into consecutive VGPRs.
    FlatLoadDwordx4 {
        data: u8,
        addr: u8,
    },
    /// Flat 32-bit write through the per-lane 64-bit address pair `addr`.
    FlatStoreDword {
        data: u8,
        addr: u8,
    },
    /// Flat 128-bit write of four consecutive dwords from consecutive VGPRs.
    FlatStoreDwordx4 {
        data: u8,
        addr: u8,
    },
    /// Scratch unsigned 8-bit read, zero-extended into `data`.
    ScratchLoadUbyte {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch signed 8-bit read, sign-extended into `data`.
    ScratchLoadSbyte {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch unsigned 16-bit read, zero-extended into `data`.
    ScratchLoadUshort {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch signed 16-bit read, sign-extended into `data`.
    ScratchLoadSshort {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 32-bit read at the per-lane 32-bit private-memory offset `addr`.
    ScratchLoadDword {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 64-bit read of two consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx2 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 96-bit read of three consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx3 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 128-bit read of four consecutive dwords into consecutive VGPRs.
    ScratchLoadDwordx4 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 8-bit write of the low byte of `data`.
    ScratchStoreByte {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 16-bit write of the low halfword of `data`.
    ScratchStoreShort {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 32-bit write at the per-lane 32-bit private-memory offset `addr`.
    ScratchStoreDword {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 64-bit write of two consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx2 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 96-bit write of three consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx3 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Scratch 128-bit write of four consecutive dwords from consecutive VGPRs.
    ScratchStoreDwordx4 {
        data: u8,
        addr: u8,
        imm: i16,
    },
    /// Global 32-bit read through the per-lane 64-bit address pair `addr`.
    GlobalLoadDword {
        data: u8,
        addr: u8,
    },
    /// Global 128-bit read of four consecutive dwords into consecutive VGPRs.
    GlobalLoadDwordx4 {
        data: u8,
        addr: u8,
    },
    /// Global 32-bit write through the per-lane 64-bit address pair `addr`.
    GlobalStoreDword {
        data: u8,
        addr: u8,
    },
    /// Global 128-bit write of four consecutive dwords from consecutive VGPRs.
    GlobalStoreDwordx4 {
        data: u8,
        addr: u8,
    },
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
    MoveB32 {
        dst: u8,
        src: VectorSource,
    },
    /// VOP1 unary integer operation with a single VGPR result.
    VectorUnary {
        op: VectorUnaryOp,
        dst: u8,
        src: VectorSource,
    },
    /// VOP1 register swap. Both operands are inputs and outputs.
    VectorSwap {
        op: VectorSwapOp,
        dst: u8,
        src: u8,
    },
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
    VectorBinaryMixedVop3 {
        op: VectorBinaryVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
    },
    ScalarPointerLoad {
        dst: u8,
        base: u8,
        offset: u32,
        dwords: u8,
    },
    InterpolateMove {
        dst: u8,
        parameter: u8,
        attribute: u8,
        component: u8,
    },
    // PHOENIX_FIRST_LIGHT_V14: preserve native operands instead of collapsing
    // them into incompatible fixture instructions.
    // PHOENIX_FIRST_LIGHT_V15: distinguish offset, NSA and arithmetic semantics.
    NativeScalarAddF32 {
        dst: u8,
        src0: u8,
        src1: u8,
    },
    NativeCndmaskImmediate {
        dst: u8,
        src0: u32,
        src1: u32,
    },
    NativeReadLane {
        dst: u8,
        src: u8,
        lane: u8,
    },
    NativeCmpxEqU32 {
        src: u8,
    },
    // PHOENIX_V55_OPERANDS: preserve the second operand, NSA coordinates and scalar offset.
    NativeCmpxEqU32Mixed {
        src0: VectorSource,
        src1: u8,
    },
    // V77-D: VOP1 v_cmpx_*_f32 (opcodes 16-30 in bits 25-17): float
    // compare writing EXEC, src1 a raw VGPR number.
    NativeCmpxF32 {
        op: VectorCompareOp,
        src0: VectorSource,
        src1: u8,
    },
    NativeImageSample2d {
        dst: u8,
        coords: [u8; 2],
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    /// MIMG implicit-LOD sample, DIM_2D_ARRAY with NSA2 addressing:
    /// three VGPR coordinates (u, v, array slice).
    NativeImageSample2dArray {
        dst: u8,
        coords: [u8; 3],
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    NativeScalarPointerLoadReg {
        dst: u8,
        base: u8,
        offset: u32,
        soffset: u8,
        dwords: u8,
    },
    NativeNullMove,
    NativeFmacF32 {
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        abs: u8,
        neg: u8,
        omod: u8,
        clamp: bool,
    },
    // PHOENIX_V50_SHADER_RESOURCE_RECOVERY: VOP3 FP32 FMA, distinct addend.
    NativeFmaF32 {
        dst: u8,
        sources: [VectorSource; 3],
        abs: u8,
        neg: u8,
        omod: u8,
        clamp: bool,
    },
    // PHOENIX_V62_MIXED_F32
    NativeBinaryF32Vop3 {
        op: VectorAluVop3Op,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
        abs: u8,
        neg: u8,
        omod: u8,
        clamp: bool,
    },
    // PHOENIX_V51_MASK_RESOURCE
    NativeMaskPair {
        dst: u8,
        src: u8,
        wqm: bool,
    },
    // PHOENIX_V53_EXEC_RESTORE
    NativeMaskLogic {
        dst: u8,
        src0: u8,
        src1: u8,
        op: u8,
    },
    NativeFloatTripleMixed {
        dst: u8,
        sources: [VectorSource; 3],
        mode: u8,
        abs: u8,
        neg: u8,
    },
    NativeFloatTriple {
        dst: u8,
        sources: [u8; 3],
        mode: u8,
    },
    NativeExpF32 {
        dst: u8,
        src: VectorSource,
    },
    NativeBufferLoad4Offset {
        dst: u8,
        address: u8,
        resource: u8,
    },
    NativeImageStore {
        data: u8,
        coords: [u8; 3],
        array: bool,
        resource: u8,
        dmask: u8,
    },
    NativeWaitCounts {
        vm: u8,
        exp: u8,
        lgkm: u8,
    },
    NativeSampleArrayL {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    NativeGather4Lz {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    NativeBufferLoad3 {
        dst: u8,
        address: u8,
        resource: u8,
    },
    NativeCompressedExport {
        target: u8,
        sources: [u8; 2],
        done: bool,
        valid_mask: bool,
    },
    NativeLogF32 {
        dst: u8,
        src: VectorSource,
    },
    NativeRcpF32 {
        dst: u8,
        src: VectorSource,
    }, // PHOENIX_V59_RCP
    // PHOENIX_V70_SQRT: GFX10 VOP1 opcode 51 (bits 9-16), v_sqrt_f32
    // (LLVM V_SQRT_F32 = 0x33). Mirrors the NativeRcpF32 contract.
    NativeSqrtF32 {
        dst: u8,
        src: VectorSource,
    },
    // V77-D: GFX10 VOP1 v_cos_f32 (opcode 54) / v_sin_f32 (opcode 53).
    // Mirrors the NativeRcpF32 contract (argument in radians).
    NativeCosF32 {
        dst: u8,
        src: VectorSource,
    },
    NativeSinF32 {
        dst: u8,
        src: VectorSource,
    },
    // PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2, v_readfirstlane_b32.
    // Destination SGPR receives the source value of lane 0 of the wave.
    NativeReadFirstLane {
        dst: u8,
        src: VectorSource,
    },
    // PHOENIX_V70_CMP_MIXED: VOP3A compare with scalar/vector mixed sources
    // writing a mask pair to sdst (the guest cmp_e64 form the VGPR-only
    // VectorCompareVop3 path rejects). abs/neg are the packed per-source
    // modifier bits (bit0 = SRC0, bit1 = SRC1).
    NativeCmpVop3Mixed {
        op: VectorCompareVop3Op,
        sdst: u8,
        src0: VectorSource,
        src1: VectorSource,
        abs: u8,
        neg: u8,
    },
    VectorBinaryVop3 {
        op: VectorBinaryVop3Op,
        dst: u8,
        src0: u8,
        src1: u8,
    },
    /// VOP3 masked bit count (`V_MBCNT_LO/HI_U32_B32`, opcodes 869/870):
    /// `dst = src1 + popcount(src0 & ThreadMask-half)` for this lane
    /// (guide 12.12, printed page 184). Sources use the integer domain
    /// plus the EXEC halves; unused SRC2 and all modifiers are refused
    /// by the decoder. Shader lowering does not model this form yet.
    VectorMbcntVop3 {
        op: VectorMbcntOp,
        dst: u8,
        src0: VectorSource,
        src1: VectorSource,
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
    DataShareWrite {
        addr: u8,
        data0: u8,
        offset: u16,
    },
    /// Gather a word within the wave using a 16-bit swizzle control.
    DataShareSwizzle {
        dst: u8,
        data: u8,
        pattern: u16,
    },
    /// DS scatter or gather within the Wave32 wave, with a byte selector.
    DataSharePermute {
        dst: u8,
        addr: u8,
        data0: u8,
        offset: u16,
        scatter: bool,
    },
    /// DS dword write addressed by the lane ID and low 16 bits of M0.
    DataShareWriteAddTid {
        data0: u8,
        offset: u16,
    },
    /// DS dword read addressed by the lane ID and low 16 bits of M0.
    DataShareReadAddTid {
        dst: u8,
        offset: u16,
    },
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
    DataShareRead {
        dst: u8,
        addr: u8,
        offset: u16,
    },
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
    DataShareAtomicAdd {
        addr: u8,
        data0: u8,
        offset: u16,
    },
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
    BranchSccZero {
        target: usize,
    },
    BranchSccNonzero {
        target: usize,
    },
    /// SOPP jump when the Wave32 execution mask is empty.
    BranchExecZero {
        target: usize,
    },
    /// SOPP jump when the Wave32 execution mask is nonempty.
    BranchExecNonzero {
        target: usize,
    },
    /// SOPP jump when the Wave32 vector condition mask is empty.
    BranchVccZero {
        target: usize,
    },
    /// PHOENIX_V70_CMP_MIXED: `s_cbranch_vccnz` (SOPP opcode 7).
    BranchVccNonzero {
        target: usize,
    },
    /// SOPP unconditional jump to a stream byte offset.
    Branch {
        target: usize,
    },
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

include!("lib_parts/display_helpers.rs");
include!("lib_parts/instruction_mnemonic.rs");
include!("lib_parts/instruction_display.rs");
include!("lib_parts/trailing_types.rs");
// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17
