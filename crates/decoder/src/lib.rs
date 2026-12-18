//! Decoder for Xenora's bounded little-endian gfx1030 instruction stream.

use std::fmt;

pub use xenora_isa::{
    Architecture, BufferLoadWidth, BufferStoreWidth, CndmaskCondition, CompareRelation,
    DataShareArithmeticOp, DataShareBitwiseOp, DataShareD16ReadWidth, DataShareExchangeOp,
    DataShareMinMaxOp, DataShareOp, DataSharePairStride, DataShareReadWidth, DataShareWideWidth,
    DataShareWriteWidth, Dpp16Control, DppKind, DppSource, ExportTarget, ImageSampleOp,
    Instruction, InterpolationPhase, PackedSelect, ScalarAluOp, ScalarBitTestOp, ScalarCompareOp,
    ScalarImmediateCompareOp, ScalarImmediateOp, ScalarSource, ScalarUnaryOp, SoppControlOp,
    TypedBufferFormat, TypedBufferWidth, VectorAluOp, VectorAluVop3Op, VectorBinaryVop3Op,
    VectorCarryVop3Op, VectorCndmaskVop3Op, VectorCompareOp, VectorCompareVop3Op,
    VectorCompareVop3PairOp, VectorF16TernaryVop3Op, VectorF16Vop3Op, VectorFloatAluVop3Op,
    VectorIntegerTernaryVop3Op, VectorLdexpF16Vop3Op, VectorMbcntOp, VectorPackF16Vop3Op,
    VectorPackedOp, VectorSource, VectorSwapOp, VectorTernaryVop3Op, VectorUnaryOp,
    VectorUnaryVop3Op,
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
    Signedness, VectorBinary, VectorLowering, VectorMbcnt, VectorPacked, VectorTernary,
    VectorUnary, VectorVcc,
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

include!("lib_parts/entry.rs");
include!("lib_parts/dispatch.rs");

include!("lib_parts/scalar_image.rs");
include!("lib_parts/smem.rs");
include!("lib_parts/vop.rs");
include!("lib_parts/vop3.rs");
include!("lib_parts/phoenix_tail.rs");
include!("lib_parts/reference.rs");
include!("lib_parts/differential.rs");
