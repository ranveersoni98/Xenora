//! Typed vocabulary of the declarative semantic registry (`crates/isa/semantics/rdna2.toml`).
//!
//! The registry is data. `crates/isa/generate_semantics.py` validates it against
//! this closed vocabulary and the pinned AMD XML snapshot, then emits
//! `semantics_gen.rs`: the typed operation enums, their opcode dispatch and one
//! static [`FormSemantics`] row per form. Nothing here interprets metadata at run
//! time; the decoder and translator call the generated `const fn`s and `match`es.
//!
//! The reference interpreter (`crates/ref`) and the independent interpreter
//! (`tests/validation/independent_ref.rs`) must not use this module.

use crate::CompareRelation;
use crate::meta::EncodingFamily;

pub use crate::semantics_gen::{FORM_IDS, FORMS, GENERATED_SCHEMA};

/// Version of the registry schema this crate was generated against.
pub const SCHEMA: u32 = 1;

/// Reusable semantic primitive selected by a form. Closed: the generator rejects
/// any other name, and each primitive has one implementation in `primitive.rs`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    /// Integer addition.
    Add,
    /// Integer subtraction.
    Sub,
    /// Bitwise AND.
    And,
    /// Bitwise OR.
    Or,
    /// Bitwise exclusive OR.
    Xor,
    /// Bitwise AND with the complement of S1.
    AndNot,
    /// Bitwise OR with the complement of S1.
    OrNot,
    /// Bitwise AND with the complement of S0.
    AndNot0,
    /// Bitwise OR with the complement of S0.
    OrNot0,
    /// Complement of bitwise AND.
    Nand,
    /// Complement of bitwise OR.
    Nor,
    /// Complement of bitwise exclusive OR.
    Xnor,
    /// Shift S0 left by the masked count in S1, filling with zeros.
    ShiftLeft,
    /// Shift S0 right by the masked count in S1, filling with zeros.
    LogicalShiftRight,
    /// Shift S0 right by the masked count in S1, filling with its sign bit.
    ArithmeticShiftRight,
    /// Compare S0 with S1 under the form's relation, producing SCC or a lane mask.
    Compare,
    /// Bitwise complement of S0.
    Not,
    /// S0 with its bit order reversed.
    ReverseBits,
    /// Number of zero bits in S0.
    CountZeros,
    /// Number of one bits in S0.
    CountOnes,
    /// Index of the lowest zero bit of S0, or -1 when there is none.
    FindFirstZero,
    /// Index of the lowest one bit of S0, or -1 when there is none.
    FindFirstOne,
    /// Unsigned: count of zeros above the highest one bit; signed: count of bits
    /// above the highest bit that differs from the sign bit. -1 when none.
    FindLastBit,
    /// Sign-extend the low `source_bits` of S0 to 32 bits.
    SignExtend,
    /// Two's-complement absolute value; the most negative value maps to itself.
    Absolute,
    /// S0 when it is strictly less than S1, otherwise S1.
    Minimum,
    /// S0 when it is strictly greater than S1, otherwise S1.
    Maximum,
    /// Binary16 addition on the low halves of both sources.
    AddF16,
    /// Binary16 subtraction on the low halves of both sources.
    SubF16,
    /// Binary16 multiplication on the low halves of both sources.
    MulF16,
    /// Binary16 minimum on the low halves.
    MinF16,
    /// Binary16 maximum on the low halves.
    MaxF16,
    /// Binary16 fused multiply-add accumulating into the destination.
    FmacF16,
    /// Binary16 fused multiply-add with an explicit third source.
    FmaF16,
    /// Binary16 minimum of three values.
    Min3F16,
    /// Binary16 maximum of three values.
    Max3F16,
    /// Binary16 median of three values.
    Med3F16,
    /// Packed binary32 to binary16 conversion with round-toward-zero.
    CvtPkrtzF16F32,
    /// Bitwise pack of two binary16 low halves into one dword.
    PackB32F16,
    /// Binary16 multiply by a power of two taken from a signed 16-bit exponent.
    LdexpF16,
    /// Masked bit count of the low 32 lanes below this lane, plus S1
    /// (guide 12.12, printed page 184): `S1 + popcount(S0 & ((1 <<
    /// ThreadPosition) - 1)[31:0])`. EXEC is not an implicit operand; the
    /// mask in S0 is whatever the program supplies (often `exec_lo`).
    MaskedBitCountLo,
    /// Masked bit count of lanes 32-63 below this lane, plus S1
    /// (guide 12.12, printed page 184): in Wave32 the high half of the
    /// thread mask is zero, so this is a move from S1.
    MaskedBitCountHi,
    /// S0 when SCC is set, otherwise S1.
    Select,
    /// `((1 << S0[4:0]) - 1) << S1[4:0]`.
    BitfieldMask,
    /// Low 32 bits of the product.
    Multiply,
    /// Packed multiply-add of the two 16-bit lanes: `S0 * S1 + S2` per half,
    /// with the product and sum wrapping at 16 bits (guide 12.10, printed
    /// pages 162-163). CLAMP, which would saturate instead, is refused.
    MultiplyAdd,
    /// Packed two-lane integer dot product: two 16-bit lane products summed
    /// with the 32-bit accumulator S2 (guide 12.10, printed page 164).
    Dot2,
    /// Packed four-lane integer dot product: four 8-bit lane products summed
    /// with the 32-bit accumulator S2 (guide 12.10, printed page 165).
    Dot4,
    /// Packed eight-lane integer dot product: eight 4-bit lane products summed
    /// with the 32-bit accumulator S2 (guide 12.10, printed page 165).
    Dot8,
    /// Binary32 product with the DX9 legacy rule that zero times anything is zero.
    MultiplyLegacy,
    /// Median of three binary32 inputs under the guide's MED3 NaN branch.
    Median,
    /// High 32 bits of the 64-bit product.
    MultiplyHigh,
    /// The field of S0 at offset S1[4:0] with width S1[22:16]; sign-extended when signed.
    BitfieldExtract,
    /// Absolute value of the wrapped 32-bit difference S0 - S1.
    AbsoluteDifference,
    /// `(S0 << shift_amount) + S1`.
    ShiftLeftAdd,
    /// `(S0 << S1[4:0]) + S2`, modulo 2^32.
    ShiftLeftAdd3,
    /// `(S0 + S1) << S2[4:0]`, modulo 2^32.
    AddShiftLeft,
    /// `S0 + S1 + S2`, modulo 2^32.
    Add3,
    /// `(S0 << S1[4:0]) | S2`.
    ShiftLeftOr,
    /// `(S0 & S1) | S2`.
    AndOr,
    /// `S0 | S1 | S2`.
    Or3,
    /// Low 32 bits of `{S0, S1} >> S2[4:0]`, with S0 the high dword.
    AlignBit,
    /// Low 32 bits of `{S0, S1} >> (8 * S2[1:0])`, with S0 the high dword.
    AlignByte,
    /// `(S0 & S1) | (!S0 & S2)`.
    BitfieldInsert,
    /// Low 32 bits of the product of S0[23:0] and S1[23:0] (sign-extended when signed).
    Multiply24,
    /// Bits 63:32 of the product of S0[23:0] and S1[23:0] (sign-extended when signed).
    MultiplyHigh24,
    /// SOPK: SDST receives the sign-extended SIMM16.
    Move,
    /// SOPK: SDST receives the sign-extended SIMM16 when SCC is set.
    ConditionalMove,
    /// Terminate the program.
    EndProgram,
    /// Unconditional PC-relative branch.
    Branch,
    /// Branch when SCC is clear.
    BranchSccZero,
    /// Branch when VCC is zero.
    BranchVccZero,
    /// Branch when EXEC is zero.
    BranchExecZero,
    /// Branch when EXEC is nonzero.
    BranchExecNonzero,
    /// Complete an outstanding vector load.
    WaitLoad,
    /// Swap the two old per-lane VGPR values (guide 12.8).
    Swap,
    /// Binary32 integral part, rounding toward zero (guide 12.8).
    Truncate,
    /// Binary32 rounding up to an integral value (guide 12.8).
    Ceiling,
    /// Binary32 rounding to the nearest integral value, ties to even (guide 12.8).
    RoundNearestEven,
    /// Binary32 rounding down to an integral value (guide 12.8).
    Floor,
    /// MIMG `image_load`: typed texel read at the resource base level.
    ImageLoad,
    /// MIMG `image_load_mip`: typed texel read at an explicit integer mip level.
    ImageLoadMip,
    /// MIMG `image_store`: typed texel write at the resource base level.
    ImageStore,
    /// MIMG `image_store_mip`: typed texel write at an explicit integer mip level.
    ImageStoreMip,
    /// MIMG `image_get_resinfo`: integer width, height, depth and mip-count query.
    ImageGetResInfo,
    /// MIMG `image_sample_lz`: sample a 2D texture at level of detail zero.
    ImageSampleLz,
    /// MIMG `image_sample_l`: sample a 2D texture at an explicit level of
    /// detail read from the address tuple.
    ImageSampleL,
    /// MIMG `image_sample_b`: sample a 2D texture with an LOD bias read from
    /// the address tuple.
    ImageSampleB,
    /// MIMG `image_sample_d`: sample a 2D texture using explicit derivatives.
    ImageSampleD,
    /// MIMG `image_gather4`: gather one selected component from a 2x2 texel footprint.
    ImageGather4,
    /// DS single-address write.
    DataShareWrite,
    /// Store a dword at the LDS address derived from M0 and the lane ID.
    DataShareWriteAddTid,
    /// Gather or scatter dwords among lanes of the same Wave32 wave.
    DataSharePermute,
    /// Gather a dword from a lane selected by a swizzle control word.
    DataShareSwizzle,
    /// Load a dword from the LDS address derived from M0 and the lane ID.
    DataShareReadAddTid,
    /// DS indexed pair of separately addressed writes.
    DataShareWrite2,
    /// DS single-address read.
    DataShareRead,
    /// DS indexed pair of separately addressed reads.
    DataShareRead2,
    /// DS indexed wrapping unsigned dword add, optionally returning the old value.
    DataShareAtomicAdd,
    /// DS indexed dword bitwise read-modify-write, optionally returning the old word.
    DataShareAtomicBitwise,
    /// DS indexed signed or unsigned dword minimum, optionally returning the prior word.
    DataShareAtomicMin,
    /// DS indexed signed or unsigned dword maximum, optionally returning the prior word.
    DataShareAtomicMax,
    /// DS indexed wrapping unsigned dword subtraction.
    DataShareAtomicSub,
    /// DS indexed wrapping unsigned reverse subtraction.
    DataShareAtomicRsub,
    /// DS indexed bounded unsigned increment.
    DataShareAtomicInc,
    /// DS indexed bounded unsigned decrement.
    DataShareAtomicDec,
    /// DS masked clear followed by OR into a dword.
    DataShareAtomicMskor,
    /// DS dword compare and store.
    DataShareAtomicCmpst,
    /// DS dword exchange, returning the previous word.
    DataShareAtomicExchange,
    /// DS exchange at two independently addressed dwords with paired return.
    DataShareAtomicExchange2,
    /// Synchronize the waves of the synthetic threadgroup.
    Barrier,
    /// Signed or unsigned 32-bit integer to binary32 (guide 12.8).
    ConvertToF32,
    /// Unsigned byte 0 (bits 7:0) to binary32 (guide 12.8).
    ConvertByte0ToF32,
    /// Unsigned byte 1 (bits 15:8) to binary32 (guide 12.8).
    ConvertByte1ToF32,
    /// Unsigned byte 2 (bits 23:16) to binary32 (guide 12.8).
    ConvertByte2ToF32,
    /// Unsigned byte 3 (bits 31:24) to binary32 (guide 12.8).
    ConvertByte3ToF32,
    /// SOPC bit test: SCC = (S0[S1[4:0] or S1[5:0]] == 0).
    BitCmp0,
    /// SOPC bit test: SCC = (S0[S1[4:0] or S1[5:0]] == 1).
    BitCmp1,
    /// Binary16 in the low 16 bits to binary32 (guide 12.8).
    ConvertF16ToF32,
    /// Binary32 to binary16 with round-to-nearest-even and denormals allowed
    /// (guide 12.8 and 6.4).
    ConvertF32ToF16,
    /// Low 16 bits as an unsigned integer to binary16.
    ConvertU16ToF16,
    /// Low 16 bits as a signed integer to binary16.
    ConvertI16ToF16,
    /// Binary16 to unsigned 16-bit integer with truncation and saturation.
    ConvertF16ToU16,
    /// Binary16 to signed 16-bit integer with truncation and saturation.
    ConvertF16ToI16,
    /// Binary32 to unsigned 32-bit integer with truncation and saturation;
    /// NaN converts to zero (guide 12.8).
    ConvertF32ToU32,
    /// Binary32 to signed 32-bit integer with truncation and saturation;
    ConvertF32ToI32,
    /// Binary32 to signed 32-bit integer, nearest with ties toward +infinity.
    ConvertRpiF32ToI32,
    /// Binary32 to signed 32-bit integer after rounding toward -infinity.
    ConvertFlrF32ToI32,
    /// Signed low nibble of S0 to binary32 through the guide's exact table.
    ConvertI4ToF32,
    /// Binary16 rounding toward zero to an integral value (guide 12.8).
    TruncateF16,
    /// Binary16 rounding toward -infinity to an integral value.
    FloorF16,
    /// Binary16 rounding toward +infinity to an integral value.
    CeilingF16,
    /// Binary16 rounding to nearest, ties to even, to an integral value.
    RoundNearestEvenF16,
    /// Two packed signed 16-bit lanes saturated to 8 bits and packed into the
    /// low 16 bits (guide 12.8, printed page 149).
    SatPackU8I16,
    /// Binary16 fractional part, `S0 + -floor(S0)` (DX rule).
    FractF16,
    /// Binary16 binary significant in (-1,-0.5] union [0.5,1).
    FrexpMantF16,
    /// Binary16 free exponent as a two's-complement 16-bit integer.
    FrexpExpI16F16,
    /// Binary32 fractional part, `S0 + -floor(S0)` (DX rule).
    FractF32,
    /// Binary32 binary significant in (-1,-0.5] union [0.5,1).
    FrexpMantF32,
    /// Binary32 free exponent as a two's-complement 32-bit integer.
    FrexpExpI32F32,
}

/// Per-lane operation with one input and one result: integer and bit forms,
/// binary32 rounding to an integral value and integer to binary32 conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorUnary {
    /// Bitwise complement.
    Not,
    /// Reverse bit order.
    ReverseBits,
    /// Count leading zeros, or return all ones for zero.
    FindHighUnsigned,
    /// Count trailing zeros, or return all ones for zero.
    FindLow,
    /// Count leading sign bits, or return all ones if every bit matches.
    FindHighSigned,
    /// Binary32 rounding toward zero.
    TruncateF32,
    /// Binary32 rounding toward +infinity.
    CeilingF32,
    /// Binary32 rounding to nearest, ties to even.
    RoundNearestEvenF32,
    /// Binary32 rounding toward -infinity.
    FloorF32,
    /// Signed 32-bit integer to binary32, rounding to nearest even.
    ConvertI32ToF32,
    /// Unsigned 32-bit integer to binary32, rounding to nearest even.
    ConvertU32ToF32,
    /// Unsigned byte 0 to binary32 (exact).
    ConvertUbyte0ToF32,
    /// Unsigned byte 1 to binary32 (exact).
    ConvertUbyte1ToF32,
    /// Unsigned byte 2 to binary32 (exact).
    ConvertUbyte2ToF32,
    /// Unsigned byte 3 to binary32 (exact).
    ConvertUbyte3ToF32,
    /// Convert a binary16 value in the low 16 bits of S0 to binary32 bits.
    ConvertF16ToF32,
    /// Convert binary32 bits to binary16 bits with round-to-nearest-even and
    /// denormals allowed.
    ConvertF32ToF16,
    /// Convert the low 16 bits of S0 as an unsigned integer to binary16 bits.
    ConvertU16ToF16,
    /// Convert the low 16 bits of S0 as a signed integer to binary16 bits.
    ConvertI16ToF16,
    /// Convert binary16 bits to an unsigned 16-bit integer with truncation and
    /// saturation, zero-extended into the dword.
    ConvertF16ToU16,
    /// Convert binary16 bits to a signed 16-bit integer with truncation and
    /// saturation, zero-extended into the dword.
    ConvertF16ToI16,
    /// Convert binary32 bits to a 32-bit unsigned integer with truncation and
    /// saturation and the guide's NaN-to-zero rule.
    ConvertF32ToU32,
    /// Convert binary32 bits to a 32-bit signed integer with truncation and
    /// saturation and the guide's NaN-to-zero rule.
    ConvertF32ToI32,
    /// Convert binary32 bits to i32, nearest with ties toward +infinity.
    ConvertRpiF32ToI32,
    /// Convert binary32 bits to i32 after rounding toward -infinity.
    ConvertFlrF32ToI32,
    /// Convert the signed low nibble of S0 to binary32 through the exact
    /// offset table.
    ConvertI4ToF32,
    /// Round binary16 bits toward zero to an integral binary16 value.
    TruncateF16,
    /// Round binary16 bits toward -infinity to an integral binary16 value.
    FloorF16,
    /// Round binary16 bits toward +infinity to an integral binary16 value.
    CeilingF16,
    /// Round binary16 bits to nearest even to an integral binary16 value.
    RoundNearestEvenF16,
    /// Saturate two packed signed 16-bit lanes to 8 bits and pack them.
    SatPackU8I16,
    /// Binary16 fractional part as the exact residual rounded once.
    FractF16,
    /// Binary16 binary significant normalized into [0.5, 1).
    FrexpMantF16,
    /// Binary16 free exponent as a two's-complement 16-bit integer.
    FrexpExpI16F16,
    /// Binary32 fractional part, `S0 + -floor(S0)` (DX rule).
    FractF32,
    /// Binary32 binary significant in (-1,-0.5] union [0.5,1).
    FrexpMantF32,
    /// Binary32 free exponent as a two's-complement 32-bit integer.
    FrexpExpI32F32,
}

/// The per-lane integer operation a vector form lowers to. One reusable MSL
/// template exists per variant; a form selects it through its declared
/// operation and signedness, never through its opcode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorBinary {
    /// Wrapping `a + b`.
    Add,
    /// Wrapping `a - b`.
    Sub,
    /// `!(a ^ b)`.
    Xnor,
    /// Two's-complement minimum.
    MinSigned,
    /// Unsigned minimum.
    MinUnsigned,
    /// Two's-complement maximum.
    MaxSigned,
    /// Unsigned maximum.
    MaxUnsigned,
    /// Low 32 bits of `sext(a[23:0]) * sext(b[23:0])`.
    Mul24Signed,
    /// Low 32 bits of `a[23:0] * b[23:0]`.
    Mul24Unsigned,
    /// Bits 63:32 of `sext(a[23:0]) * sext(b[23:0])`.
    MulHi24Signed,
    /// Bits 63:32 of `a[23:0] * b[23:0]`.
    MulHi24Unsigned,
    /// Low 32 bits of `a * b`.
    MulUnsigned,
    /// Bits 63:32 of unsigned `u64(a) * u64(b)`.
    MulHiUnsigned,
    /// Bits 63:32 of signed `i64(a as i32) * i64(b as i32)`.
    MulHiSigned,
    /// `a & b`.
    And,
    /// `a | b`.
    Or,
    /// `a ^ b`.
    Xor,
    /// `a << (b & 31)`.
    ShiftLeft,
    /// Logical `a >> (b & 31)`.
    ShiftRight,
    /// Arithmetic (sign-filling) `a >> (b & 31)`.
    ArithmeticShiftRight,
    /// Binary32 `a + b`, round to nearest even (guide 12.7).
    AddF32,
    /// Binary32 `a - b`, round to nearest even (guide 12.7).
    SubF32,
    /// Binary32 `a * b`, round to nearest even (guide 12.7).
    MulF32,
    /// Binary32 `a * b` with the DX9 legacy rule: zero times anything is zero.
    MulLegacyF32,
    /// Binary32 minimum by the guide 12.7 V_MIN_F32 rule: a quiet NaN gives
    /// the other operand and a signed-zero pair gives -0.
    MinF32,
    /// Binary32 maximum by the guide 12.7 V_MAX_F32 rule: a quiet NaN gives
    /// the other operand and a signed-zero pair gives +0.
    MaxF32,
    /// Binary16 `a + b` on the low halves (guide 12.7, printed page 135).
    AddF16,
    /// Binary16 `a - b` on the low halves.
    SubF16,
    /// Binary16 `a * b` on the low halves.
    MulF16,
    /// Binary16 minimum by the guide's signed-zero rules.
    MinF16,
    /// Binary16 maximum by the guide's signed-zero rules.
    MaxF16,
    /// Binary16 fused multiply-add: the old destination is the addend.
    FmacF16,
    /// Packed binary16 conversion of two binary32 values with
    /// round-toward-zero (guide 12.7, printed page 135).
    CvtPkrtzF16F32,
    /// Bitwise pack of two binary16 low halves into one dword.
    PackB32F16,
    /// Binary16 multiply by a power of two taken from a signed 16-bit exponent.
    LdexpF16,
}

impl VectorBinary {
    /// The binary32 operations, which read float operands.
    pub fn is_float(self) -> bool {
        matches!(
            self,
            Self::AddF32
                | Self::SubF32
                | Self::MulF32
                | Self::MulLegacyF32
                | Self::MinF32
                | Self::MaxF32
        )
    }

    /// The binary16 arithmetic operations, which read the low half of each
    /// source and write the low half of the destination.
    pub fn is_f16(self) -> bool {
        matches!(
            self,
            Self::AddF16
                | Self::SubF16
                | Self::MulF16
                | Self::MinF16
                | Self::MaxF16
                | Self::FmacF16
                | Self::LdexpF16
        )
    }

    /// Whether the operation reads the old destination as its addend.
    pub fn is_accumulator(self) -> bool {
        self == Self::FmacF16
    }

    /// Whether the operation is the packed binary32-to-binary16 RTZ
    /// conversion, which consumes two binary32 bit patterns.
    pub fn is_pkrtz(self) -> bool {
        self == Self::CvtPkrtzF16F32
    }

    /// Whether the operation packs two binary16 low halves bitwise.
    pub fn is_pack_f16(self) -> bool {
        self == Self::PackB32F16
    }

    /// Whether the operation scales a binary16 value by a power of two.
    pub fn is_ldexp_f16(self) -> bool {
        self == Self::LdexpF16
    }
}

/// Per-lane operation with three inputs and one result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorTernary {
    /// Binary32 median under the guide 12.12 V_MED3_F32 pseudocode.
    Med3F32,
    /// Unsigned bit-field extract without sign extension.
    BfeU32,
    /// Signed bit-field extract with sign extension from the selected width.
    BfeI32,
    /// Bit-field insert: `(S0 & S1) | (!S0 & S2)`.
    BfiB32,
    /// `(S0 << S1[4:0]) + S2`, modulo 2^32.
    LshlAddU32,
    /// `(S0 + S1) << S2[4:0]`, modulo 2^32.
    AddLshlU32,
    /// `S0 + S1 + S2`, modulo 2^32.
    Add3U32,
    /// `(S0 << S1[4:0]) | S2`.
    LshlOrB32,
    /// `(S0 & S1) | S2`.
    AndOrB32,
    /// `S0 | S1 | S2`.
    Or3B32,
    /// Low 32 bits of `{S0, S1}` shifted right logically by `S2[4:0]`; S0 is high.
    AlignBitB32,
    /// Low 32 bits of `{S0, S1}` shifted right logically by `8 * S2[4:0]`; S0 is high.
    AlignByteB32,
    /// Signed minimum of the three inputs.
    Min3I32,
    /// Unsigned minimum of the three inputs.
    Min3U32,
    /// Signed maximum of the three inputs.
    Max3I32,
    /// Unsigned maximum of the three inputs.
    Max3U32,
    /// Signed median of the three inputs.
    Med3I32,
    /// Unsigned median of the three inputs.
    Med3U32,
    /// Binary16 fused multiply-add: `a * b + c` on the low halves.
    FmaF16,
    /// Binary16 minimum of three low halves.
    Min3F16,
    /// Binary16 maximum of three low halves.
    Max3F16,
    /// Binary16 median of three low halves.
    Med3F16,
}

/// Cross-lane masked bit count selected by the VOP3 `V_MBCNT_*_U32_B32`
/// registry forms (guide 12.12, printed page 184). The result is not a
/// per-lane function of the two sources alone: it also reads the lane's
/// `ThreadPosition`, so it has no `VectorTernary` lowering. The destination
/// write is EXEC-gated like every VALU result (guide 6.2.2, printed
/// page 43); EXEC itself is not read unless a program supplies it as
/// SRC0 (for example SRC0 = `exec_lo`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorMbcnt {
    /// Low half: `S1 + popcount(S0 & ThreadMask[31:0])` with
    /// `ThreadMask = (1 << ThreadPosition) - 1`.
    MbcntLo,
    /// High half: `S1 + popcount(S0 & ThreadMask[63:32])`; a move from
    /// S1 in Wave32, where lanes 32-63 do not exist.
    MbcntHi,
}

/// Per-lane packed 16-bit operation selected by the VOP3P registry forms.
///
/// Guide 12.10, printed pages 162-164: each variant operates on both 16-bit
/// halves of the dword. The integer results wrap at 16 bits; CLAMP, which
/// would saturate, is outside the first batch. The operand order matches the
/// encoding fields: for the three shift variants S0 carries the per-half
/// count (`S0.u[3:0]` for the low half, `S0.u[19:16]` for the high half) and
/// S1 the shifted value, because the guide pseudocode is `D = S1 op S0`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorPacked {
    /// Unsigned 16-bit addition of each half.
    AddU16,
    /// Signed 16-bit addition of each half, wrapping at 16 bits.
    AddI16,
    /// Unsigned 16-bit subtraction of each half.
    SubU16,
    /// Signed 16-bit subtraction of each half, wrapping at 16 bits.
    SubI16,
    /// Low 16 bits of each half's unsigned product.
    MultiplyLowU16,
    /// Signed 16-bit multiply-add of each half, wrapping at 16 bits.
    MultiplyAddI16,
    /// Unsigned 16-bit multiply-add of each half, wrapping at 16 bits.
    MultiplyAddU16,
    /// Unsigned 16-bit minimum of each half.
    MinU16,
    /// Signed 16-bit minimum of each half.
    MinI16,
    /// Unsigned 16-bit maximum of each half.
    MaxU16,
    /// Signed 16-bit maximum of each half.
    MaxI16,
    /// Each half of S1 shifted left by the matching count in S0, filling with zeros.
    ShiftLeftB16,
    /// Each half of S1 shifted right by the matching count in S0, filling with zeros.
    ShiftRightB16,
    /// Each half of S1 shifted right arithmetically by the matching count in S0.
    ArithmeticShiftRightI16,
    /// Signed two-lane dot product: `S0.i16[0]*S1.i16[0] + S0.i16[1]*S1.i16[1] + S2.i32`.
    Dot2I16,
    /// Unsigned two-lane dot product.
    Dot2U16,
    /// Signed four-lane dot product of 8-bit lanes plus the 32-bit accumulator.
    Dot4I8,
    /// Unsigned four-lane dot product of 8-bit lanes plus the 32-bit accumulator.
    Dot4U8,
    /// Signed eight-lane dot product of 4-bit lanes plus the 32-bit accumulator.
    Dot8I4,
    /// Unsigned eight-lane dot product of 4-bit lanes plus the 32-bit accumulator.
    Dot8U4,
    /// Packed binary16 addition of each half.
    AddF16,
    /// Packed binary16 multiplication of each half.
    MulF16,
    /// Packed binary16 minimum of each half (the guide's MIN rule).
    MinF16,
    /// Packed binary16 maximum of each half (the guide's MAX rule).
    MaxF16,
    /// Packed binary16 fused multiply-add of each half.
    FmaF16,
}

impl VectorPacked {
    /// Whether the operation reads a third source (`V_PK_MAD_*`).
    pub const fn is_multiply_add(self) -> bool {
        matches!(self, Self::MultiplyAddI16 | Self::MultiplyAddU16)
    }

    /// Whether the operation is one of the packed binary16 forms
    /// (`V_PK_*_F16`), whose sources and results are half-precision lanes.
    pub const fn is_f16(self) -> bool {
        matches!(
            self,
            Self::AddF16 | Self::MulF16 | Self::MinF16 | Self::MaxF16 | Self::FmaF16
        )
    }

    /// Whether the operation is the packed binary16 fused multiply-add, which
    /// reads three sources.
    pub const fn is_f16_fma(self) -> bool {
        matches!(self, Self::FmaF16)
    }

    /// Whether the form accepts the VOP3P CLAMP field: the integer add,
    /// subtract and multiply-add forms, whose 16-bit lane result saturates to
    /// the signed or unsigned range (guide 6.5, printed page 48), and the
    /// binary16 forms, whose result is clamped to [0.0, 1.0] on the same page.
    pub const fn supports_clamp(self) -> bool {
        matches!(
            self,
            Self::AddI16
                | Self::AddU16
                | Self::SubI16
                | Self::SubU16
                | Self::MultiplyAddI16
                | Self::MultiplyAddU16
                | Self::AddF16
                | Self::MulF16
                | Self::MinF16
                | Self::MaxF16
                | Self::FmaF16
        )
    }

    /// Whether the operation is an integer dot product (`V_DOT*`), which also
    /// reads three sources but writes one 32-bit result instead of per-half
    /// results.
    pub const fn is_dot(self) -> bool {
        matches!(
            self,
            Self::Dot2I16
                | Self::Dot2U16
                | Self::Dot4I8
                | Self::Dot4U8
                | Self::Dot8I4
                | Self::Dot8U4
        )
    }
}

/// How the operands are interpreted. `Bitwise` exactly when the operation is logical.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signedness {
    /// Unsigned integers.
    Unsigned,
    /// Two's-complement integers.
    Signed,
    /// Untyped bits.
    Bitwise,
    /// IEEE 754 binary32 values.
    Float,
}

/// Per-lane VOP2 operation selected by the semantic registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorLowering {
    /// Two explicit operands, with no implicit lane input.
    Binary(VectorBinary),
    /// Two explicit operands and the lane's VCC bit.
    Vcc(VectorVcc),
}

/// VOP2 primitives with an implicit per-lane VCC input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorVcc {
    /// Choose S1 when the VCC bit is set, otherwise S0.
    Select,
    /// Unsigned addition with carry-in and carry-out.
    AddCarry,
    /// Unsigned subtraction with borrow-in and borrow-out.
    SubtractBorrow,
}

/// Implicit condition or carry input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CarryIn {
    /// No implicit condition or carry input.
    None,
    /// SCC as carry-in (add), borrow-in (sub) or the select condition (select).
    Scc,
    /// Per-lane Wave32 VCC_LO bit.
    Vcc,
}

/// What a form writes to SCC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SccEffect {
    /// SCC is not written.
    Unchanged,
    /// Unsigned carry-out of the top bit.
    CarryOut,
    /// Unsigned borrow (subtrahend plus borrow-in exceeds the minuend).
    Borrow,
    /// Two's-complement overflow of the exact result.
    SignedOverflow,
    /// The result is not zero.
    Nonzero,
    /// The compare's relation holds for S0 and S1.
    Relation,
    /// The result is S0 by the strict comparison (min, max): equal operands give 0.
    SelectedSrc0,
}

/// Where a form writes its lane mask, if any.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaskEffect {
    /// Not written.
    Unchanged,
    /// Wave32 VOPC result (VCC only): `VCC_LO` bit n is EXEC[n] & (lane n
    /// exists) & test(lane n), fully written; `VCC_HI` has no known value after
    /// it (docs/shaders/vector-compare.md section 3).
    LaneMask,
    /// Wave32 VOP3A compare mask written to SDST, which may be `vcc_lo`.
    SdstLaneMask,
    /// The form combines its source with EXEC_LO, writes the result to EXEC_LO
    /// and leaves the previous EXEC_LO in the destination. Guide 12.3, printed
    /// pages 120-122.
    ExecSave,
    /// The form combines its source with EXEC_LO and writes the result to both
    /// EXEC_LO and the destination. Guide 12.3, printed page 122.
    ExecWrite,
}

/// Wave-size restriction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wave {
    /// Behaviour does not depend on the wave size.
    Any,
    /// Only Wave32 behaviour is declared; Wave64 stays unsupported.
    Wave32,
}

/// Shared operand rule. The decoder implements each rule once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperandRule {
    /// SOP2: SDST is s0-s105; SSRC0/SSRC1 are s0-s105, inline integers -16..64
    /// or one literal word. Everything else is rejected as unsupported.
    Sop2Sgpr,
    /// SOPC: no destination; SSRC0/SSRC1 as for SOP2 sources (s0-s105, inline
    /// integers -16..64 or one literal word). Everything else is rejected.
    SopcScalar,
    /// SOPC 32-bit bit test: no destination; SSRC0 and SSRC1 are normal SGPRs
    /// (s0-s105), with no inline constants, special registers or literals.
    SopcSgpr,
    /// SOPC 64-bit bit test: no destination; SSRC0 is an aligned even normal
    /// SGPR pair (s[0:1]..s[104:105]) and SSRC1 is a normal SGPR (s0-s105).
    SopcSgprPairBit,
    /// SOPC 64-bit integer compare: no destination; SSRC0 and SSRC1 are aligned
    /// even normal SGPR pairs (s[0:1]..s[104:105]).
    SopcSgprPair,
    /// SOP1 unary: SDST is s0-s105; SSRC0 is s0-s105, an inline integer -16..64 or
    /// a literal word. Everything else is rejected as unsupported.
    Sop1Sgpr,
    /// SOP1 move: the same sources as Sop1Sgpr, with VCC and EXEC halves
    /// also allowed as explicit destinations.
    Sop1Move,
    /// SOP1 EXEC-writing: the same sources and destination as Sop1Sgpr, with the
    /// form also writing EXEC_LO and SCC.
    Sop1SaveExec,
    /// SOPK integer: SDST is s0-s105 and, except for compares, written (never s0-s7,
    /// which hold resource descriptors); SIMM16 is the 16-bit immediate. The word
    /// never takes a literal. Everything else is rejected as unsupported.
    SopkSgpr,
    /// SOPK integer compare: SDST (s0-s105) is the left operand, SIMM16 the right
    /// (sign-extended for `_i32`, zero-extended for `_u32`); only SCC is written.
    SopkCompare,
    /// SOPP termination with zero in the reserved immediate field.
    SoppEnd,
    /// SOPP branch with a signed dword displacement from the next instruction.
    SoppBranch,
    /// SOPP wait with exactly vmcnt(0) and the other counters disabled.
    SoppWait,
    /// VOPC vector compare: the destination is `vcc_lo` (Wave32); SRC0 is a VGPR,
    /// s0-s105, `vcc_lo`, an inline integer -16..64 or a literal word; VSRC1 is a
    /// VGPR. Everything else is rejected as unsupported.
    VopcVcc,
    /// Wave32 VOPC with a VGPR pair, even normal SGPR pair or inline integer
    /// as SRC0 and a VGPR pair as VSRC1. The destination is `vcc_lo`.
    VopcVccPair,
    /// VOPC with low-half operands and no literal selector.
    VopcVccHalf,
    /// VOPC binary32 compare (#786): as `VopcVcc` without integer inline
    /// constants; NaN sources are accepted.
    VopcVccF32,
    /// VOP3 encoding of a VOP2 vector form: VDST is v0-v255, SRC0 and SRC1 are
    /// VGPRs, no input or output modifiers, SRC2 unused. Everything else is
    /// rejected as unsupported.
    /// VOP3A unary vector form: VDST is v0-v255, SRC0 is a VGPR, unused
    /// SRC1/SRC2 encode inline zero, and all modifiers are clear.
    Vop3UnaryVgpr,
    /// VOP3A native three-input integer form: VDST and SRC0/SRC1/SRC2 are
    /// VGPRs and every modifier field is clear.
    Vop3Int3Vgpr,
    Vop3Vgpr2,
    /// VOP3 standalone integer binary: VGPR VDST, two VGPRs, unused SRC2
    /// inline zero, all modifiers clear.
    Vop3Int2Vgpr,
    /// VOP3 masked bit count (`V_MBCNT_LO/HI_U32_B32`, opcodes 869/870):
    /// VGPR VDST; SRC0 and SRC1 are VGPRs, normal SGPRs (s0-s105),
    /// `vcc_lo`, `exec_lo`/`exec_hi`, inline integers -16..64 or one
    /// literal word; unused SRC2 selects zero or inline zero and every
    /// modifier field is clear. EXEC is an explicit source only when a
    /// program selects it, never an implicit operand of the count.
    Vop3Mbcnt,
    /// VOP3A compare: VDST encodes s0-s105 or `vcc_lo`; SRC0 and SRC1 are
    /// VGPRs, SRC2 is unused and all modifiers are clear.
    Vop3CmpVgpr2,
    /// VOP3A 64-bit compare: VDST encodes s0-s105 or `vcc_lo`; SRC0 and SRC1
    /// are VGPR pairs with neither base v255, SRC2 is unused and all modifiers
    /// are clear.
    Vop3CmpPair,
    /// VOP3A conditional select: VDST and numeric SRC0/SRC1 are VGPRs, SRC2 is
    /// exactly `vcc_lo`, and all modifiers are clear.
    Vop3CndmaskVgpr,
    /// VOP3_SDST carry arithmetic: VDST and numeric SRC0/SRC1 are VGPRs,
    /// SRC2 and the scalar carry-out destination are exactly `vcc_lo`, and all
    /// modifiers are clear.
    Vop3SdstCarryVcc,
    /// VOP2 vector: VDST is v0-v255; SRC0 is a VGPR, s0-s105, `vcc_lo`, an inline
    /// integer -16..64 or a literal word; VSRC1 is a VGPR. Everything else is
    /// rejected as unsupported.
    Vop2Vgpr,
    /// VOP2 general SRC0 and VGPR VSRC1 with an implicit VCC_LO input.
    Vop2Vcc,
    /// VOP2 vector, VGPR sources only: VDST is v0-v255; SRC0 and VSRC1 are VGPRs.
    /// Everything else (SGPR, inline, literal SRC0) is rejected as unsupported.
    Vop2Vgpr2,
    /// VOP1 unary: VGPR VDST and the same SRC0 domain as VOP2.
    Vop1Vgpr,
    /// VOP1 binary32 rounding: as `Vop1Vgpr` without integer inline constants.
    Vop1F32,
    /// VOP2 binary32 arithmetic: as `Vop2Vgpr` without integer inline constants.
    Vop2F32,
    /// VOP2 DX9 legacy binary32 multiply: as `Vop2F32`, except NaN sources are
    /// part of the accepted operand domain because zero wins over NaN.
    Vop2F32Legacy,
    /// VOP3 DX9 legacy binary32 multiply: two narrowed float sources with
    /// per-source ABS/NEG; OP_SEL, CLAMP, OMOD and SRC2 are refused.
    Vop3F32Legacy,
    /// VOP3 binary32 three-input form: three narrowed float sources with
    /// per-source ABS/NEG; OP_SEL, CLAMP and OMOD are refused.
    Vop3F32Ternary,
    /// VOP3P packed 16-bit form with two sources: VDST is a VGPR, SRC0 and
    /// SRC1 are VGPRs, SRC2 selects inline integer zero, OP_SEL and OP_SEL_HI
    /// keep the default element-wise pairing and CLAMP/NEG/OP_SEL_HI2 are at
    /// their defaults. Everything else is rejected as unsupported.
    Vop3pVgpr2,
    /// VOP3P packed 16-bit multiply-add: as `Vop3pVgpr2`, with SRC2 a third
    /// VGPR source; the default OP_SEL_HI2 selects its high half for the high
    /// result half.
    Vop3pVgpr3,
    /// VOP1 binary16-to-binary32 conversion: VGPR VDST and the narrowed float
    /// source domain (VGPR, normal SGPR, `vcc_lo` or one literal).
    Vop1HalfToF32,
    /// VOP1 binary32-to-binary16 conversion: the 16-bit result is written to
    /// the low half of VGPR VDST and zero-extended; SRC0 uses the narrowed
    /// float source domain.
    Vop1HalfFromF32,
    /// VOP1 integer-to-binary16 conversion: the 16-bit result is written to
    /// the low half of VGPR VDST and zero-extended; SRC0 uses the normal
    /// integer source domain.
    Vop1HalfFromInt,
    /// VOP1 binary16-to-integer conversion: the 16-bit result is written to
    /// binary16 source domain.
    Vop1HalfToInt,
    /// VOP1 binary16 rounding to an integral value: the 16-bit result is
    /// written to the low half of VGPR VDST and zero-extended; SRC0 uses the
    /// narrowed binary16 source domain.
    Vop1HalfRound,
    /// VOP1 packed saturation: a 32-bit packed source and a 16-bit result
    /// zero-extended into VGPR VDST; SRC0 uses the normal integer domain.
    Vop1PackedSat,
    /// VOP2 binary16 arithmetic: a VGPR destination with the narrowed source
    /// domain (VGPR, normal SGPR, `vcc_lo` or one literal) and a VGPR VSRC1.
    Vop2F16,
    /// VOP3 binary16 arithmetic: a VGPR destination and the narrowed source
    /// domain, with no input or output modifiers.
    Vop3F16,
    /// VOP3 three-source binary16 fused multiply-add with the same narrowed
    /// source domain and default modifiers.
    Vop3F16Ternary,
    /// VOP3 bitwise pack of two binary16 sources into one dword.
    Vop3PackF16,
    /// VOP3 binary16 multiply by a power-of-two exponent.
    Vop3F16Ldexp,
    /// VOP1 swap: VDST and SRC0 each read and write a VGPR.
    Vop1Swap,
    /// DS single-address write or no-return atomic: ADDR and DATA0 are byte-wise
    /// VGPR fields of the second word; VDST is not an operand.
    DsWrite,
    /// DS DATA0 source and implicit M0 address input.
    DsWriteAddTid,
    /// DS VDST, ADDR and DATA0, with no external memory access.
    DsPermute,
    /// DS VDST and ADDR payload, with an immediate selecting the source lane.
    DsSwizzle,
    /// DS VDST output and implicit M0 address input.
    DsReadAddTid,
    /// DS two-address write: ADDR, DATA0 and DATA1 are byte-wise VGPR fields.
    DsWrite2,
    /// DS pair of qword writes using two consecutive-register sources.
    DsWrite2B64,
    /// DS single-address read: ADDR is a VGPR input and VDST a written VGPR.
    DsRead,
    /// DS single-address read of 64 bits.
    DsReadB64,
    /// DS single-address read of 96 bits.
    DsReadB96,
    /// DS single-address read of 128 bits.
    DsReadB128,
    /// DS single-address write of 64 bits.
    DsWriteB64,
    /// DS single-address write of 96 bits.
    DsWriteB96,
    /// DS single-address write of 128 bits.
    DsWriteB128,
    /// DS two-address read: ADDR is a VGPR input and VDST the first of two written VGPRs.
    DsRead2,
    /// DS pair of qword reads into four consecutive VGPRs.
    DsRead2B64,
    /// DS atomic with return: ADDR and DATA0 are VGPR inputs and VDST is written.
    DsAtomicReturn,
    /// LDS address, two data words and one returning VGPR.
    DsAtomicDualReturn,
    /// LDS address, two data words and two consecutive returning VGPRs.
    DsAtomicPairReturn,
    /// MIMG 2D sample (IMAGE_SAMPLE_LZ and IMAGE_SAMPLE_L): VDATA is the first
    /// destination VGPR, VADDR the first address VGPR, SRSRC the base of an
    /// eight-aligned SGPR resource descriptor and SSAMP the base of a
    /// four-aligned SGPR sampler descriptor. Non-NSA, DIM 2D, R128 clear,
    /// DMASK 1-15; everything else is rejected as unsupported.
    Mimg2D,
}

/// Evidence a form needs before it counts as verified.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Evidence {
    /// `crates/ref` lockstep reference.
    Reference,
    /// `tests/validation/independent_ref.rs`.
    Independent,
    /// Native Metal known-answer runs.
    Metal,
    /// LLVM assembler/disassembler encoding agreement.
    LlvmEncoding,
}

/// Public document a [`SpecRef`] points at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Document {
    /// AMD RDNA 2 ISA reference guide (PDF).
    Guide,
    /// Pinned AMD machine-readable XML.
    Xml,
}

/// One public specification reference.
pub struct SpecRef {
    /// Source document.
    pub document: Document,
    /// Section number, for example `"12.1"`.
    pub section: &'static str,
    /// Page in the document, or 0 when the page has not been recorded.
    pub page: u16,
}

/// One validated registry row, emitted as a static table by the generator.
pub struct FormSemantics {
    /// XML instruction name, the stable form identity.
    pub name: &'static str,
    /// Encoding family (matches [`crate::meta::FORMS`]).
    pub family: EncodingFamily,
    /// Opcode within the family.
    pub opcode: u16,
    /// Primitive.
    pub operation: Operation,
    /// Operand interpretation.
    pub signedness: Signedness,
    /// SCC input.
    pub carry_in: CarryIn,
    /// Operand and result width in bits.
    pub width: u8,
    /// Low bits of S1 used as the shift count by shift operations; 0 otherwise.
    pub shift_count_bits: u8,
    /// Fixed left shift of S0 for shift-and-add operations (1 to 4); 0 otherwise.
    pub shift_amount: u8,
    /// Whether the operation reads its sources in reverse order (`D = op(S1, S0)`).
    pub swap_sources: bool,
    /// Low bits of S0 that the operation reads: `width`, or 8 or 16 for sign extension.
    pub source_bits: u8,
    /// The relation tested by compares (S0 on the left); `None` otherwise.
    pub relation: Option<CompareRelation>,
    /// SCC write.
    pub scc: SccEffect,
    /// Implicit VCC write or explicit scalar destination for a compare mask.
    pub vcc: MaskEffect,
    /// EXEC write.
    pub exec: MaskEffect,
    /// Wave-size restriction.
    pub wave: Wave,
    /// Operand rule.
    pub operands: OperandRule,
    /// Public references.
    pub spec: &'static [SpecRef],
    /// Required evidence.
    pub verify: &'static [Evidence],
}
