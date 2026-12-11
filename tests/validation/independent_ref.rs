// SPDX-License-Identifier: GPL-3.0-or-later

//! A second, structurally independent interpreter for the demo instruction
//! subset, used only by the semantic-review tests.
//!
//! This module deliberately imports neither `xenora-decoder`, `xenora-isa` nor
//! `xenora-ref`. It re-decodes the gfx1030 encodings from the AMD RDNA 2 ISA
//! field layout and executes them with an explicit program-counter machine, so
//! a defect in the production decoder or reference cannot cancel out here.
//!
//! Scope matches the demo fixtures: scalar move, eleven SOP1 unary forms
//! (NOT, BREV, BCNT0/1, FF0/1, FLBIT, FLBIT_I32, SEXT_I8/I16, ABS), the
//! twelve SOP1 SAVEEXEC and WREXEC forms (AND, OR, XOR, ANDN2, ORN2, NAND,
//! NOR, XNOR, ANDN1, ORN1, ANDN1_WREXEC and ANDN2_WREXEC), the twelve SOPC 32-bit integer
//! compares, branch, SOP2 unsigned
//! and signed add and subtract, add-with-carry, subtract-with-borrow, AND, OR
//! and XOR, the stage C forms ANDN2, ORN2, NAND, NOR, XNOR, LSHL, LSHR and
//! ASHR (32-bit), the 32-bit integer forms MIN/MAX (I32, U32), CSELECT, BFM,
//! MUL_I32, BFE (U32, I32), ABSDIFF, LSHL1-4_ADD and MUL_HI (U32, I32), VOP1 move
//! (including from an SGPR), the VOP1 integer forms NOT, BFREV, FFBH_U32,
//! FFBL_B32 and FFBH_I32 (any SRC0 a VOPC compare takes; bit scans as the
//! guide's loops over bits from integer division), the binary32 rounding
//! forms TRUNC, CEIL, RNDNE and FLOOR (host binary64 rounding of the exactly
//! widened input; NaN inputs and integer inline constants are refused), the
//! integer to binary32 conversions CVT_F32_I32, CVT_F32_U32 and
//! CVT_F32_UBYTE0-3 (a power-of-two search and integer division with
//! round-to-nearest-even on the remainder), SWAP_B32 (VGPR SRC0) and
//! READFIRSTLANE_B32 (VOP1 opcode 2, SGPR destination: lane 0's SRC0),
//! VOP2 bitwise, shift and arithmetic-shift, the VOP2 binary32 forms
//! ADD/SUB/SUBREV/MUL/MUL_LEGACY/MIN/MAX_F32 (host binary32 arithmetic; subnormal and
//! NaN inputs, signalling NaNs to MIN/MAX, NaN results and results below
//! 2^-126 are refused; integer inline constants are refused), the VOP2 integer forms
//! MUL_I32_I24, MUL_HI_I32_I24, MUL_U32_U24, MUL_HI_U32_U24, MIN/MAX (I32,
//! U32), XNOR and ADD/SUB/SUBREV_NC_U32 (any SRC0 a VOPC compare takes; a
//! shift-and-add multiplier and floor division for the high half, the ripple
//! adder for add and subtract), VOP3A integer arithmetic and compares,
//! VOP3P packed 16-bit integer arithmetic (#2160: both 16-bit halves of a
//! dword, the per-half shift counts from S0 and the multiply-add wrap), the
//! VOP3P integer dot products (#2173: 16-, 8- and 4-bit lane products summed
//! with a 32-bit accumulator), the VOP3P packed binary16 forms (#2185: exact
//! IEEE binary16 add, multiply, minimum, maximum and fused multiply-add with
//! round-to-nearest-even and denormals allowed), MUBUF
//! load/store, SMEM `s_buffer_load_dword`/`_x2`/`_x4` with
//! `s_waitcnt lgkmcnt(0)`, MIMG 2D `image_sample_lz`/`image_sample_l`, and the
//! two vector waits plus `s_endpgm`. Anything else is a controlled error. The
//! arithmetic shift is evaluated as a floor division by a power of
//! two rather than with a host signed shift, so the oracle does not share the
//! production operator. SOP2 arithmetic runs through a bit-serial ripple
//! adder (subtraction as addition of the complement), not host integer ops.
//!
//! Wave32 VOPC compares
//! (`v_cmp_{f,lt,eq,le,gt,ne,ge,t}_{i32,u32,i64,u64}_e32`,
//! `v_cmp_{lt,eq,le,gt,ne,ge}_{i16,u16}_e32` and the sixteen
//! `v_cmp_*_f32_e32`, compared on the raw bits, contract
//! `docs/shaders/vector-compare.md`) need all lanes of a wave, so execution
//! runs lockstep waves of 32 consecutive dispatch indices with wave-uniform
//! scalar state and per-lane vector state. A lane-local failure stops only that
//! lane and the lowest-index error is reported, so programs without compares
//! fail exactly as independent per-lane runs did. Signed compares flip the sign
//! bit of both operands and then compare unsigned. VCC_LO is uninitialized,
//! known or lane-derived; a lane-derived VCC_LO feeds `s_cbranch_vccz` only
//! after a static check of the skipped region.

//! round-to-nearest-even on the remainder), the VOP1 binary32/integer
//! conversions CVT_U32_F32, CVT_I32_F32 and CVT_OFF_F32_I4 (exponent shifts
//! with saturation and the printed 4-bit table), the VOP1 binary16
//! rounding-to-integral forms and packed saturation (exact rational values with
//! floor/ceil division and an independent lane clamp), the VOP1 binary16
//! fractional-part and free-exponent forms (exact residual rounded through the
//! binary16 kernel, significand normalization and exponent loops), the VOP1
//! binary32 fractional-part and free-exponent forms (exact residual rounded
//! through a binary32 kernel, significand normalization and exponent loops),
//! the VOP2 binary16 add/subtract/multiply/minimum/maximum forms (low-half
//! lanes through the exact binary16 kernel), the VOP1 half-precision
//! conversions CVT_F32_F16, CVT_F16_F32, CVT_F16_U16 and CVT_F16_I16 (exact
//! integer exponent/significand paths with one guard/sticky rounding step;
//! NaN sources are refused) and SWAP_B32 (VGPR SRC0),

const MAX_CODE_BYTES: usize = 1024;

const MAX_INPUT_WORDS: usize = 4096;

/// The SGPR number of EXEC_LO (guide 3.3, printed page 13). EXEC_HI is 127
/// and is never written by the forms in this subset.
const M0: usize = 124;
const EXEC_LO: usize = 126;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Src {
    Reg(u8),
    Imm(u32),
}

/// A VOPC SRC0 operand (contract 2 allowlist).
#[derive(Clone, Copy, Debug)]
enum CmpSrc {
    Sgpr(u8),
    Vcc,
    Imm(u32),
    Vgpr(u8),
}

/// Independent normalized conversion class for one typed-buffer component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedConversion {
    Identity,
    Unorm8,
    Snorm8,
    Unorm16,
    Snorm16,
}

impl TypedConversion {
    fn width(self) -> u32 {
        match self {
            Self::Identity => 32,
            Self::Unorm8 | Self::Snorm8 => 8,
            Self::Unorm16 | Self::Snorm16 => 16,
        }
    }
}

// RDNA 2 guide §8.1.3 specifies float results for normalized data, and
// Table 47 identifies the formats. Exact normalization, binary32 rounding,
// saturation and NaN handling here define the bounded synthetic model.
fn typed_load_convert(kind: TypedConversion, raw: u32) -> u32 {
    // These small integer ratios cannot lie close enough to a binary32
    // midpoint for the intermediate binary64 division to change rounding.
    let ratio = match kind {
        TypedConversion::Identity => return raw,
        TypedConversion::Unorm8 => f64::from(raw as u8) / 255.0,
        TypedConversion::Unorm16 => f64::from(raw as u16) / 65535.0,
        TypedConversion::Snorm8 => f64::from(raw as i8).max(-127.0) / 127.0,
        TypedConversion::Snorm16 => f64::from(raw as i16).max(-32767.0) / 32767.0,
    };
    (ratio as f32).to_bits()
}

fn typed_store_convert(kind: TypedConversion, bits: u32) -> u32 {
    let (lower, scale) = match kind {
        TypedConversion::Identity => return bits,
        TypedConversion::Unorm8 => (0, 255),
        TypedConversion::Unorm16 => (0, 65535),
        TypedConversion::Snorm8 => (-1, 127),
        TypedConversion::Snorm16 => (-1, 32767),
    };
    let value = f64::from(f32::from_bits(bits));
    let quantized = if value.is_nan() {
        0
    } else if value < f64::from(lower) {
        lower * scale
    } else if value > 1.0 {
        scale
    } else {
        // A binary32 significand times an integer of at most 16 bits fits
        // exactly in binary64. Narrow once to reproduce binary32 multiplication
        // before rounding to the nearest integer with even ties.
        let product = f64::from((value * f64::from(scale)) as f32);
        let floor = product.floor();
        let fraction = product - floor;
        let integer = floor as i32;
        integer + i32::from(fraction > 0.5 || (fraction == 0.5 && integer % 2 != 0))
    };
    quantized.rem_euclid(1_i32 << kind.width()) as u32
}

#[derive(Clone, Copy, Debug)]
enum Insn {
    SMov(u8, Src),
    /// SOP1 unary opcode 7, 11, 13, 15, 17, 19, 21, 23, 25, 26 or 52.
    SUnary(u32, u8, Src),
    /// SOP1 opcode 60-71: the ten SAVEEXEC forms (60-69) and the two WREXEC
    /// forms (70-71). Each writes the destination and EXEC_LO, in the order
    /// the guide's pseudocode gives.
    SSaveExec(u32, u8, Src),
    /// SOP2 opcode 0-10, 14, 16, 18, an even opcode 20-36, 38-40, 44, 46-49,
    /// 53 or 54.
    SAlu(u32, u8, Src, Src),
    /// SOPC opcode 0-11: `s_cmp_{eq,lg,gt,ge,lt,le}_i32` then `_u32`.
    SCmp(u32, Src, Src),
    /// SOPC opcode 12-15: `s_bitcmp{0,1}_b{32,64}`.
    SBitCmp(u32, u8, u8),
    /// SOPC opcode 18-19: `s_cmp_{eq,lg}_u64`.
    SCmp64(u32, u8, u8),
    /// SOPK opcode 0 or 2-16 on SGPR `SDST` (s0-s105) with the raw SIMM16.
    SImm(u32, u8, u16),
    BranchScc0(usize),
    BranchMask {
        target: usize,
        register: usize,
        nonzero: bool,
    },
    Branch(usize),
    VMov(u8, Src),
    VMovFromSgpr(u8, u8),
    /// `v_mov_b32_e32 vD, vcc_lo`.
    VMovFromVcc(u8),
    /// Integer vector compare into `dst`: relation 0 f, 1 lt, 2 eq, 3 le, 4 gt, 5 ne, 6 ge, 7 t.
    /// `bits` is 16, 32 or 64; 64-bit register operands name the low register of a pair.
    /// `float` marks the binary32 compares (#786), whose relation is 0-15.
    /// `abs` and `neg` carry VOP3 binary32 input modifier bits for SRC0/SRC1
    /// in bits 0 and 1; every other compare has both masks zero.
    VCmp {
        dst: u8,
        relation: u8,
        signed: bool,
        float: bool,
        bits: u32,
        src0: CmpSrc,
        src1: u8,
        abs: u8,
        neg: u8,
    },
    VAddNc(u8, u8, u8),
    VAnd(u8, u8, u8),
    VOr(u8, u8, u8),
    VShiftLeft(u8, u8, u8),
    VShiftRight(u8, u8, u8),
    VShiftRightArithmetic(u8, u8, u8),
    VXor(u8, u8, u8),
    /// VOP2 integer opcode 9-12, 17-20, 30 or 37-39, or binary32 opcode 3-5,
    /// 7, 8, 15 or 16: VDST, SRC0, VSRC1.
    VInt(u32, u8, CmpSrc, u8),
    /// VOP2 binary16 arithmetic: destination, SRC0 and VSRC1.
    VF16(u32, u8, CmpSrc, u8),
    /// VOP2 packed binary32 to binary16 round-toward-zero conversion.
    VPkrtz(u8, CmpSrc, u8),
    /// VOP3 binary32 opcode 7 (legacy multiply): VDST, SRC0, SRC1, ABS and NEG.
    /// The narrowed sources are VGPR, SGPR/vcc_lo or one literal.
    VFloatVop3(u32, u8, CmpSrc, CmpSrc, u8, u8),
    /// Native VOP3 integer opcode 328-330, 334-335, 338-339, 341-342, 344-345, 838-839, 877, 879, 881 or 882:
    /// VDST and three VGPR sources.
    VInt3(u32, u8, u8, u8, u8),
    /// VOP3 binary16 arithmetic opcode 306-309: VDST and two narrowed sources.
    VF16Vop3(u32, u8, CmpSrc, CmpSrc),
    /// VOP3 three-source binary16 reduction opcode 843/849/852.
    VF16TernaryVop3(u32, u8, CmpSrc, CmpSrc, CmpSrc),
    /// VOP3 binary16 bitwise pack opcode 785.
    VPackB32F16(u8, CmpSrc, CmpSrc),
    /// VOP3 binary16 multiply by a power-of-two exponent opcode 315.
    VLdexpF16(u8, CmpSrc, CmpSrc),
    /// VOP3 three-input binary32 form: VDST, SRC0/SRC1/SRC2, ABS and NEG.
    VTernaryVop3(u8, CmpSrc, CmpSrc, CmpSrc, u8, u8),
    /// VOP3P packed 16-bit opcode 1-8 or 10-13: VDST and two VGPR sources with
    /// the per-half OP_SEL selection and CLAMP fields.
    VPacked(u32, u8, u8, u8, u8, u8, bool),
    /// VOP3P packed multiply-add opcode 0 or 9: VDST, three VGPR sources and
    /// the per-half OP_SEL selection and CLAMP fields.
    VPackedMad(u32, u8, u8, u8, u8, u8, u8, bool),
    /// VOP3P integer dot product opcode 20-25: VDST, two lane sources and the
    /// 32-bit accumulator.
    VPackedDot(u32, u8, u8, u8, u8),
    /// VOP3P packed binary16 opcode 15-18: VDST, two VGPR sources, the low/high
    /// negate masks and the selection and clamp fields.
    VPackedF16(u32, u8, u8, u8, u8, u8, u8, u8, bool),
    /// VOP3P packed binary16 fused multiply-add opcode 14: VDST, three VGPR
    /// sources, the low/high negate masks and the selection and clamp fields.
    VPackedF16Fma(u8, u8, u8, u8, u8, u8, u8, u8, bool),
    VIntVcc(u32, u8, CmpSrc, u8),
    /// VOP1 integer opcode 55-59, binary32 rounding opcode 33-36 or integer
    /// to binary32 conversion opcode 5, 6 or 17-20: VDST, SRC0.
    VUnary(u32, u8, CmpSrc),
    /// `v_swap_b32 vD, vS` (VOP1 opcode 101).
    VSwap(u8, u8),
    /// `v_readfirstlane_b32 sD, SRC0` (VOP1 opcode 2): the SGPR destination
    /// receives lane 0's SRC0 value.
    VReadFirstLane(u8, CmpSrc),
    /// Indexed MUBUF load of `width`-spanned consecutive dwords; narrowed
    /// widths mask or sign-extend the addressed word.
    Load {
        data: u8,
        index: u8,
        width: LoadWidth,
    },
    /// Indexed MUBUF store of `width`-spanned consecutive dwords.
    Store {
        data: u8,
        index: u8,
        width: StoreWidth,
    },
    /// Non-D16 MTBUF typed load. `index` selects a tightly packed record
    /// spanning `memory_words` dwords, returned in `components` VGPRs.
    TypedLoad {
        data: u8,
        index: u8,
        components: u8,
        memory_words: u8,
        conversion: TypedConversion,
    },
    /// Non-D16 MTBUF typed store to a tightly packed record.
    TypedStore {
        data: u8,
        index: u8,
        components: u8,
        memory_words: u8,
        conversion: TypedConversion,
    },
    /// Indexed wrapping unsigned buffer add; GLC selects the old-value return.
    AtomicAdd {
        data: u8,
        index: u8,
        returning: bool,
    },
    /// Indexed buffer compare-and-swap; `data + 1` is the comparand.
    AtomicCmpSwap {
        data: u8,
        index: u8,
        returning: bool,
    },
    FlatLoad {
        data: u8,
        addr: u8,
        dwords: u8,
    },
    /// FLAT/GLOBAL write of `dwords` consecutive dwords through the per-lane
    /// 64-bit address pair `addr` from consecutive VGPRs.
    FlatStore {
        data: u8,
        addr: u8,
        dwords: u8,
    },
    /// SCRATCH private-memory load at a per-lane byte offset.
    ScratchLoad {
        data: u8,
        addr: u8,
        width: LoadWidth,
        imm: i16,
    },
    /// SCRATCH private-memory store at a per-lane byte offset.
    ScratchStore {
        data: u8,
        addr: u8,
        width: StoreWidth,
        imm: i16,
    },
    WaitRead,
    WaitWrite,
    /// SMEM `s_buffer_load_dword`, `_x2` or `_x4` from the synthetic input
    /// buffer (`s[0:3]`, base zero) into `dwords` consecutive SGPRs.
    SLoad {
        dst: u8,
        dwords: u8,
        offset: u32,
    },
    /// `s_waitcnt lgkmcnt(0)`. The synthetic scalar load completes immediately.
    WaitScalar,
    /// DS indexed forms: (operation shape, address source, first data/dest,
    /// second data, combined or first offset, second offset). Shape 0 write,
    /// 1 write2, 2 read, 3 read2, 4 add, 5 add-return.
    Ds(u8, u8, u8, u8, u16, u16),
    DsSwizzle {
        dst: u8,
        data: u8,
        pattern: u16,
    },
    DsPermute {
        dst: u8,
        addr: u8,
        data: u8,
        immediate: u16,
        scatter: bool,
    },
    DsAddTid {
        data: u8,
        immediate: u16,
        load: bool,
    },
    DsWide {
        addr: u8,
        data: u8,
        byte_offset: u16,
        words: u8,
        load: bool,
    },
    DsQwordPair {
        addr: u8,
        data: u8,
        second_input: Option<u8>,
        byte_offsets: [u32; 2],
    },
    DsExchangePair {
        addr: u8,
        dst: u8,
        input: [u8; 2],
        byte_offsets: [u16; 2],
    },
    /// LDS single-dword atomic with one or two data sources.
    DsAtomic32 {
        addr: u8,
        data: u8,
        extra: Option<u8>,
        dst: Option<u8>,
        offset: u16,
        opcode: u8,
    },
    /// Single-result LDS read with an 8- or 16-bit memory operand.
    DsNarrow {
        addr: u8,
        dst: u8,
        offset: u16,
        opcode: u8,
    },
    /// LDS write with an 8- or 16-bit memory operand.
    DsWriteNarrow {
        addr: u8,
        data: u8,
        offset: u16,
        bytes: u8,
        source_hi: bool,
    },
    /// `s_barrier`: the bounded workgroup is one wave, so execution is already synchronized.
    Barrier,
    /// MIMG 2D integer-coordinate image load into `dst..` with one VGPR per
    /// DMASK component; the mip is zero or read from `coord + 2`.
    ImageLoad {
        dst: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D integer-coordinate typed image store from consecutive VGPRs.
    ImageStore {
        data: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D resource-information query writing width, height, depth and
    /// mip count to four consecutive VGPRs.
    ImageGetResInfo {
        dst: u8,
        coord: u8,
        resource: u8,
        dmask: u8,
    },
    /// MIMG 2D image sample into `dst..` with one VGPR per DMASK component;
    /// the LOD is level zero or read from the address tuple (`explicit_lod`).
    /// `biased` is the bounded IMAGE_SAMPLE_B tuple order (bias, u, v).
    ImageSample {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
        explicit_lod: bool,
        biased: bool,
    },
    /// MIMG 2D image sample with user derivatives. The bounded oracle derives
    /// an exact integer mip from the maximum scaled derivative component.
    ImageSampleD {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    /// MIMG 2D gather of one component from four texels; unlike ordinary
    /// samples the result is always four consecutive VGPRs.
    ImageGather4 {
        dst: u8,
        coord: u8,
        resource: u8,
        sampler: u8,
        dmask: u8,
    },
    End,
}

/// Execute the synthetic fixture ABI and return one output word per input word.
pub fn execute(code: &[u8], input: &[u32]) -> Result<Vec<u32>, String> {
    if input.is_empty() || input.len() > MAX_INPUT_WORDS {
        return Err("input word count outside limits".to_string());
    }
    if code.len() > MAX_CODE_BYTES {
        return Err("code exceeds limit".to_string());
    }
    let program = decode(code)?;
    let flat_mode = program
        .iter()
        .any(|(_, insn)| matches!(insn, Insn::FlatLoad { .. } | Insn::FlatStore { .. }));
    let mubuf_mode = program.iter().any(|(_, insn)| {
        matches!(
            insn,
            Insn::Load { .. }
                | Insn::Store { .. }
                | Insn::TypedLoad { .. }
                | Insn::TypedStore { .. }
                | Insn::AtomicAdd { .. }
                | Insn::AtomicCmpSwap { .. }
        )
    });
    if flat_mode
        && program.iter().any(|(_, insn)| {
            matches!(
                insn,
                Insn::ImageSample { .. }
                    | Insn::ImageLoad { .. }
                    | Insn::ImageStore { .. }
                    | Insn::ImageGetResInfo { .. }
            )
        })
    {
        return Err("flat and image memory cannot be mixed".to_string());
    }
    if flat_mode && mubuf_mode {
        return Err("flat and buffer vector memory cannot be mixed".to_string());
    }
    if program
        .iter()
        .filter(|(_, insn)| matches!(insn, Insn::FlatStore { .. }))
        .count()
        > 1
    {
        return Err("multiple flat store instructions".to_string());
    }
    let initial_output = if flat_mode || uses_indexed_buffer_memory(&program) {
        0
    } else {
        OUTPUT_POISON
    };
    let words = if flat_mode {
        4 * input.len()
    } else {
        input.len()
    };
    let mut memory = vec![initial_output; words];
    let mut normal_writes = vec![false; words];
    let mut atomic_writes = vec![false; words];
    for (wave_index, wave) in input.chunks(32).enumerate() {
        run_wave(
            &program,
            wave,
            input,
            wave_index * 32,
            &mut memory,
            &mut normal_writes,
            &mut atomic_writes,
        )?;
    }
    Ok(memory)
}

type PendingDsValue = Option<(u8, [Option<u32>; 4])>;

/// Per-lane vector and memory state of one wave lane.
struct Lane {
    vgpr: [Option<u32>; 256],
    pending_read: Option<PendingRead>,
    pending_write: bool,
    /// Old/read values of one outstanding returning DS instruction.
    pending_ds: PendingDsValue,
    scratch: [u8; 64],
    store_executed: bool,
    /// A lane-local failure; the lane stops executing.
    error: Option<String>,
}

/// Captured results of one outstanding vector-memory read or returning atomic.
#[derive(Clone, Copy)]
struct PendingRead {
    base: u8,
    width: LoadWidth,
    values: [u32; 4],
}

impl PendingRead {
    fn contains(self, register: u8) -> bool {
        register
            .checked_sub(self.base)
            .is_some_and(|delta| delta < self.width.span())
    }
}

/// The lowest-index failed lane's error, in dispatch order.
fn first_error(lanes: &[Lane]) -> Option<String> {
    lanes.iter().find_map(|lane| lane.error.clone())
}

/// Fail every still-running lane with a wave-uniform error and report the
/// lowest-index failure, exactly as independent per-lane runs would.
fn wave_error(lanes: &mut [Lane], error: String) -> String {
    for lane in lanes.iter_mut() {
        lane.error.get_or_insert_with(|| error.clone());
    }
    first_error(lanes).unwrap_or(error)
}

fn uses_indexed_buffer_memory(program: &[(usize, Insn)]) -> bool {
    program.iter().any(|(_, insn)| match insn {
        Insn::Load { index, width, .. } => *index != 0 || width.span() != 1,
        Insn::Store { index, width, .. } => *index != 0 || width.span() != 1,
        Insn::TypedLoad { .. } | Insn::TypedStore { .. } => true,
        Insn::AtomicAdd { .. } | Insn::AtomicCmpSwap { .. } => true,
        _ => false,
    })
}

// Independently enumerate every possible dispatch index. Each known register
// is represented by its value at all 4096 lanes, and arithmetic that could
// wrap a word invalidates the address proof. The occupancy set is independent
// of the actual buffer length, so discarded writes cannot hide aliases.
struct WriteProof {
    registers: Vec<Option<Vec<u32>>>,
    occupied: std::collections::BTreeSet<u64>,
}

impl WriteProof {
    fn new() -> Self {
        let mut registers = vec![None; 256];
        registers[0] = Some((0..MAX_INPUT_WORDS as u32).collect());
        Self {
            registers,
            occupied: Default::default(),
        }
    }

    fn clear(&mut self, start: u8, width: usize) {
        let start = usize::from(start);
        self.registers[start..start + width].fill(None);
    }

    fn write_scaled(&mut self, index: u8, width: u8, offset: usize) -> Result<(), String> {
        let words = self.registers[usize::from(index)].as_ref().ok_or_else(|| {
            format!("{offset:#x}: output index is not a provably affine lane expression")
        })?;
        for record in words {
            let base = u64::from(*record) * u64::from(width);
            for component in 0..width {
                if !self.occupied.insert(base + u64::from(component)) {
                    return Err(format!("{offset:#x}: overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, index: u8, width: u8, offset: usize) -> Result<(), String> {
        let words = self.registers[usize::from(index)].as_ref().ok_or_else(|| {
            format!("{offset:#x}: output index is not a provably affine lane expression")
        })?;
        for base in words {
            for component in 0..width {
                if !self
                    .occupied
                    .insert(u64::from(*base) + u64::from(component))
                {
                    return Err(format!("{offset:#x}: overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn prove_flat(&self, addr: u8, width: u8, store: bool, offset: usize) -> Result<(), String> {
        let high = self.registers[usize::from(addr) + 1]
            .as_ref()
            .ok_or_else(|| format!("{offset:#x}: flat aperture selector is not a constant"))?;
        if high.iter().any(|value| *value != u32::from(store)) {
            return Err(format!("{offset:#x}: invalid flat aperture"));
        }
        let low = self.registers[usize::from(addr)]
            .as_ref()
            .ok_or_else(|| format!("{offset:#x}: flat address is not provably affine"))?;
        let bytes = u64::from(width) * 4;
        let mut occupied = std::collections::BTreeSet::new();
        for (lane, &value) in low.iter().enumerate() {
            let start = u64::from(value);
            // The smallest dispatch containing this lane determines the range.
            if !start.is_multiple_of(bytes) || start + bytes > 16 * (lane as u64 + 1) {
                return Err(format!(
                    "{offset:#x}: flat address not aligned and in range"
                ));
            }
            if store {
                for word in start / 4..(start + bytes) / 4 {
                    if !occupied.insert(word) {
                        return Err(format!("{offset:#x}: overlapping flat output writes"));
                    }
                }
            }
        }
        Ok(())
    }

    fn step(
        &mut self,
        insn: Insn,
        mask: u32,
        scalar: impl Fn(u8) -> Option<u32>,
        offset: usize,
    ) -> Result<(), String> {
        if mask != u32::MAX
            && matches!(
                insn,
                Insn::Load { .. }
                    | Insn::Store { .. }
                    | Insn::TypedLoad { .. }
                    | Insn::TypedStore { .. }
                    | Insn::FlatLoad { .. }
                    | Insn::FlatStore { .. }
                    | Insn::ScratchLoad { .. }
                    | Insn::ScratchStore { .. }
                    | Insn::AtomicAdd { .. }
                    | Insn::AtomicCmpSwap { .. }
            )
        {
            return Err(format!(
                "{offset:#x}: vector-memory operation requires statically full EXEC"
            ));
        }
        if mask == 0 {
            return Ok(());
        }
        let index = |reg: u8| self.registers[usize::from(reg)].as_ref();
        let constant = |value: u32| vec![value; MAX_INPUT_WORDS];
        let add = |left: &[u32], right: &[u32]| -> Option<Vec<u32>> {
            left.iter()
                .zip(right)
                .map(|(left, right)| left.checked_add(*right))
                .collect()
        };
        let (dst, proof) = match insn {
            Insn::Store { index, width, .. } => return self.write(index, width.span(), offset),
            Insn::TypedStore {
                index,
                memory_words,
                ..
            } => return self.write_scaled(index, memory_words, offset),
            Insn::TypedLoad {
                data, components, ..
            } => {
                self.clear(data, usize::from(components));
                return Ok(());
            }
            Insn::FlatLoad { data, addr, dwords } => {
                self.prove_flat(addr, dwords, false, offset)?;
                self.clear(data, usize::from(dwords));
                return Ok(());
            }
            Insn::FlatStore { addr, dwords, .. } => {
                return self.prove_flat(addr, dwords, true, offset);
            }
            Insn::ScratchLoad { data, width, .. } => {
                self.clear(data, usize::from(width.span()));
                return Ok(());
            }
            Insn::ScratchStore { .. } => return Ok(()),
            Insn::AtomicAdd {
                data,
                index,
                returning,
            }
            | Insn::AtomicCmpSwap {
                data,
                index,
                returning,
            } => {
                self.write(index, 1, offset)?;
                if returning {
                    self.clear(data, 1);
                }
                return Ok(());
            }
            Insn::Load { data, width, .. } => {
                self.clear(data, usize::from(width.span()));
                return Ok(());
            }
            Insn::Ds(shape @ (2 | 3 | 5), _, dst, ..) => {
                self.clear(dst, if shape == 3 { 2 } else { 1 });
                return Ok(());
            }
            Insn::DsWide {
                data,
                words,
                load: true,
                ..
            } => {
                self.clear(data, usize::from(words));
                return Ok(());
            }
            Insn::DsQwordPair {
                data,
                second_input: None,
                ..
            } => {
                self.clear(data, 4);
                return Ok(());
            }
            Insn::DsExchangePair { dst, .. } => {
                self.clear(dst, 2);
                return Ok(());
            }
            Insn::DsNarrow { dst, .. }
            | Insn::DsPermute { dst, .. }
            | Insn::DsSwizzle { dst, .. }
            | Insn::DsAddTid {
                data: dst,
                load: true,
                ..
            }
            | Insn::DsAtomic32 { dst: Some(dst), .. } => {
                self.clear(dst, 1);
                return Ok(());
            }
            Insn::ImageSample { dst, dmask, .. }
            | Insn::ImageSampleD { dst, dmask, .. }
            | Insn::ImageLoad { dst, dmask, .. } => {
                self.clear(dst, dmask.count_ones() as usize);
                return Ok(());
            }
            Insn::ImageGather4 { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Insn::ImageGetResInfo { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Insn::VSwap(dst, src) => {
                if mask == u32::MAX {
                    self.registers.swap(usize::from(dst), usize::from(src));
                } else {
                    self.clear(dst, 1);
                    self.clear(src, 1);
                }
                return Ok(());
            }
            Insn::VMov(dst, Src::Imm(value)) => (dst, Some(constant(value))),
            Insn::VMov(dst, Src::Reg(reg)) => (dst, index(reg).cloned()),
            Insn::VMovFromSgpr(dst, src) => (dst, scalar(src).map(constant)),
            Insn::VMovFromVcc(dst) => (dst, scalar(106).map(constant)),
            Insn::VAddNc(dst, left, right) => {
                (dst, index(left).and_then(|left| add(left, index(right)?)))
            }
            Insn::VInt(37, dst, left, right) => {
                let left = match left {
                    CmpSrc::Imm(value) => Some(constant(value)),
                    CmpSrc::Vgpr(reg) => index(reg).cloned(),
                    CmpSrc::Sgpr(reg) => scalar(reg).map(constant),
                    CmpSrc::Vcc => scalar(106).map(constant),
                };
                (dst, left.and_then(|left| add(&left, index(right)?)))
            }
            Insn::VShiftLeft(dst, count, value) => {
                let scaled = index(count).and_then(|counts| {
                    let shift = counts[0];
                    if counts.iter().any(|count| *count != shift) {
                        return None;
                    }
                    let factor = 1_u32.checked_shl(shift)?;
                    index(value)?
                        .iter()
                        .map(|value| value.checked_mul(factor))
                        .collect()
                });
                (dst, scaled)
            }
            Insn::VAnd(dst, ..)
            | Insn::VOr(dst, ..)
            | Insn::VShiftRight(dst, ..)
            | Insn::VShiftRightArithmetic(dst, ..)
            | Insn::VXor(dst, ..)
            | Insn::VInt(_, dst, ..)
            | Insn::VF16(_, dst, ..)
            | Insn::VPkrtz(dst, ..)
            | Insn::VFloatVop3(_, dst, ..)
            | Insn::VInt3(_, dst, ..)
            | Insn::VF16Vop3(_, dst, ..)
            | Insn::VF16TernaryVop3(_, dst, ..)
            | Insn::VPackB32F16(dst, ..)
            | Insn::VLdexpF16(dst, ..)
            | Insn::VTernaryVop3(dst, ..)
            | Insn::VPacked(_, dst, ..)
            | Insn::VPackedMad(_, dst, ..)
            | Insn::VPackedDot(_, dst, ..)
            | Insn::VPackedF16(_, dst, ..)
            | Insn::VPackedF16Fma(dst, ..)
            | Insn::VIntVcc(_, dst, ..)
            | Insn::VUnary(_, dst, ..) => (dst, None),
            _ => return Ok(()),
        };
        self.registers[usize::from(dst)] = if mask == u32::MAX { proof } else { None };
        Ok(())
    }
}

fn run_wave(
    program: &[(usize, Insn)],
    wave: &[u32],
    buffer: &[u32],
    wave_start: usize,
    memory: &mut [u32],
    normal_writes: &mut [bool],
    atomic_writes: &mut [bool],
) -> Result<(), String> {
    let indexed = uses_indexed_buffer_memory(program)
        || program
            .iter()
            .any(|(_, insn)| matches!(insn, Insn::FlatLoad { .. } | Insn::FlatStore { .. }));
    let mut write_proof = indexed.then(WriteProof::new);
    let mut scalar_dynamic = [false; 128];
    let mut runtime_masks = [false; 128];
    let mut mask_scc = false;
    let mut scc_dynamic = false;
    let mut proof_region_end = 0;
    let mut runtime_branches = Vec::new();
    let mut lanes: Vec<Lane> = wave
        .iter()
        .enumerate()
        .map(|(lane_index, _)| {
            let mut vgpr = [None; 256];
            vgpr[0] = indexed.then_some((wave_start + lane_index) as u32);
            Lane {
                vgpr,
                pending_read: None,
                pending_write: false,
                pending_ds: None,
                scratch: [0; 64],
                store_executed: false,
                error: None,
            }
        })
        .collect();
    // Scalar state is wave-uniform and shared by all lanes.
    let mut sgpr = [None::<u32>; 128];
    sgpr[EXEC_LO] = Some(u32::MAX);
    let mut scc: Option<bool> = None;
    // sgpr[106] holds VCC_LO's value; this flag marks it lane-derived.
    let mut vcc_lane_derived = false;
    // One-wave synthetic workgroup: 256 dword slots, zero-initialized.
    let mut lds = [0_u32; 256];
    let mut image_words = None::<Vec<u32>>;
    verify_backward_loop_structure(program)?;
    let mut pc = 0usize;

    let mut fuel = 1_000_000usize;
    while pc < program.len() {
        fuel = match fuel.checked_sub(1) {
            Some(fuel) => fuel,
            None => {
                return Err(format!(
                    "{:#x}: loop does not terminate within the execution budget",
                    program[pc].0
                ));
            }
        };
        let (offset, insn) = program[pc];
        if lanes.iter().all(|lane| lane.error.is_some()) {
            break;
        }
        let read_s = |sgpr: &[Option<u32>; 128], src: Src| -> Result<u32, String> {
            match src {
                Src::Imm(value) => Ok(value),
                Src::Reg(reg) => {
                    sgpr[reg as usize].ok_or_else(|| format!("{offset:#x}: uninitialized s{reg}"))
                }
            }
        };
        let execution_mask = match read_s(&sgpr, Src::Reg(EXEC_LO as u8)) {
            Ok(mask) => mask,
            Err(error) => return Err(wave_error(&mut lanes, error)),
        };

        let runtime_exec = scalar_dynamic[EXEC_LO];
        let source_mask =
            |src: Src| matches!(src, Src::Reg(reg) if runtime_masks[usize::from(reg)]);
        let mask_source = match insn {
            Insn::SMov(_, src) | Insn::SUnary(_, _, src) | Insn::SSaveExec(_, _, src) => {
                source_mask(src)
            }
            Insn::SAlu(_, _, a, b) | Insn::SCmp(_, a, b) => source_mask(a) || source_mask(b),
            Insn::SImm(opcode, dst, _) if opcode != 0 => runtime_masks[usize::from(dst)],
            Insn::SCmp64(_, a, b) => [a, a + 1, b, b + 1]
                .into_iter()
                .any(|reg| runtime_masks[usize::from(reg)]),
            Insn::SBitCmp(opcode, a, b) => {
                runtime_masks[usize::from(a)]
                    || runtime_masks[usize::from(b)]
                    || (opcode >= 14 && runtime_masks[usize::from(a) + 1])
            }
            _ => false,
        };
        let reads_mask_scc = matches!(insn, Insn::SAlu(4 | 5 | 10, ..) | Insn::SImm(2, ..));
        let saveexec = matches!(insn, Insn::SSaveExec(60..=62 | 68, ..));
        let restore = matches!(insn, Insn::SMov(dst, Src::Reg(src)) if usize::from(dst) == EXEC_LO && src != 106 && runtime_masks[usize::from(src)]);
        if (mask_source && !saveexec && !restore) || (reads_mask_scc && mask_scc) {
            return Err(format!(
                "{offset:#x}: scalar arithmetic on a run-time mask is unsupported"
            ));
        }
        if let Insn::SMov(dst, Src::Reg(src)) = insn
            && usize::from(dst) == EXEC_LO
            && scalar_dynamic[usize::from(src)]
            && !restore
        {
            return Err(format!(
                "{offset:#x}: EXEC restore requires a saved run-time mask"
            ));
        }
        if let Insn::SSaveExec(60..=62 | 68, _, Src::Reg(src)) = insn
            && scalar_dynamic[usize::from(src)]
            && !runtime_masks[usize::from(src)]
        {
            return Err(format!(
                "{offset:#x}: EXEC-writing form requires a known or run-time mask source"
            ));
        }
        if runtime_exec
            && matches!(
                insn,
                Insn::Load { .. }
                    | Insn::Store { .. }
                    | Insn::FlatLoad { .. }
                    | Insn::FlatStore { .. }
                    | Insn::AtomicAdd { .. }
                    | Insn::AtomicCmpSwap { .. }
                    | Insn::SLoad { .. }
                    | Insn::WaitRead
                    | Insn::WaitWrite
                    | Insn::WaitScalar
                    | Insn::ImageSample { .. }
                    | Insn::DsNarrow { .. }
                    | Insn::ImageLoad { .. }
                    | Insn::ImageStore { .. }
                    | Insn::DsAddTid { .. }
                    | Insn::DsPermute { .. }
                    | Insn::DsSwizzle { .. }
                    | Insn::Ds(..)
                    | Insn::DsWide { .. }
                    | Insn::DsQwordPair { .. }
                    | Insn::DsExchangePair { .. }
                    | Insn::DsWriteNarrow { .. }
                    | Insn::DsAtomic32 { .. }
                    | Insn::Barrier
            )
        {
            return Err(format!(
                "{offset:#x}: memory and waits require a compile-time EXEC mask"
            ));
        }
        if runtime_exec
            && matches!(
                insn,
                Insn::VF16(..)
                    | Insn::VPkrtz(..)
                    | Insn::VFloatVop3(..)
                    | Insn::VInt3(..)
                    | Insn::VF16Vop3(..)
                    | Insn::VF16TernaryVop3(..)
                    | Insn::VPackB32F16(..)
                    | Insn::VLdexpF16(..)
                    | Insn::VTernaryVop3(..)
                    | Insn::VPacked(..)
                    | Insn::VPackedMad(..)
                    | Insn::VPackedDot(..)
                    | Insn::VPackedF16(..)
                    | Insn::VPackedF16Fma(..)
                    | Insn::VUnary(..)
                    | Insn::VSwap(..)
            )
        {
            return Err(format!(
                "{offset:#x}: instruction is outside the bounded run-time EXEC subset"
            ));
        }
        if runtime_exec
            && let Insn::VInt(opcode, ..) = insn
            && !matches!(opcode, 37..=39)
        {
            return Err(format!(
                "{offset:#x}: instruction is outside the bounded run-time EXEC subset"
            ));
        }
        if let Insn::SSaveExec(opcode, _, src) = insn {
            let dynamic_src = matches!(src, Src::Reg(reg) if scalar_dynamic[usize::from(reg)]);
            if (runtime_exec || dynamic_src) && !matches!(opcode, 60..=62 | 68) {
                return Err(format!(
                    "{offset:#x}: unsupported run-time EXEC-writing form"
                ));
            }
        }
        if let Some(proof) = &mut write_proof {
            let conditional = match insn {
                Insn::BranchScc0(target) if scc_dynamic => Some(target),
                Insn::BranchMask {
                    target, register, ..
                } if scalar_dynamic[register] => Some(target),
                _ => None,
            };
            if let Some(end) = conditional {
                let mut region_end = end;
                for &(at, branch) in &program[pc + 1..] {
                    if at >= end {
                        break;
                    }
                    if let Insn::Branch(target) = branch {
                        region_end = region_end.max(target);
                    }
                }
                proof_region_end = region_end;
                for &(at, skipped) in &program[pc + 1..] {
                    if at >= proof_region_end {
                        break;
                    }
                    proof.step(skipped, 1, |_| None, at)?;
                }
            }
            let mask = if scalar_dynamic[EXEC_LO] || offset < proof_region_end {
                1
            } else {
                execution_mask
            };
            proof.step(
                insn,
                mask,
                |src| {
                    if scalar_dynamic[usize::from(src)] {
                        None
                    } else {
                        sgpr[usize::from(src)]
                    }
                },
                offset,
            )?;
        }
        {
            let source_dynamic = |src: Src| match src {
                Src::Reg(reg) => scalar_dynamic[usize::from(reg)],
                Src::Imm(_) => false,
            };
            match insn {
                Insn::SMov(dst, src) => {
                    scalar_dynamic[usize::from(dst)] = source_dynamic(src);
                    runtime_masks[usize::from(dst)] = restore;
                }
                Insn::SUnary(opcode, dst, src) => {
                    let dynamic = source_dynamic(src);
                    scalar_dynamic[usize::from(dst)] = dynamic;
                    runtime_masks[usize::from(dst)] = false;
                    if matches!(opcode, 7 | 13 | 15 | 52) {
                        scc_dynamic = dynamic;
                        mask_scc = false;
                    }
                }
                Insn::SAlu(opcode, dst, a, b) => {
                    let dynamic = source_dynamic(a)
                        || source_dynamic(b)
                        || (matches!(opcode, 4 | 5 | 10) && scc_dynamic);
                    scalar_dynamic[usize::from(dst)] = dynamic;
                    runtime_masks[usize::from(dst)] = false;
                    if !matches!(opcode, 10 | 36 | 38 | 53 | 54) {
                        scc_dynamic = dynamic;
                        mask_scc = false;
                    }
                }
                Insn::SSaveExec(opcode, dst, src) => {
                    let dynamic = source_dynamic(src) || scalar_dynamic[EXEC_LO];
                    scalar_dynamic[usize::from(dst)] =
                        if opcode <= 69 { runtime_exec } else { dynamic };
                    scalar_dynamic[EXEC_LO] = dynamic;
                    runtime_masks[usize::from(dst)] = runtime_exec;
                    runtime_masks[EXEC_LO] = dynamic;
                    mask_scc = dynamic;
                    scc_dynamic = dynamic;
                }
                Insn::SImm(opcode, dst, _) => match opcode {
                    0 => {
                        scalar_dynamic[usize::from(dst)] = false;
                        runtime_masks[usize::from(dst)] = false;
                    }
                    2 => scalar_dynamic[usize::from(dst)] |= scc_dynamic,
                    3..=15 => {
                        scc_dynamic = scalar_dynamic[usize::from(dst)];
                        mask_scc = false;
                    }
                    _ => {}
                },
                Insn::SCmp(_, a, b) => {
                    scc_dynamic = source_dynamic(a) || source_dynamic(b);
                    mask_scc = false;
                }
                Insn::SCmp64(_, a, b) => {
                    scc_dynamic = [a, a + 1, b, b + 1]
                        .into_iter()
                        .any(|reg| scalar_dynamic[usize::from(reg)]);
                    mask_scc = false;
                }
                Insn::SBitCmp(opcode, a, b) => {
                    scc_dynamic = scalar_dynamic[usize::from(a)]
                        || scalar_dynamic[usize::from(b)]
                        || (opcode >= 14 && scalar_dynamic[usize::from(a) + 1]);
                    mask_scc = false;
                }
                Insn::SLoad { dst, dwords, .. } => {
                    let start = usize::from(dst);
                    scalar_dynamic[start..start + usize::from(dwords)].fill(true);
                    runtime_masks[start..start + usize::from(dwords)].fill(false);
                }
                Insn::VCmp { dst, .. } => {
                    runtime_masks[usize::from(dst)] =
                        dst != 106 || runtime_exec || execution_mask != 0;
                    scalar_dynamic[usize::from(dst)] = runtime_masks[usize::from(dst)];
                }
                Insn::VIntVcc(opcode, ..) if opcode != 1 => {
                    scalar_dynamic[106] = runtime_exec || execution_mask != 0;
                    runtime_masks[106] = runtime_exec || execution_mask != 0;
                }
                Insn::VReadFirstLane(dst, src0) => {
                    // Lane 0's vector value varies by wave even when this
                    // wave's concrete value is known.
                    scalar_dynamic[usize::from(dst)] = match src0 {
                        CmpSrc::Vgpr(_) => true,
                        CmpSrc::Sgpr(reg) => scalar_dynamic[usize::from(reg)],
                        CmpSrc::Vcc => scalar_dynamic[106],
                        CmpSrc::Imm(_) => false,
                    };
                    runtime_masks[usize::from(dst)] = false;
                }
                _ => {}
            }
        }
        let scalar: Result<Option<usize>, String> = match insn {
            Insn::End => {
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    if lane.pending_read.is_some()
                        || lane.pending_write
                        || lane.pending_ds.is_some()
                    {
                        lane.error = Some(format!("{offset:#x}: outstanding transfer at end"));
                    } else if memory.len() == buffer.len() && !lane.store_executed {
                        lane.error = Some(format!("{offset:#x}: missing output store"));
                    }
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                return Ok(());
            }
            Insn::VCmp {
                dst,
                relation,
                signed,
                float,
                bits,
                src0,
                src1,
                abs,
                neg,
            } => {
                // A compare couples lanes; a failed lane has no defined
                // contribution, so the wave stops with its error.
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                compare(
                    &lanes,
                    &sgpr,
                    execution_mask,
                    (relation, signed, float, bits, src0, src1, abs, neg),
                    offset,
                )
                .map(|mask| {
                    sgpr[usize::from(dst)] = Some(mask);
                    if dst == 106 {
                        // VCC_HI has no known value after a VCC compare (contract 3).
                        sgpr[107] = None;
                        vcc_lane_derived = execution_mask != 0 || runtime_exec;
                    }
                    None
                })
            }
            Insn::VIntVcc(opcode, dst, src0, src1) => {
                if runtime_exec
                    && lanes
                        .iter()
                        .any(|lane| lane.vgpr[usize::from(dst)].is_none())
                {
                    return Err(format!("{offset:#x}: run-time EXEC on uninitialized VGPR"));
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                vector_vcc(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    (opcode, dst, src0, src1),
                    offset,
                )
                .map(|mask| {
                    if opcode != 1 {
                        sgpr[106] = Some(mask);
                        sgpr[107] = None;
                        vcc_lane_derived = execution_mask != 0 || runtime_exec;
                    }
                    None
                })
            }
            Insn::VReadFirstLane(dst, src0) => {
                // Lane-crossing like VCmp: a failed lane has no defined
                // contribution, so the wave stops with its error.
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                if dst < 8 {
                    return Err(format!("{offset:#x}: write to a resource SGPR"));
                }
                let value = match src0 {
                    CmpSrc::Vgpr(reg) => read_vgpr(&lanes[0], reg, offset)?,
                    CmpSrc::Sgpr(reg) => sgpr[usize::from(reg)]
                        .ok_or_else(|| format!("{offset:#x}: uninitialized s{reg}"))?,
                    CmpSrc::Vcc => {
                        sgpr[106].ok_or_else(|| format!("{offset:#x}: uninitialized vcc_lo"))?
                    }
                    CmpSrc::Imm(value) => value,
                };
                sgpr[usize::from(dst)] = Some(value);
                Ok(None)
            }
            Insn::SUnary(opcode, dst, src) => {
                if dst < 8 {
                    Err(format!("{offset:#x}: write to a resource SGPR"))
                } else {
                    read_s(&sgpr, src).map(|value| {
                        let (result, flag) = scalar_unary(opcode, value);
                        sgpr[dst as usize] = Some(result);
                        if let Some(flag) = flag {
                            scc = Some(flag);
                        }
                        None
                    })
                }
            }
            Insn::SSaveExec(opcode, dst, src) => {
                if dst < 8 {
                    Err(format!("{offset:#x}: write to a resource SGPR"))
                } else {
                    let exec_lo = sgpr[EXEC_LO]
                        .ok_or_else(|| format!("{offset:#x}: uninitialized exec_lo"))?;
                    read_s(&sgpr, src).map(|value| {
                        // Guide 12.3, printed pages 120-122: the ten SAVEEXEC
                        // forms write the previous EXEC_LO to the destination
                        // and then update EXEC_LO; the two WREXEC forms update
                        // EXEC_LO first and write the new value. The mask does
                        // not affect scalar execution, so the form runs even
                        // when EXEC_LO is zero.
                        let updated = saveexec_mask(opcode, value, exec_lo);
                        let destination = if opcode <= 69 { exec_lo } else { updated };
                        sgpr[dst as usize] = Some(destination);
                        sgpr[EXEC_LO] = Some(updated);
                        scc = Some(updated != 0);
                        None
                    })
                }
            }
            Insn::SLoad {
                dst,
                dwords,
                offset,
            } => {
                if dst < 8 {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: scalar load into a resource descriptor"),
                    ));
                }
                for index in 0..usize::from(dwords) {
                    let word = offset as usize / 4 + index;
                    let value = buffer.get(word).copied().ok_or_else(|| {
                        format!("{offset:#x}: scalar load outside the input buffer")
                    })?;
                    sgpr[usize::from(dst) + index] = Some(value);
                }
                Ok(None)
            }
            Insn::WaitScalar => {
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    if let Some((dst, words)) = lane.pending_ds.take() {
                        for (component, word) in words.into_iter().enumerate() {
                            if let Some(word) = word {
                                lane.vgpr[usize::from(dst) + component] = Some(word);
                            }
                        }
                    }
                }
                Ok(None)
            }
            Insn::SMov(dst, src) => {
                if dst < 8 {
                    Err(format!("{offset:#x}: write to a resource SGPR"))
                } else {
                    read_s(&sgpr, src).map(|value| {
                        sgpr[dst as usize] = Some(value);
                        if dst == 106 {
                            vcc_lane_derived = false;
                        }
                        None
                    })
                }
            }
            Insn::SCmp(opcode, a, b) => read_s(&sgpr, a).and_then(|a| {
                read_s(&sgpr, b).map(|b| {
                    scc = Some(scalar_compare(opcode, a, b));
                    None
                })
            }),
            Insn::SBitCmp(opcode, src0, src1) => {
                let lo = sgpr[usize::from(src0)]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let hi = if opcode >= 14 {
                    sgpr[usize::from(src0) + 1]
                        .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?
                } else {
                    0
                };
                let index = sgpr[usize::from(src1)]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let word = if opcode >= 14 && (index % 64) >= 32 {
                    hi
                } else {
                    lo
                };
                let bit_is_one = (word / (1u32 << (index % 32))) % 2 == 1;
                scc = Some(bit_is_one == (opcode % 2 == 1));
                Ok(None)
            }
            Insn::SCmp64(opcode, src0, src1) => {
                let l0 = sgpr[usize::from(src0)]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let l1 = sgpr[usize::from(src0) + 1]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let r0 = sgpr[usize::from(src1)]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let r1 = sgpr[usize::from(src1) + 1]
                    .ok_or_else(|| format!("{offset:#x}: uninitialized SGPR"))?;
                let equal = l0 == r0 && l1 == r1;
                scc = Some(if opcode == 19 { !equal } else { equal });
                Ok(None)
            }
            Insn::SImm(opcode, dst, simm16) => {
                scalar_immediate(&mut sgpr, &mut scc, (opcode, dst, simm16), offset).map(|()| None)
            }
            Insn::SAlu(opcode, dst, a, b) => {
                scalar_alu(&mut sgpr, &mut scc, (opcode, dst, a, b), offset).map(|()| None)
            }
            Insn::BranchScc0(target) => {
                if mask_scc && target <= offset && !loop_has_countdown(program, target, offset) {
                    return Err(format!(
                        "{offset:#x}: runtime loop termination is not provable in the structured subset"
                    ));
                }
                if mask_scc && target > offset && !contains_backward_branch(program, offset, target)
                {
                    runtime_branches.push(offset);
                    let live = lanes.iter().find(|lane| lane.error.is_none()).unwrap();
                    check_runtime_region(
                        program,
                        pc,
                        target,
                        live,
                        &sgpr,
                        if runtime_exec {
                            u32::MAX
                        } else {
                            execution_mask
                        },
                        offset,
                        true,
                    )?;
                }
                scc.ok_or_else(|| format!("{offset:#x}: uninitialized SCC"))
                    .and_then(|condition| {
                        if condition {
                            Ok(None)
                        } else {
                            index_of(program, target, offset).map(Some)
                        }
                    })
            }
            Insn::BranchMask {
                target,
                register,
                nonzero,
            } => {
                let takes = |mask| (mask != 0) == nonzero;
                if (register == 106 && vcc_lane_derived) || (register == EXEC_LO && runtime_exec) {
                    let checked = if target > offset
                        && !contains_backward_branch(program, offset, target)
                        && !inside_backward_loop(program, offset)
                    {
                        runtime_branches.push(offset);
                        let live = lanes.iter().find(|lane| lane.error.is_none()).unwrap();
                        check_runtime_region(
                            program,
                            pc,
                            target,
                            live,
                            &sgpr,
                            if runtime_exec {
                                u32::MAX
                            } else {
                                execution_mask
                            },
                            offset,
                            false,
                        )
                    } else {
                        Ok(())
                    };
                    checked.and_then(|()| {
                        if takes(sgpr[register].unwrap()) {
                            index_of(program, target, offset).map(Some)
                        } else {
                            Ok(None)
                        }
                    })
                } else {
                    sgpr[register]
                        .ok_or_else(|| format!("{offset:#x}: uninitialized mask"))
                        .and_then(|mask| {
                            if takes(mask) {
                                index_of(program, target, offset).map(Some)
                            } else {
                                Ok(None)
                            }
                        })
                }
            }
            Insn::Branch(target) => index_of(program, target, offset).map(Some),
            Insn::Barrier => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share barrier"),
                    ));
                }
                Ok(None)
            }
            Insn::Ds(shape, a, x, y, off0, off1) => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share instruction"),
                    ));
                }
                let access = |address: u64| -> Result<Option<usize>, String> {
                    if address & 3 != 0 {
                        return Err(format!("{offset:#x}: misaligned data-share address"));
                    }
                    Ok((address < 1024).then_some((address / 4) as usize))
                };
                let mut writes = [false; 256];
                let write = |lds: &mut [u32; 256], writes: &mut [bool; 256], address, value| {
                    if let Some(index) = access(address)? {
                        if std::mem::replace(&mut writes[index], true) {
                            return Err(format!(
                                "{offset:#x}: overlapping ordinary data-share writes"
                            ));
                        }
                        lds[index] = value;
                    }
                    Ok(())
                };
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    if matches!(shape, 2 | 3 | 5) {
                        if lane.pending_ds.is_some() {
                            lane.error =
                                Some(format!("{offset:#x}: overlapping data-share return"));
                            continue;
                        }
                        let destinations = if shape == 3 {
                            [Some(x), x.checked_add(1)]
                        } else {
                            [Some(x), None]
                        };
                        let invalid = destinations.into_iter().flatten().find_map(|dst| {
                            check_destination(dst, lane.pending_read, lane.pending_ds, offset).err()
                        });
                        if let Some(error) = invalid {
                            lane.error = Some(error);
                            continue;
                        }
                    }
                    let vgpr = |reg: u8| read_vgpr(lane, reg, offset);
                    let base = match vgpr(a) {
                        Ok(v) => v,
                        Err(e) => {
                            lane.error = Some(e);
                            continue;
                        }
                    };
                    match shape {
                        0 | 4 => {
                            let value = match vgpr(x) {
                                Ok(v) => v,
                                Err(e) => {
                                    lane.error = Some(e);
                                    continue;
                                }
                            };
                            let at = u64::from(base.wrapping_add(u32::from(off0)));
                            if shape == 0 {
                                if let Err(error) = write(&mut lds, &mut writes, at, value) {
                                    lane.error = Some(error);
                                }
                            } else {
                                match access(at) {
                                    Ok(Some(i)) => lds[i] = lds[i].wrapping_add(value),
                                    Ok(None) => {}
                                    Err(e) => lane.error = Some(e),
                                }
                            }
                        }
                        1 => {
                            let v0 = match vgpr(x) {
                                Ok(v) => v,
                                Err(e) => {
                                    lane.error = Some(e);
                                    continue;
                                }
                            };
                            let first = u64::from(base) + u64::from(off0);
                            let second = u64::from(base) + u64::from(off1);
                            // Equal offsets issue only one access and use DATA0.
                            let v1 = if first == second {
                                v0
                            } else {
                                match vgpr(y) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        lane.error = Some(e);
                                        continue;
                                    }
                                }
                            };
                            if let Err(e) = write(&mut lds, &mut writes, first, v0) {
                                lane.error = Some(e);
                                continue;
                            }
                            if first != second
                                && let Err(e) = write(&mut lds, &mut writes, second, v1)
                            {
                                lane.error = Some(e);
                            }
                        }
                        2 | 3 | 5 => {
                            let at = if shape == 3 {
                                u64::from(base) + u64::from(off0)
                            } else {
                                u64::from(base.wrapping_add(u32::from(off0)))
                            };
                            let read = |at| match access(at) {
                                Ok(Some(i)) => Ok(lds[i]),
                                Ok(None) => Ok(0),
                                Err(e) => Err(e),
                            };
                            match shape {
                                5 => {
                                    let add = match vgpr(y) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            lane.error = Some(e);
                                            continue;
                                        }
                                    };
                                    match access(at) {
                                        Ok(Some(i)) => {
                                            let old = lds[i];
                                            lds[i] = old.wrapping_add(add);
                                            lane.vgpr[x as usize] = None;
                                            lane.pending_ds =
                                                Some((x, [Some(old), None, None, None]));
                                        }
                                        Ok(None) => {
                                            lane.vgpr[x as usize] = None;
                                            lane.pending_ds =
                                                Some((x, [Some(0), None, None, None]));
                                        }
                                        Err(e) => lane.error = Some(e),
                                    }
                                }
                                2 => match read(at) {
                                    Ok(v) => {
                                        lane.vgpr[x as usize] = None;
                                        lane.pending_ds = Some((x, [Some(v), None, None, None]));
                                    }
                                    Err(e) => lane.error = Some(e),
                                },
                                _ => {
                                    let second_at = u64::from(base) + u64::from(off1);
                                    let first = read(at);
                                    let second = if at == second_at {
                                        first.clone()
                                    } else {
                                        read(second_at)
                                    };
                                    match (first, second) {
                                        (Ok(v0), Ok(v1)) => {
                                            lane.vgpr[x as usize] = None;
                                            lane.vgpr[(x as usize) + 1] = None;
                                            lane.pending_ds =
                                                Some((x, [Some(v0), Some(v1), None, None]));
                                        }
                                        (Err(e), _) | (_, Err(e)) => lane.error = Some(e),
                                    }
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::DsWide {
                addr,
                data,
                byte_offset,
                words,
                load,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a wide data-share instruction"),
                    ));
                }
                let mut occupied = [false; 256];
                let count = usize::from(words);
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    let base = u64::from(read_vgpr(lane, addr, offset)?) + u64::from(byte_offset);
                    if !base.is_multiple_of(4) {
                        return Err(format!("{offset:#x}: misaligned wide data-share access"));
                    }
                    let start = usize::try_from(base / 4).unwrap();
                    let slots = start..start + count;
                    if start < lds.len() && slots.end > lds.len() {
                        return Err(format!(
                            "{offset:#x}: wide data-share access crosses the LDS allocation"
                        ));
                    }
                    if load {
                        if lane.pending_ds.is_some() {
                            return Err(format!("{offset:#x}: overlapping data-share return"));
                        }
                        let mut returned = [None; 4];
                        for (component, word) in returned[..count].iter_mut().enumerate() {
                            let dst = data + component as u8;
                            check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
                            *word = Some(lds.get(start + component).copied().unwrap_or(0));
                        }
                        let first = usize::from(data);
                        lane.vgpr[first..first + count].fill(None);
                        lane.pending_ds = Some((data, returned));
                    } else {
                        let mut source = [0; 4];
                        for (component, word) in source[..count].iter_mut().enumerate() {
                            *word = read_vgpr(lane, data + component as u8, offset)?;
                        }
                        if let Some(written) = occupied.get_mut(slots.clone()) {
                            if written.iter().any(|&value| value) {
                                return Err(format!(
                                    "{offset:#x}: overlapping wide data-share writes"
                                ));
                            }
                            written.fill(true);
                            lds[slots].copy_from_slice(&source[..count]);
                        }
                    }
                }
                Ok(None)
            }
            Insn::DsQwordPair {
                addr,
                data,
                second_input,
                byte_offsets,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on paired qwords"),
                    ));
                }
                let mut occupied = [false; 256];
                let equal = byte_offsets[0] == byte_offsets[1];
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    let address = u64::from(read_vgpr(lane, addr, offset)?);
                    let words_at = |difference: u32| -> Result<std::ops::Range<usize>, String> {
                        let target = address + u64::from(difference);
                        if !target.is_multiple_of(4) {
                            return Err(format!("{offset:#x}: misaligned data-share qword"));
                        }
                        let first = (target / 4) as usize;
                        if first == lds.len() - 1 {
                            return Err(format!(
                                "{offset:#x}: data-share qword crosses the LDS allocation"
                            ));
                        }
                        Ok(first..first + 2)
                    };
                    let low = words_at(byte_offsets[0])?;
                    let high = words_at(byte_offsets[1])?;
                    if let Some(second) = second_input {
                        let mut stores = [(data, low), (second, high)].into_iter().take(if equal {
                            1
                        } else {
                            2
                        });
                        for (source, range) in &mut stores {
                            let words = [
                                read_vgpr(lane, source, offset)?,
                                read_vgpr(lane, source + 1, offset)?,
                            ];
                            if let Some(previous) = occupied.get_mut(range.clone()) {
                                if previous.iter().any(|&used| used) {
                                    return Err(format!(
                                        "{offset:#x}: overlapping writes to a data-share qword"
                                    ));
                                }
                                previous.fill(true);
                                lds[range].copy_from_slice(&words);
                            }
                        }
                    } else {
                        if lane.pending_ds.is_some() {
                            return Err(format!("{offset:#x}: overlapping data-share return"));
                        }
                        for component in 0..4 {
                            check_destination(
                                data + component,
                                lane.pending_read,
                                lane.pending_ds,
                                offset,
                            )?;
                        }
                        let first = lds.get(low).unwrap_or(&[0; 2]);
                        let last = if equal {
                            first
                        } else {
                            lds.get(high).unwrap_or(&[0; 2])
                        };
                        let values = [first[0], first[1], last[0], last[1]].map(Some);
                        lane.vgpr[usize::from(data)..usize::from(data) + 4].fill(None);
                        lane.pending_ds = Some((data, values));
                    }
                }
                Ok(None)
            }
            Insn::DsExchangePair {
                addr,
                dst,
                input,
                byte_offsets,
            } => {
                if execution_mask != u32::MAX || byte_offsets[0] == byte_offsets[1] {
                    return Err(wave_error(
                        &mut lanes,
                        format!(
                            "{offset:#x}: pair exchange requires full EXEC and distinct addresses"
                        ),
                    ));
                }
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    let exchange = (|| {
                        if lane.pending_ds.is_some() {
                            return Err(format!("{offset:#x}: overlapping data-share return"));
                        }
                        check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
                        check_destination(dst + 1, lane.pending_read, lane.pending_ds, offset)?;
                        let base = read_vgpr(lane, addr, offset)?;
                        let original =
                            byte_offsets.map(|difference| u64::from(base) + u64::from(difference));
                        if original.iter().any(|at| at % 4 != 0) {
                            return Err(format!(
                                "{offset:#x}: misaligned data-share exchange address"
                            ));
                        }
                        let replacement = [
                            read_vgpr(lane, input[0], offset)?,
                            read_vgpr(lane, input[1], offset)?,
                        ];
                        let mut prior = [0; 2];
                        for (component, (&at, new)) in original.iter().zip(replacement).enumerate()
                        {
                            if let Some(word) = lds.get_mut((at / 4) as usize) {
                                prior[component] = std::mem::replace(word, new);
                            }
                        }
                        Ok(prior)
                    })();
                    match exchange {
                        Ok([low, high]) => {
                            lane.vgpr[usize::from(dst)] = None;
                            lane.vgpr[usize::from(dst) + 1] = None;
                            lane.pending_ds = Some((dst, [Some(low), Some(high), None, None]));
                        }
                        Err(error) => lane.error = Some(error),
                    }
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::DsAtomic32 {
                addr,
                data,
                extra,
                dst,
                offset: immediate,
                opcode,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share instruction"),
                    ));
                }
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    if let Some(dst) = dst {
                        if lane.pending_ds.is_some() {
                            return Err(format!("{offset:#x}: overlapping data-share return"));
                        }
                        check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
                    }
                    let address = u64::from(read_vgpr(lane, addr, offset)?) + u64::from(immediate);
                    let operand = read_vgpr(lane, data, offset)?;
                    let second = extra.map(|reg| read_vgpr(lane, reg, offset)).transpose()?;
                    if address & 3 != 0 {
                        return Err(format!("{offset:#x}: misaligned data-share address"));
                    }
                    let old = if address < 1024 {
                        let word = &mut lds[(address / 4) as usize];
                        let old = *word;
                        *word = match opcode {
                            21 | 85 => {
                                let lhs = f32::from_bits(old);
                                let rhs = f32::from_bits(operand);
                                if lhs.is_nan() {
                                    old | (1 << 22)
                                } else if rhs.is_nan() {
                                    operand | (1 << 22)
                                } else {
                                    let sum = lhs + rhs;
                                    if sum.is_nan() {
                                        0xffc0_0000
                                    } else {
                                        sum.to_bits()
                                    }
                                }
                            }
                            9 | 41 => old & operand,
                            10 | 42 => old | operand,
                            11 | 43 => old ^ operand,
                            5..=8 | 37..=40 => ds_minmax_word(opcode, old, operand)
                                .expect("only min/max opcodes reach this branch"),
                            1..=4 | 33..=36 => ds_arithmetic_word(opcode, old, operand)
                                .expect("only arithmetic opcodes reach this branch"),
                            12 | 44 => {
                                (old & !operand) | second.expect("MSKOR has a second source")
                            }
                            16 | 48 if old == operand => second.expect("CMPST has a replacement"),
                            16 | 48 => old,
                            17 | 49 if f32::from_bits(old) == f32::from_bits(operand) => {
                                second.expect("CMPST F32 has a replacement")
                            }
                            17 | 49 => old,
                            45 => operand,
                            _ => unreachable!("only DS dword atomics decode here"),
                        };
                        old
                    } else {
                        0
                    };
                    if let Some(dst) = dst {
                        lane.vgpr[usize::from(dst)] = None;
                        lane.pending_ds = Some((dst, [Some(old), None, None, None]));
                    }
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::DsPermute { .. } | Insn::DsSwizzle { .. } if execution_mask == 0 => Ok(None),
            Insn::DsPermute { dst, .. } | Insn::DsSwizzle { dst, .. } => {
                let (address, data, immediate, scatter) = match insn {
                    Insn::DsPermute {
                        addr,
                        data,
                        immediate,
                        scatter,
                        ..
                    } => (Some(addr), data, immediate, scatter),
                    Insn::DsSwizzle { data, pattern, .. } => (None, data, pattern, false),
                    _ => unreachable!(),
                };
                let mut sends = [None; 32];
                for (index, lane) in lanes.iter().enumerate() {
                    if (execution_mask & (1 << index)) == 0 {
                        continue;
                    }
                    let chosen = if let Some(addr) = address {
                        let raw = read_vgpr(lane, addr, offset)?;
                        // Only the low seven bits can survive the Wave32 reduction.
                        let reduced = (raw as u8).wrapping_add(immediate as u8) & 127;
                        usize::from(reduced / 4)
                    } else {
                        swizzle_lane(immediate, index)
                    };
                    sends[index] = Some((chosen, read_vgpr(lane, data, offset)?));
                }
                for (index, lane) in lanes.iter_mut().enumerate() {
                    if lane.pending_ds.is_some() {
                        return Err(format!("{offset:#x}: overlapping data-share return"));
                    }
                    check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
                    let value = match sends[index] {
                        None => read_vgpr(lane, dst, offset)?,
                        Some(_) if scatter => sends
                            .iter()
                            .rev()
                            .flatten()
                            .find(|(target, _)| *target == index)
                            .map_or(0, |(_, payload)| *payload),
                        Some((selected, _)) => sends[selected].map_or(0, |(_, payload)| payload),
                    };
                    lane.vgpr[usize::from(dst)] = None;
                    lane.pending_ds = Some((dst, [Some(value), None, None, None]));
                }
                Ok(None)
            }
            Insn::DsAddTid {
                data,
                immediate,
                load,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share instruction"),
                    ));
                }
                let raw = sgpr[M0]
                    .filter(|_| !scalar_dynamic[M0])
                    .ok_or_else(|| format!("{offset:#x}: ADDTID M0 must be statically known"))?;
                let [low, high, _, _] = raw.to_le_bytes();
                let base_bytes = u16::from_le_bytes([low, high]);
                if base_bytes % 4 != 0 || immediate % 4 != 0 {
                    return Err(format!("{offset:#x}: misaligned ADDTID address"));
                }
                let first = usize::from(base_bytes / 4) + usize::from(immediate / 4);
                let words = lds.get_mut(first..first + 32).ok_or_else(|| {
                    format!("{offset:#x}: ADDTID address exceeds the Wave32 LDS allocation")
                })?;
                for (lane, word) in lanes.iter_mut().zip(words) {
                    if lane.error.is_some() {
                        continue;
                    }
                    if load {
                        if lane.pending_ds.is_some() {
                            return Err(format!("{offset:#x}: overlapping data-share return"));
                        }
                        check_destination(data, lane.pending_read, lane.pending_ds, offset)?;
                        lane.vgpr[usize::from(data)] = None;
                        lane.pending_ds = Some((data, [Some(*word), None, None, None]));
                    } else {
                        *word = read_vgpr(lane, data, offset)?;
                    }
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::DsWriteNarrow {
                addr,
                data,
                offset: immediate,
                bytes,
                source_hi,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share instruction"),
                    ));
                }
                let mut occupied = [false; 1024];
                for lane in lanes.iter().filter(|lane| lane.error.is_none()) {
                    let address = u64::from(read_vgpr(lane, addr, offset)?) + u64::from(immediate);
                    let value = read_vgpr(lane, data, offset)?;
                    if bytes == 2 && address & 1 != 0 {
                        return Err(format!("{offset:#x}: misaligned data-share halfword store"));
                    }
                    if address + u64::from(bytes) > 1024 {
                        continue;
                    }
                    let address = address as usize;
                    let count = usize::from(bytes);
                    let written = &mut occupied[address..address + count];
                    if written.iter().any(|&byte| byte) {
                        return Err(format!("{offset:#x}: overlapping data-share store bytes"));
                    }
                    written.fill(true);
                    let word = &mut lds[address / 4];
                    let mut contents = word.to_le_bytes();
                    let byte = address % 4;
                    let start = if source_hi { 2 } else { 0 };
                    contents[byte..byte + count]
                        .copy_from_slice(&value.to_le_bytes()[start..start + count]);
                    *word = u32::from_le_bytes(contents);
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::DsNarrow {
                addr,
                dst,
                offset: immediate,
                opcode,
            } => {
                if execution_mask != u32::MAX {
                    return Err(wave_error(
                        &mut lanes,
                        format!("{offset:#x}: incomplete EXEC on a data-share instruction"),
                    ));
                }
                for lane in lanes.iter_mut().filter(|lane| lane.error.is_none()) {
                    if lane.pending_ds.is_some() {
                        return Err(format!("{offset:#x}: overlapping data-share return"));
                    }
                    check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
                    let address = u64::from(read_vgpr(lane, addr, offset)?) + u64::from(immediate);
                    let halfword = matches!(opcode, 59 | 60 | 166 | 167);
                    if halfword && address & 1 != 0 {
                        return Err(format!("{offset:#x}: misaligned data-share halfword"));
                    }
                    let width = u64::from(halfword) + 1;
                    let value = if address <= 1024u64 - width {
                        let address = address as usize;
                        let word = lds[address / 4].to_le_bytes();
                        let byte = address % 4;
                        match opcode {
                            57 | 164 | 165 => i32::from(i8::from_ne_bytes([word[byte]])) as u32,
                            58 | 162 | 163 => u32::from(word[byte]),
                            59 => {
                                i32::from(i16::from_le_bytes([word[byte], word[byte + 1]])) as u32
                            }
                            60 | 166 | 167 => {
                                u32::from(u16::from_le_bytes([word[byte], word[byte + 1]]))
                            }
                            _ => unreachable!("only narrow LDS opcodes decode"),
                        }
                    } else {
                        0
                    };
                    let value = if opcode >= 162 {
                        let mut destination = read_vgpr(lane, dst, offset)?.to_le_bytes();
                        let halfword_start = usize::from(opcode & 1) * 2;
                        destination[halfword_start..halfword_start + 2]
                            .copy_from_slice(&(value as u16).to_le_bytes());
                        u32::from_le_bytes(destination)
                    } else {
                        value
                    };
                    lane.vgpr[usize::from(dst)] = None;
                    lane.pending_ds = Some((dst, [Some(value), None, None, None]));
                }
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                Ok(None)
            }
            Insn::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                image_get_resinfo(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    (dst, coord, resource, dmask),
                    offset,
                )
                .map(|()| None)
            }
            Insn::ImageStore {
                data,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                if image_words.is_none() {
                    image_words = Some(buffer.to_vec());
                }
                image_store(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    image_words.as_mut().expect("image overlay initialized"),
                    (data, coord, resource, dmask, explicit_mip),
                    offset,
                )
                .map(|()| None)
            }
            Insn::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                explicit_mip,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                image_load(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    image_words.as_deref().unwrap_or(buffer),
                    (dst, coord, resource, dmask, explicit_mip),
                    offset,
                )
                .map(|()| None)
            }
            Insn::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                image_gather4(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    buffer,
                    (dst, coord, resource, sampler, dmask),
                    offset,
                )
                .map(|()| None)
            }
            Insn::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                image_sample_d(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    buffer,
                    (dst, coord, resource, sampler, dmask),
                    offset,
                )
                .map(|()| None)
            }
            Insn::ImageSample {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                explicit_lod,
                biased,
            } => {
                if let Some(error) = first_error(&lanes) {
                    return Err(error);
                }
                image_sample(
                    &mut lanes,
                    &sgpr,
                    execution_mask,
                    buffer,
                    (dst, coord, resource, sampler, dmask, explicit_lod, biased),
                    offset,
                )
                .map(|()| None)
            }
            _ => {
                for (lane_index, lane) in lanes.iter_mut().enumerate() {
                    if lane.error.is_none()
                        && let Err(error) = lane_step(
                            lane,
                            &sgpr,
                            execution_mask,
                            runtime_exec,
                            insn,
                            offset,
                            lane_index,
                            wave_start,
                            buffer,
                            memory,
                            normal_writes,
                            atomic_writes,
                        )
                    {
                        lane.error = Some(error);
                    }
                }
                Ok(None)
            }
        };
        match scalar {
            Ok(Some(next)) => {
                if next <= pc
                    && runtime_branches
                        .iter()
                        .any(|branch| (program[next].0..=offset).contains(branch))
                {
                    return Err(format!(
                        "{offset:#x}: loop body contains a run-time branch region"
                    ));
                }
                pc = next;
            }
            Ok(None) => pc += 1,
            Err(error) => return Err(wave_error(&mut lanes, error)),
        }
    }
    Err(first_error(&lanes).unwrap_or_else(|| "stream ended without s_endpgm".to_string()))
}

/// The consecutive SGPRs of a validated image descriptor.
fn resource_words(
    sgpr: &[Option<u32>; 128],
    base: u8,
    count: usize,
    offset: usize,
) -> Result<Vec<u32>, String> {
    (0..count)
        .map(|index| {
            sgpr[usize::from(base) + index]
                .ok_or_else(|| format!("{offset:#x}: uninitialized descriptor SGPR"))
        })
        .collect()
}

/// Independent nearest-neighbor, clamp-to-edge RGBA8 sample: the coordinate is
/// clamped to [0,1], scaled by the mip dimensions and truncated toward zero to
/// the texel index (the host reference floors a binary64 product instead, so the
/// two oracles do not share the coordinate arithmetic).
fn sample_texel(
    wave: &[u32],
    base: usize,
    width: usize,
    height: usize,
    mip: u32,
    u_bits: u32,
    v_bits: u32,
) -> Result<[u8; 4], String> {
    let u = f32::from_bits(u_bits).clamp(0.0, 1.0);
    let v = f32::from_bits(v_bits).clamp(0.0, 1.0);
    let w = width >> mip;
    let h = height >> mip;
    let x = ((u * w as f32) as usize).min(w - 1);
    let y = ((v * h as f32) as usize).min(h - 1);
    let mut offset = base / 4;
    for level in 0..mip {
        offset += (width >> level) * (height >> level);
    }
    let word = wave
        .get(offset + y * w + x)
        .ok_or_else(|| "texture data outside the input buffer".to_string())?;
    Ok(word.to_le_bytes())
}

/// Validate the independent interpreter's bounded linear RGBA8 2D resource
/// descriptor and return `(width, height, base word, mip count)`.
fn image_resource(
    sgpr: &[Option<u32>; 128],
    resource: u8,
    offset: usize,
) -> Result<(usize, usize, usize, u32), String> {
    let r = resource_words(sgpr, resource, 8, offset)?;
    if r[4..].iter().any(|&word| word != 0) {
        return Err(format!(
            "{offset:#x}: nonzero 256-bit resource extension words"
        ));
    }
    let ty = (r[3] >> 28) & 0xf;
    let format = (r[1] >> 20) & 0x1ff;
    let width1 = (r[1] >> 30) | ((r[2] & 0x3fff) << 2);
    let height1 = (r[2] >> 14) & 0xffff;
    if width1 & 0xc000 != 0 || height1 & 0xc000 != 0 {
        return Err(format!(
            "{offset:#x}: resource width or height sets a reserved high bit"
        ));
    }
    if ty != 9 {
        return Err(format!(
            "{offset:#x}: resource descriptor is not a 2D image"
        ));
    }
    if format != 56 {
        return Err(format!(
            "{offset:#x}: resource descriptor is not RGBA8 unorm"
        ));
    }
    if (r[3] >> 20) & 0x1f != 0 {
        return Err(format!("{offset:#x}: resource swizzle mode is not linear"));
    }
    if (r[1] >> 8) & 0xfff != 0 {
        return Err(format!("{offset:#x}: resource minimum LOD is nonzero"));
    }
    let base_level = (r[3] >> 12) & 0xf;
    let last_level = (r[3] >> 16) & 0xf;
    if last_level < base_level {
        return Err(format!(
            "{offset:#x}: resource last level is below base level"
        ));
    }
    if (r[2] >> 31) & 1 != 1 || (r[3] & 0xfff) != 0xfac || base_level != 0 {
        return Err(format!(
            "{offset:#x}: unsupported resource level or channel select"
        ));
    }
    let base = ((r[0] as u64) | (u64::from(r[1] & 0xff) << 32)) << 8;
    Ok((
        width1 as usize + 1,
        height1 as usize + 1,
        base as usize / 4,
        last_level - base_level + 1,
    ))
}

/// Execute one resource-information query for the whole wave. The bounded
/// contract writes zero in every result lane whose mip selector is outside the
/// descriptor; valid 2D queries have depth one.
fn image_get_resinfo(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    (dst, coord, resource, dmask): (u8, u8, u8, u8),
    offset: usize,
) -> Result<(), String> {
    if dmask != 0xf {
        return Err(format!(
            "{offset:#x}: resource-information query requires dmask:0xf"
        ));
    }
    if dst > 252 {
        return Err(format!(
            "{offset:#x}: resource-information destination span exceeds the register file"
        ));
    }
    let (width, height, _base, mips) = image_resource(sgpr, resource, offset)?;
    let mut writes = Vec::new();
    for (lane_index, lane) in lanes.iter().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let mip = read_vgpr(lane, coord, offset)?;
        let valid = mip < mips;
        let level_width = if valid {
            (width >> mip).max(1) as u32
        } else {
            0
        };
        let level_height = if valid {
            (height >> mip).max(1) as u32
        } else {
            0
        };
        let values = [
            level_width,
            level_height,
            u32::from(valid),
            if valid { mips } else { 0 },
        ];
        for (component, value) in values.into_iter().enumerate() {
            writes.push((lane_index, dst + component as u8, value));
        }
    }
    for (lane_index, slot, value) in writes {
        let lane = &mut lanes[lane_index];
        check_destination(slot, lane.pending_read, lane.pending_ds, offset)?;
        lane.vgpr[usize::from(slot)] = Some(value);
    }
    Ok(())
}

/// Independent integer texel fetch. The source words index texels directly:
/// negative two's-complement bit patterns are large unsigned coordinates and
/// every out-of-range coordinate or mip deterministically reads zero. The
/// calculation deliberately uses mip-extent arithmetic rather than sharing the
/// production reference's byte-slice helper.
#[allow(clippy::too_many_arguments)]
fn load_texel(
    wave: &[u32],
    base_word: usize,
    width: usize,
    height: usize,
    mips: u32,
    mip: u32,
    x: u32,
    y: u32,
) -> Result<Option<[u8; 4]>, String> {
    if mip >= mips {
        return Ok(None);
    }
    let w = (width >> mip).max(1);
    let h = (height >> mip).max(1);
    if x as usize >= w || y as usize >= h {
        return Ok(None);
    }
    let mut offset = base_word;
    for level in 0..mip {
        offset += (width >> level).max(1) * (height >> level).max(1);
    }
    let word = wave
        .get(offset + y as usize * w + x as usize)
        .ok_or_else(|| "texture data outside the input buffer".to_string())?;
    Ok(Some(word.to_le_bytes()))
}

/// Execute one MIMG integer-coordinate image load for the whole wave.
fn image_load(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    buffer: &[u32],
    (dst, coord, resource, dmask, explicit_mip): (u8, u8, u8, u8, bool),
    offset: usize,
) -> Result<(), String> {
    let (width, height, base, mips) = image_resource(sgpr, resource, offset)?;
    if lanes.iter().any(|lane| lane.pending_write) {
        return Err(format!("{offset:#x}: image load before the store wait"));
    }
    for (lane_index, lane) in lanes.iter_mut().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let x = read_vgpr(lane, coord, offset)?;
        let y = read_vgpr(lane, coord + 1, offset)?;
        let mip = if explicit_mip {
            read_vgpr(lane, coord + 2, offset)?
        } else {
            0
        };
        let texel = load_texel(buffer, base, width, height, mips, mip, x, y)?;
        let mut slot = dst;
        for component in 0..4u8 {
            if dmask & (1 << component) == 0 {
                continue;
            }
            check_destination(slot, lane.pending_read, lane.pending_ds, offset)?;
            lane.vgpr[usize::from(slot)] = Some(texel.map_or(0, |texel| {
                (f32::from(texel[usize::from(component)]) / 255.0).to_bits()
            }));
            slot += 1;
        }
    }
    Ok(())
}

/// Execute one typed RGBA8 image store for the whole wave. The input floats
/// are clamped, scaled by 255 and rounded to nearest-even. Out-of-range lanes
/// and non-finite data are hard failures rather than dropped writes.
fn image_store(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    words: &mut [u32],
    (data, coord, resource, dmask, explicit_mip): (u8, u8, u8, u8, bool),
    offset: usize,
) -> Result<(), String> {
    let (width, height, base, mips) = image_resource(sgpr, resource, offset)?;
    let mut pending = Vec::new();
    for (lane_index, lane) in lanes.iter().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let x = read_vgpr(lane, coord, offset)?;
        let y = read_vgpr(lane, coord + 1, offset)?;
        let mip = if explicit_mip {
            read_vgpr(lane, coord + 2, offset)?
        } else {
            0
        };
        if mip >= mips {
            return Err(format!(
                "{offset:#x}: typed image store mip outside the resource"
            ));
        }
        let w = (width >> mip).max(1);
        let h = (height >> mip).max(1);
        if x as usize >= w || y as usize >= h {
            return Err(format!(
                "{offset:#x}: typed image store coordinate outside the resource"
            ));
        }
        let mut texel = [0u8; 4];
        let mut slot = data;
        for component in 0..4u8 {
            if dmask & (1 << component) == 0 {
                continue;
            }
            let bits = read_vgpr(lane, slot, offset)?;
            let value = f32::from_bits(bits);
            if !value.is_finite() {
                return Err(format!("{offset:#x}: typed image store data is non-finite"));
            }
            texel[usize::from(component)] = (value.clamp(0.0, 1.0) * 255.0).round_ties_even() as u8;
            slot += 1;
        }
        pending.push((lane_index, mip, x as usize, y as usize, texel, w));
    }
    for (lane_index, mip, x, y, texel, w) in pending {
        let mut word_index = base;
        for level in 0..mip {
            word_index += (width >> level).max(1) * (height >> level).max(1);
        }
        let index = word_index + y * w + x;
        let word = words
            .get_mut(index)
            .ok_or_else(|| format!("{offset:#x}: texture data outside the input buffer"))?;
        // DMASK controls which source VGPRs are read, not which memory
        // channels survive: the public RDNA 2 text defines a whole-element
        // write with zero fill for components absent from the DMASK stream.
        *word = u32::from_le_bytes(texel);
        lanes[lane_index].pending_write = true;
    }
    Ok(())
}

/// Execute one MIMG image sample for the whole wave, writing one VGPR per
/// DMASK-selected component of each active lane. Descriptor validation follows
/// guide Tables 45 and 46 directly from the SGPR words.
#[allow(clippy::too_many_arguments)]
fn image_sample(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    buffer: &[u32],
    (dst, coord, resource, sampler, dmask, explicit_lod, biased): (u8, u8, u8, u8, u8, bool, bool),
    offset: usize,
) -> Result<(), String> {
    let r = resource_words(sgpr, resource, 8, offset)?;
    if r[4..].iter().any(|&word| word != 0) {
        return Err(format!(
            "{offset:#x}: nonzero 256-bit resource extension words"
        ));
    }
    let ty = (r[3] >> 28) & 0xf;
    let format = (r[1] >> 20) & 0x1ff;
    let width1 = (r[1] >> 30) | ((r[2] & 0x3fff) << 2);
    let height1 = (r[2] >> 14) & 0xffff;
    if width1 & 0xc000 != 0 || height1 & 0xc000 != 0 {
        return Err(format!(
            "{offset:#x}: resource width or height sets a reserved high bit"
        ));
    }
    let width = width1 as usize + 1;
    let height = height1 as usize + 1;
    if ty != 9 {
        return Err(format!(
            "{offset:#x}: resource descriptor is not a 2D image"
        ));
    }
    if format != 56 {
        return Err(format!(
            "{offset:#x}: resource descriptor is not RGBA8 unorm"
        ));
    }
    if (r[3] >> 20) & 0x1f != 0 {
        return Err(format!("{offset:#x}: resource swizzle mode is not linear"));
    }
    if (r[1] >> 8) & 0xfff != 0 {
        return Err(format!("{offset:#x}: resource minimum LOD is nonzero"));
    }
    let base_level = (r[3] >> 12) & 0xf;
    let last_level = (r[3] >> 16) & 0xf;
    if last_level < base_level {
        return Err(format!(
            "{offset:#x}: resource last level is below base level"
        ));
    }
    // Resource level 1, an identity RGBA channel select and base level 0.
    if (r[2] >> 31) & 1 != 1 || (r[3] & 0xfff) != 0xfac || base_level != 0 {
        return Err(format!(
            "{offset:#x}: unsupported resource level or channel select"
        ));
    }
    let s = resource_words(sgpr, sampler, 4, offset)?;
    let clamp = (s[0] & 0x3f) == 0x12 && (s[0] >> 6) & 0x7 == 2;
    let point = ((s[2] >> 20) & 0xf) == 0 && (s[2] >> 24) & 0x3 == 0;
    let mip_filter = (s[2] >> 26) & 0x3 == 1;
    let bias = (s[2] & 0xfff) == 0 && (s[2] >> 12) & 0x3 == 0;
    let min_lod = s[1] & 0xfff;
    let max_lod = (s[1] >> 12) & 0xfff;
    if !clamp || !point || !mip_filter || !bias || min_lod != 0 || max_lod < last_level << 8 {
        return Err(format!(
            "{offset:#x}: sampler is not point filtering with clamp addressing and an explicit mip level"
        ));
    }
    let base = ((r[0] as u64) | (u64::from(r[1] & 0xff) << 32)) << 8;
    let base = base as usize;
    let mips = last_level - base_level + 1;
    if biased {
        let mut uniform_coordinates = None;
        for (lane_index, lane) in lanes.iter().enumerate() {
            if exec & (1 << lane_index) == 0 {
                continue;
            }
            let coordinates = (
                read_vgpr(lane, coord + 1, offset)?,
                read_vgpr(lane, coord + 2, offset)?,
            );
            if let Some(expected) = uniform_coordinates {
                if coordinates != expected {
                    return Err(format!(
                        "{offset:#x}: biased image sample coordinates are not wave-uniform"
                    ));
                }
            } else {
                uniform_coordinates = Some(coordinates);
            }
        }
    }
    for (lane_index, lane) in lanes.iter_mut().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let (u, v) = if biased {
            (
                read_vgpr(lane, coord + 1, offset)?,
                read_vgpr(lane, coord + 2, offset)?,
            )
        } else {
            (
                read_vgpr(lane, coord, offset)?,
                read_vgpr(lane, coord + 1, offset)?,
            )
        };
        let mip = if explicit_lod {
            let lod_bits = if biased {
                read_vgpr(lane, coord, offset)?
            } else {
                read_vgpr(lane, coord + 2, offset)?
            };
            let lod = f32::from_bits(lod_bits);
            if !lod.is_finite() || lod < 0.0 || lod.fract() != 0.0 || lod as u32 >= mips {
                return Err(format!(
                    "{offset:#x}: explicit LOD is not a representable integer mip level"
                ));
            }
            lod as u32
        } else {
            0
        };
        let texel = sample_texel(buffer, base, width, height, mip, u, v)?;
        let mut slot = dst;
        for component in 0..4u8 {
            if dmask & (1 << component) == 0 {
                continue;
            }
            check_destination(slot, lane.pending_read, lane.pending_ds, offset)?;
            lane.vgpr[usize::from(slot)] =
                Some((f32::from(texel[usize::from(component)]) / 255.0).to_bits());
            slot += 1;
        }
    }
    Ok(())
}

/// Execute one explicit-derivative sample. The oracle independently evaluates
/// Xenora's bounded power-of-two maximum-footprint contract with binary32
/// arithmetic and integer exponent inspection.
#[allow(clippy::too_many_arguments)]
fn image_sample_d(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    buffer: &[u32],
    (dst, coord, resource, sampler, dmask): (u8, u8, u8, u8, u8),
    offset: usize,
) -> Result<(), String> {
    let (width, height, base_word, mips) = image_resource(sgpr, resource, offset)?;
    let r = resource_words(sgpr, resource, 8, offset)?;
    let s = resource_words(sgpr, sampler, 4, offset)?;
    let last_level = (r[3] >> 16) & 0xf;
    let clamp = (s[0] & 0x3f) == 0x12 && (s[0] >> 6) & 0x7 == 2;
    let point = ((s[2] >> 20) & 0xf) == 0 && (s[2] >> 24) & 0x3 == 0;
    let mip_filter = (s[2] >> 26) & 0x3 == 1;
    let bias = (s[2] & 0xfff) == 0 && (s[2] >> 12) & 0x3 == 0;
    let min_lod = s[1] & 0xfff;
    let max_lod = (s[1] >> 12) & 0xfff;
    if !clamp || !point || !mip_filter || !bias || min_lod != 0 || max_lod < last_level << 8 {
        return Err(format!(
            "{offset:#x}: sampler is not point filtering with clamp addressing and an explicit mip level"
        ));
    }
    if lanes.iter().any(|lane| lane.pending_write) {
        return Err(format!("{offset:#x}: image sample before the store wait"));
    }
    for (lane_index, lane) in lanes.iter_mut().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let derivatives = [
            read_vgpr(lane, coord, offset)?,
            read_vgpr(lane, coord + 1, offset)?,
            read_vgpr(lane, coord + 2, offset)?,
            read_vgpr(lane, coord + 3, offset)?,
        ];
        if derivatives
            .iter()
            .any(|bits| !f32::from_bits(*bits).is_finite())
        {
            return Err(format!(
                "{offset:#x}: explicit derivative sample has a non-finite derivative"
            ));
        }
        let width_f = width as f32;
        let height_f = height as f32;
        let x0 = f32::from_bits(derivatives[0]).abs() * width_f;
        let y0 = f32::from_bits(derivatives[1]).abs() * height_f;
        let x1 = f32::from_bits(derivatives[2]).abs() * width_f;
        let y1 = f32::from_bits(derivatives[3]).abs() * height_f;
        let footprint = x0.max(y0).max(x1).max(y1).to_bits();
        if footprint & 0x8000_0000 != 0
            || footprint & 0x7f80_0000 == 0x7f80_0000
            || footprint & 0x7fff_ffff == 0
            || footprint & 0x007f_ffff != 0
        {
            return Err(format!(
                "{offset:#x}: derivative footprint is not a positive exact power of two"
            ));
        }
        let exponent = ((footprint >> 23) & 0xff) as i32 - 127;
        let mip = if exponent < 0 { 0 } else { exponent as u32 };
        if mip >= mips {
            return Err(format!(
                "{offset:#x}: derivative-selected mip outside the resource"
            ));
        }
        let texel = sample_texel(
            buffer,
            base_word * 4,
            width,
            height,
            mip,
            read_vgpr(lane, coord + 4, offset)?,
            read_vgpr(lane, coord + 5, offset)?,
        )?;
        let mut slot = dst;
        for component in 0..4u8 {
            if dmask & (1 << component) == 0 {
                continue;
            }
            check_destination(slot, lane.pending_read, lane.pending_ds, offset)?;
            lane.vgpr[usize::from(slot)] =
                Some((f32::from(texel[usize::from(component)]) / 255.0).to_bits());
            slot += 1;
        }
    }
    Ok(())
}

/// Execute one single-component 2x2 gather. The independent oracle uses the
/// documented Metal ordering `(-,+)`, `(+,+)`, `(+,-)`, `(-,-)` and computes
/// each neighbor with its own truncating nearest-sample arithmetic rather than
/// sharing the production byte-slice helper.
#[allow(clippy::too_many_arguments)]
fn image_gather4(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    buffer: &[u32],
    (dst, coord, resource, sampler, dmask): (u8, u8, u8, u8, u8),
    offset: usize,
) -> Result<(), String> {
    let (width, height, base_word, _mips) = image_resource(sgpr, resource, offset)?;
    let s = resource_words(sgpr, sampler, 4, offset)?;
    let r = resource_words(sgpr, resource, 8, offset)?;
    let last_level = (r[3] >> 16) & 0xf;
    let clamp = (s[0] & 0x3f) == 0x12 && (s[0] >> 6) & 0x7 == 2;
    let point = ((s[2] >> 20) & 0xf) == 0 && (s[2] >> 24) & 0x3 == 0;
    let mip_filter = (s[2] >> 26) & 0x3 == 1;
    let bias = (s[2] & 0xfff) == 0 && (s[2] >> 12) & 0x3 == 0;
    let min_lod = s[1] & 0xfff;
    let max_lod = (s[1] >> 12) & 0xfff;
    if !clamp || !point || !mip_filter || !bias || min_lod != 0 || max_lod < last_level << 8 {
        return Err(format!(
            "{offset:#x}: sampler is not point filtering with clamp addressing and an explicit mip level"
        ));
    }
    if lanes.iter().any(|lane| lane.pending_write) {
        return Err(format!("{offset:#x}: image gather before the store wait"));
    }
    let du = 0.5 / width as f32;
    let dv = 0.5 / height as f32;
    let component = usize::try_from(dmask.trailing_zeros()).unwrap();
    for (lane_index, lane) in lanes.iter_mut().enumerate() {
        if exec & (1 << lane_index) == 0 {
            continue;
        }
        let u = f32::from_bits(read_vgpr(lane, coord, offset)?);
        let v = f32::from_bits(read_vgpr(lane, coord + 1, offset)?);
        if !u.is_finite() || !v.is_finite() {
            return Err(format!("{offset:#x}: non-finite gather coordinates"));
        }
        let positions = [
            (u - du, v + dv),
            (u + du, v + dv),
            (u + du, v - dv),
            (u - du, v - dv),
        ];
        for (index, (x, y)) in positions.into_iter().enumerate() {
            let texel = sample_texel(
                buffer,
                base_word * 4,
                width,
                height,
                0,
                x.to_bits(),
                y.to_bits(),
            )?;
            let slot = dst + index as u8;
            check_destination(slot, lane.pending_read, lane.pending_ds, offset)?;
            lane.vgpr[usize::from(slot)] = Some((f32::from(texel[component]) / 255.0).to_bits());
        }
    }
    Ok(())
}

/// Guide 12.7 vector select and carry/borrow, with the Wave32 mask from 3.9.
fn vector_vcc(
    lanes: &mut [Lane],
    sgpr: &[Option<u32>; 128],
    exec: u32,
    (opcode, dst, src0, src1): (u32, u8, CmpSrc, u8),
    offset: usize,
) -> Result<u32, String> {
    if exec == 0 {
        return Ok(0);
    }
    let incoming = sgpr[106].ok_or_else(|| format!("{offset:#x}: uninitialized vcc_lo"))?;
    let mut mask = 0;
    for (index, lane) in lanes.iter_mut().enumerate() {
        if exec != u32::MAX && lane.vgpr[usize::from(dst)].is_none() {
            return Err(format!("{offset:#x}: partial EXEC on uninitialized VGPR"));
        }
        let a = match src0 {
            CmpSrc::Sgpr(reg) => sgpr[usize::from(reg)]
                .ok_or_else(|| format!("{offset:#x}: uninitialized s{reg}"))?,
            CmpSrc::Vcc => incoming,
            CmpSrc::Imm(value) => value,
            CmpSrc::Vgpr(reg) => read_vgpr(lane, reg, offset)?,
        };
        let b = read_vgpr(lane, src1, offset)?;
        let lane_bit = 2_u32.pow(index as u32);
        if exec & lane_bit == 0 {
            continue;
        }
        check_destination(dst, lane.pending_read, lane.pending_ds, offset)?;
        let bit = incoming / lane_bit % 2;
        let (value, flag) = match opcode {
            1 => (if bit == 1 { b } else { a }, false),
            40 => {
                let (sum, overflow) = a.overflowing_add(b);
                let (value, carry) = sum.overflowing_add(bit);
                (value, overflow || carry)
            }
            41 | 42 => {
                let (lhs, rhs) = if opcode == 42 { (b, a) } else { (a, b) };
                let (difference, underflow) = lhs.overflowing_sub(rhs);
                let (value, borrow) = difference.overflowing_sub(bit);
                (value, underflow || borrow)
            }
            _ => unreachable!("not a VCC-reading VOP2 opcode"),
        };
        lane.vgpr[usize::from(dst)] = Some(value);
        if flag {
            mask |= lane_bit;
        }
    }
    Ok(mask)
}

/// One SOPK instruction, per the operation text of guide 12.2. SDST names
/// the destination and, for every form but the two moves, the first source.
fn scalar_immediate(
    sgpr: &mut [Option<u32>; 128],
    scc: &mut Option<bool>,
    (opcode, dst, simm16): (u32, u8, u16),
    offset: usize,
) -> Result<(), String> {
    let d = |sgpr: &[Option<u32>; 128]| {
        sgpr[dst as usize].ok_or_else(|| format!("{offset:#x}: uninitialized s{dst}"))
    };
    // signext(SIMM16[15:0]): copy bit 15 into bits 16-31.
    let sext = u32::from(simm16) | if simm16 >> 15 == 1 { 0xffff_0000 } else { 0 };
    // The unsigned compares use SIMM16[15:0] as is, zero-extended.
    let zext = u32::from(simm16);
    if (3..=14).contains(&opcode) {
        let s0 = d(sgpr)?;
        let (a, k) = (s0 as i32, sext as i32);
        *scc = Some(match opcode {
            3 => a == k,
            4 => a != k,
            5 => a > k,
            6 => a >= k,
            7 => a < k,
            8 => a <= k,
            9 => s0 == zext,
            10 => s0 != zext,
            11 => s0 > zext,
            12 => s0 >= zext,
            13 => s0 < zext,
            _ => s0 <= zext,
        });
        return Ok(());
    }
    if dst < 8 {
        return Err(format!("{offset:#x}: write to a resource SGPR"));
    }
    let value = match opcode {
        0 => sext,
        2 => {
            if !scc.ok_or_else(|| format!("{offset:#x}: uninitialized SCC"))? {
                return Ok(());
            }
            sext
        }
        15 => {
            let tmp = d(sgpr)?;
            let sum = tmp.wrapping_add(sext);
            // tmp[31] == SIMM16[15] && tmp[31] != D[31].
            *scc = Some(tmp >> 31 == u32::from(simm16 >> 15) && tmp >> 31 != sum >> 31);
            sum
        }
        // 16: the low 32 bits of the product, the same for both signednesses.
        _ => d(sgpr)?.wrapping_mul(sext),
    };
    sgpr[dst as usize] = Some(value);
    Ok(())
}

fn scalar_alu(
    sgpr: &mut [Option<u32>; 128],
    scc: &mut Option<bool>,
    (opcode, dst, a, b): (u32, u8, Src, Src),
    offset: usize,
) -> Result<(), String> {
    if dst < 8 {
        return Err(format!("{offset:#x}: write to a resource SGPR"));
    }
    let read = |src: Src| match src {
        Src::Imm(value) => Ok(value),
        Src::Reg(reg) => {
            sgpr[reg as usize].ok_or_else(|| format!("{offset:#x}: uninitialized s{reg}"))
        }
    };
    let (a, b) = (read(a)?, read(b)?);
    let carry_in = || scc.ok_or_else(|| format!("{offset:#x}: uninitialized SCC"));
    let bit = |word: u32, i: u32| (word >> i) & 1 == 1;
    let (value, flag) = match opcode {
        0 => ripple(a, b, false),
        // RDNA 2 ISA guide 12.1: MIN/MAX pick S0 iff S0 < S1 (> for MAX), the
        // order a borrow out of S0 - S1 (or S1 - S0) shows; signed forms flip
        // both sign bits first. SCC = whether S0 was picked (0 on a tie).
        6..=9 => {
            let flip = if opcode % 2 == 0 { 0x8000_0000 } else { 0 };
            let (x, y) = (a ^ flip, b ^ flip);
            let (p, q) = if opcode < 8 { (x, y) } else { (y, x) };
            let first = !ripple(p, !q, true).1;
            (if first { a } else { b }, first)
        }
        // CSELECT: D = SCC ? S0 : S1.
        10 => {
            let pick_first = carry_in()?;
            (if pick_first { a } else { b }, false)
        }
        // BFM: bit i of D is set iff S1[4:0] <= i < S1[4:0] + S0[4:0].
        36 => {
            let (size, start) = (a % 32, b % 32);
            let value = (0..32)
                .filter(|&i| i >= start && i < start + size)
                .fold(0, |d, i| d | 1 << i);
            (value, false)
        }
        // MUL_I32 and MUL_HI: the 64-bit unsigned product by shift and add;
        // the signed high word subtracts S1 when S0 < 0 and S0 when S1 < 0
        // (two's complement correction).
        38 | 53 | 54 => {
            let product = (0..32)
                .filter(|&i| bit(b, i))
                .fold(0_u64, |sum, i| sum + (u64::from(a) << i));
            let (low, mut high) = (product as u32, (product >> 32) as u32);
            if opcode == 54 {
                if bit(a, 31) {
                    high = ripple(high, !b, true).0;
                }
                if bit(b, 31) {
                    high = ripple(high, !a, true).0;
                }
            }
            (if opcode == 38 { low } else { high }, false)
        }
        // BFE: D[i] = S0[offset + i] for i < width (offset S1[4:0], width
        // S1[22:16]); positions past bit 31 read 0 (U32) or S0[31] (I32), and
        // I32 copies D[width - 1] into the bits at and above width. SCC = D != 0.
        39 | 40 => {
            let (start, width) = (b % 32, (b >> 16) % 128);
            let source = |i: u32| match start + i {
                at @ 0..=31 => bit(a, at),
                _ => opcode == 40 && bit(a, 31),
            };
            let value = (0..32).fold(0, |d, i| {
                let set = if i < width {
                    source(i)
                } else {
                    opcode == 40 && width > 0 && source(width - 1)
                };
                d | u32::from(set) << i
            });
            (value, value != 0)
        }
        // ABSDIFF: the 32-bit S0 - S1, negated when bit 31 is set
        // (0x80000000 stays). SCC = D != 0.
        44 => {
            let difference = ripple(a, !b, true).0;
            let value = if bit(difference, 31) {
                ripple(!difference, 0, true).0
            } else {
                difference
            };
            (value, value != 0)
        }
        // LSHLn_ADD, n = 1-4: D = (S0 << n) + S1; SCC = 1 iff the exact sum
        // reaches 2^32, i.e. bits shifted out of S0 or a carry out of the add.
        46..=49 => {
            let n = opcode - 45;
            let (value, carry) = ripple(a << n, b, false);
            (value, carry || a >> (32 - n) != 0)
        }
        // RDNA 2 ISA guide 12.1: signed overflow from the sign bits,
        // add: S0[31] == S1[31] != D[31]; subtract: S0[31] != S1[31] != D[31].
        2 | 3 => {
            let value = if opcode == 2 {
                ripple(a, b, false).0
            } else {
                ripple(a, !b, true).0
            };
            let sign = |word: u32| word & 0x8000_0000 != 0;
            let same = sign(a) == sign(b);
            let overflow = (if opcode == 2 { same } else { !same }) && sign(a) != sign(value);
            (value, overflow)
        }
        4 => ripple(a, b, carry_in()?),
        // a - b - borrow = a + !b + (1 - borrow); borrow-out = !carry-out.
        1 | 5 => {
            let borrow = opcode == 5 && carry_in()?;
            let (value, carry) = ripple(a, !b, !borrow);
            (value, !carry)
        }
        // RDNA 2 ISA guide 12.1: the shifts use only S1[4:0], taken here as
        // the remainder modulo 32, and scale by a power of two in exact
        // arithmetic; ASHR is floor division of the signed S0. SCC = D != 0.
        30 | 32 | 34 => {
            let scale = 1_i64 << (b % 32);
            let value = match opcode {
                30 => (i64::from(a) * scale).rem_euclid(1 << 32),
                32 => i64::from(a) / scale,
                _ => i64::from(a as i32).div_euclid(scale).rem_euclid(1 << 32),
            } as u32;
            (value, value != 0)
        }
        _ => {
            let mut value = 0;
            for bit in 0..32 {
                let (x, y) = ((a >> bit) & 1 == 1, (b >> bit) & 1 == 1);
                let set = match opcode {
                    14 => x && y,
                    16 => x || y,
                    18 => x != y,
                    20 => x && !y,
                    22 => x || !y,
                    24 => !(x && y),
                    26 => !(x || y),
                    _ => x == y,
                };
                value |= u32::from(set) << bit;
            }
            (value, value != 0)
        }
    };
    sgpr[dst as usize] = Some(value);
    // CSELECT, BFM, MUL_I32 and MUL_HI have no SCC line in guide 12.1 ("n" in
    // Tables 11, 12 and 14): SCC stays as it was, possibly unset.
    if !matches!(opcode, 10 | 36 | 38 | 53 | 54) {
        *scc = Some(flag);
    }
    Ok(())
}

/// RDNA 2 ISA guide 12.4: SCC = (S0 <relation> S1). Signed operands (opcodes
/// 0-5) are ordered by flipping both sign bits and comparing unsigned.
fn scalar_compare(opcode: u32, a: u32, b: u32) -> bool {
    let (a, b) = if opcode < 6 {
        (a ^ 0x8000_0000, b ^ 0x8000_0000)
    } else {
        (a, b)
    };
    match opcode % 6 {
        0 => a == b,
        1 => a != b,
        2 => a > b,
        3 => a >= b,
        4 => a < b,
        _ => a <= b,
    }
}

/// RDNA 2 ISA guide 12.3, evaluated with arithmetic on the value (no host bit
/// intrinsics): D and, for NOT, BCNT0, BCNT1 and ABS, SCC = (D != 0).
fn scalar_unary(opcode: u32, value: u32) -> (u32, Option<bool>) {
    // The bits from the LSB, as repeated halving produces them.
    let mut bits = [false; 32];
    let mut rest = u64::from(value);
    for slot in &mut bits {
        *slot = rest % 2 == 1;
        rest /= 2;
    }
    let word = |bits: &dyn Fn(usize) -> bool| {
        (0..32).rev().fold(0u64, |w, i| w * 2 + u64::from(bits(i))) as u32
    };
    let position = |found: Option<usize>| found.map_or(u32::MAX, |i| i as u32);
    let ones = bits.iter().filter(|&&b| b).count() as u32;
    let result = match opcode {
        7 => 0xffff_ffff - value,
        11 => word(&|i| bits[31 - i]),
        13 => 32 - ones,
        15 => ones,
        17 => position(bits.iter().position(|&b| !b)),
        19 => position(bits.iter().position(|&b| b)),
        21 => position(bits.iter().rev().position(|&b| b)),
        23 => position(
            bits.iter()
                .rev()
                .skip(1)
                .position(|&b| b != bits[31])
                .map(|i| i + 1),
        ),
        // signext of the low 8 or 16 bits: subtract 2^n when the value mod 2^n
        // is at least 2^(n-1).
        25 | 26 => {
            let span = if opcode == 25 { 256 } else { 65_536 };
            let low = i64::from(value) % span;
            let signed = if low >= span / 2 { low - span } else { low };
            signed.rem_euclid(1 << 32) as u32
        }
        // |S0| modulo 2^32, so INT_MIN stays 0x80000000.
        _ => i64::from(value as i32).abs().rem_euclid(1 << 32) as u32,
    };
    let flag = matches!(opcode, 7 | 13 | 15 | 52).then_some(result != 0);
    (result, flag)
}

/// RDNA 2 ISA guide 12.3, printed pages 120-122: the new EXEC_LO of the
/// twelve SAVEEXEC and WREXEC forms, one bit at a time, so that the oracle
/// does not use the host's bitwise operators on the mask. The guide's
/// pseudocode names the bits of S0 and of the old EXEC_LO; the ten SAVEEXEC
/// forms (60-69) and the two WREXEC forms (70-71) differ only in the order
/// of the two writes, which the caller applies.
fn saveexec_mask(opcode: u32, s0: u32, exec: u32) -> u32 {
    let bits = |value: u32| {
        let mut bits = [false; 32];
        let mut rest = u64::from(value);
        for slot in &mut bits {
            *slot = rest % 2 == 1;
            rest /= 2;
        }
        bits
    };
    let (a, b) = (bits(s0), bits(exec));
    let word =
        |bits: [bool; 32]| (0..32).rev().fold(0u64, |w, i| w * 2 + u64::from(bits[i])) as u32;
    let mut out = [false; 32];
    for i in 0..32 {
        // `a` is a bit of S0 and `b` a bit of the old EXEC_LO.
        out[i] = match opcode {
            60 => a[i] && b[i],
            61 => a[i] || b[i],
            62 => a[i] != b[i],
            63 => a[i] && !b[i],
            64 => a[i] || !b[i],
            65 => !(a[i] && b[i]),
            66 => !(a[i] || b[i]),
            67 => !(a[i] != b[i]),
            68 => !a[i] && b[i],
            69 => !a[i] || b[i],
            70 => !a[i] && b[i],
            71 => a[i] && !b[i],
            _ => unreachable!("not a SAVEEXEC or WREXEC opcode"),
        };
    }
    word(out)
}

fn read_vgpr(lane: &Lane, reg: u8, offset: usize) -> Result<u32, String> {
    if lane
        .pending_read
        .is_some_and(|pending| pending.contains(reg))
    {
        return Err(format!("{offset:#x}: read before load wait"));
    }
    lane.vgpr[reg as usize].ok_or_else(|| format!("{offset:#x}: uninitialized v{reg}"))
}

/// Evaluate one integer vector compare for the whole wave and return its mask.
fn compare(
    lanes: &[Lane],
    sgpr: &[Option<u32>; 128],
    execution_mask: u32,
    (relation, signed, float, bits, src0, src1, abs, neg): (
        u8,
        bool,
        bool,
        u32,
        CmpSrc,
        u8,
        u8,
        u8,
    ),
    offset: usize,
) -> Result<u32, String> {
    if execution_mask == 0 {
        // Encoding already validated; nothing is read (contract 5).
        return Ok(0);
    }
    // Registers per operand: a 64-bit operand is {reg (bits 31:0), reg+1 (63:32)}.
    let count: u8 = if bits == 64 { 2 } else { 1 };
    let read_s = |reg: u8| -> Result<u64, String> {
        let mut value = 0u64;
        for half in (0..count).rev() {
            let r = reg + half;
            let word =
                sgpr[r as usize].ok_or_else(|| format!("{offset:#x}: uninitialized s{r}"))?;
            value = value * (1 << 32) + u64::from(word);
        }
        Ok(value)
    };
    let read_v = |lane: &Lane, reg: u8| -> Result<u64, String> {
        let mut value = 0u64;
        for half in (0..count).rev() {
            value = value * (1 << 32) + u64::from(read_vgpr(lane, reg + half, offset)?);
        }
        Ok(value)
    };
    let scalar_src0 = match src0 {
        CmpSrc::Sgpr(reg) => Some(read_s(reg)?),
        CmpSrc::Vcc => {
            Some(u64::from(sgpr[106].ok_or_else(|| {
                format!("{offset:#x}: uninitialized vcc_lo")
            })?))
        }
        // Inline integers -16..64 keep their value at every width; a
        // 32-bit literal (32-bit forms only) is used as its 32 bits.
        CmpSrc::Imm(value) if bits == 64 && value >= 0x8000_0000 => {
            Some(u64::from(value) + 0xffff_ffff_0000_0000)
        }
        CmpSrc::Imm(value) => Some(u64::from(value)),
        CmpSrc::Vgpr(_) => None,
    };
    // VGPR readiness is wave-uniform; validate it on every existing lane so
    // acceptance does not depend on which lanes are active.
    for lane in lanes {
        if let CmpSrc::Vgpr(reg) = src0 {
            read_v(lane, reg)?;
        }
        read_v(lane, src1)?;
    }
    // Only the low `bits` bits take part (16-bit forms ignore bits 31:16).
    let keep = u64::MAX >> (64 - bits);
    let sign = 1u64 << (bits - 1);
    let mut mask = 0u32;
    for (n, lane) in lanes.iter().enumerate() {
        if (execution_mask >> n) & 1 == 0 {
            continue;
        }
        let a = match (scalar_src0, src0) {
            (Some(value), _) => value,
            (None, CmpSrc::Vgpr(reg)) => read_v(lane, reg)?,
            (None, _) => unreachable!(),
        };
        let b = read_v(lane, src1)?;
        if float {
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
            let (a, b) = (modify(a as u32, 0), modify(b as u32, 1));
            mask |= u32::from(binary32_relation(relation, a, b)) << n;
            continue;
        }
        let (a, b) = (a & keep, b & keep);
        // Signed order equals unsigned order after flipping the sign bit.
        let (a, b) = if signed { (a ^ sign, b ^ sign) } else { (a, b) };
        // Guide 12.9 Table 59 offsets; F (0) and T (7) ignore the operand
        // values but still read them (contract 5: sources are validated).
        let pass = match relation {
            0 => false,
            1 => a < b,
            2 => a == b,
            3 => a <= b,
            4 => a > b,
            5 => a != b,
            6 => a >= b,
            _ => true,
        };
        mask |= u32::from(pass) << n;
    }
    Ok(mask)
}

/// Guide 12.9 Table 61 (pages 152-153) for `V_CMP_*_F32` offset `relation`,
/// on the raw bits without host float comparisons: a NaN is an all-ones
/// exponent with a nonzero fraction (quiet or signalling, the reading of
/// isNan), and ordered values compare by magnitude and sign with -0 == +0.
fn binary32_relation(relation: u8, a: u32, b: u32) -> bool {
    let nan = |x: u32| x & 0x7fff_ffff > 0x7f80_0000;
    // Signed magnitude to a total order: zero (either sign) is 0.
    let order = |x: u32| -> i64 {
        let magnitude = i64::from(x & 0x7fff_ffff);
        if x >> 31 == 1 { -magnitude } else { magnitude }
    };
    let ordered = !nan(a) && !nan(b);
    let (x, y) = (order(a), order(b));
    let lt = ordered && x < y;
    let eq = ordered && x == y;
    let gt = ordered && x > y;
    match relation {
        0 => false,
        1 => lt,
        2 => eq,
        3 => lt || eq,
        4 => gt,
        5 => lt || gt,
        6 => gt || eq,
        7 => ordered,
        // U per the per-opcode table: either input is a NaN.
        8 => !ordered,
        9 => !(gt || eq),
        10 => !(lt || gt),
        11 => !gt,
        12 => !(lt || eq),
        13 => !eq,
        14 => !lt,
        _ => true,
    }
}

/// Static acceptance of the region skipped by a runtime `s_cbranch_vccz`
/// (contract 6), independent of lane data, EXEC and the branch outcome.
#[allow(clippy::too_many_arguments)]
fn check_runtime_region(
    program: &[(usize, Insn)],
    pc: usize,
    target: usize,
    lane: &Lane,
    sgpr: &[Option<u32>; 128],
    execution_mask: u32,
    offset: usize,
    allow_else: bool,
) -> Result<(), String> {
    // Contract 6 forbids an outstanding load; a pending store is waited for later.
    if lane.pending_read.is_some() || lane.pending_ds.is_some() {
        return Err(format!("{offset:#x}: load outstanding at a runtime branch"));
    }
    let then_end = index_of(program, target, offset)?;
    let mut end = then_end;
    let mut else_marker = None;
    if allow_else
        && then_end > pc + 1
        && let (at, Insn::Branch(else_end)) = program[then_end - 1]
    {
        if else_end < target {
            return Err(format!("{at:#x}: runtime else requires a forward target"));
        }
        end = index_of(program, else_end, at)?;
        else_marker = Some(at);
    }
    for &(at, insn) in &program[pc + 1..end] {
        if else_marker == Some(at) {
            continue;
        }
        // (destination, VGPR sources, SGPR source)
        let (dst, vgprs, scalar): (u8, Vec<u8>, Option<u8>) = match insn {
            Insn::VMov(dst, Src::Reg(reg)) => (dst, vec![reg], None),
            Insn::VMov(dst, Src::Imm(_)) => (dst, vec![], None),
            Insn::VMovFromSgpr(dst, src) => (dst, vec![], Some(src)),
            Insn::VMovFromVcc(dst) => (dst, vec![], Some(106)),
            Insn::VAddNc(dst, a, b)
            | Insn::VAnd(dst, a, b)
            | Insn::VOr(dst, a, b)
            | Insn::VXor(dst, a, b)
            | Insn::VShiftLeft(dst, a, b)
            | Insn::VShiftRight(dst, a, b)
            | Insn::VShiftRightArithmetic(dst, a, b) => (dst, vec![a, b], None),
            _ => {
                return Err(format!(
                    "{at:#x}: instruction not allowed in a runtime branch region"
                ));
            }
        };
        if dst == 0 || lane.vgpr[dst as usize].is_none() {
            return Err(format!(
                "{at:#x}: runtime branch region writes an uninitialized VGPR"
            ));
        }
        // Sources are read only when some lane executes (contract 6).
        if execution_mask == 0 {
            continue;
        }
        for reg in vgprs {
            read_vgpr(lane, reg, at)?;
        }
        if let Some(reg) = scalar {
            sgpr[reg as usize].ok_or_else(|| format!("{at:#x}: uninitialized s{reg}"))?;
        }
    }
    Ok(())
}

/// One per-lane vector, memory or wait instruction; behaviour and errors match
/// the former independent per-lane interpreter.
#[allow(clippy::too_many_arguments)] // The independent lane step receives the explicit wave and memory state.
fn lane_step(
    lane: &mut Lane,
    sgpr: &[Option<u32>; 128],
    execution_mask: u32,
    runtime_exec: bool,
    insn: Insn,
    offset: usize,
    lane_index: usize,
    wave_start: usize,
    input: &[u32],
    memory: &mut [u32],
    normal_writes: &mut [bool],
    atomic_writes: &mut [bool],
) -> Result<(), String> {
    let read_s = |reg: u8| -> Result<u32, String> {
        sgpr[reg as usize].ok_or_else(|| format!("{offset:#x}: uninitialized s{reg}"))
    };
    let read_vcc = || sgpr[106].ok_or_else(|| format!("{offset:#x}: uninitialized vcc_lo"));
    if runtime_exec || execution_mask.count_ones() < 32 {
        match insn {
            Insn::Load { .. }
            | Insn::Store { .. }
            | Insn::TypedLoad { .. }
            | Insn::TypedStore { .. }
            | Insn::FlatLoad { .. }
            | Insn::FlatStore { .. }
            | Insn::AtomicAdd { .. }
            | Insn::AtomicCmpSwap { .. } => {
                return Err(format!(
                    "{offset:#x}: incomplete EXEC on a buffer instruction"
                ));
            }
            Insn::VMov(dst, _)
            | Insn::VMovFromSgpr(dst, _)
            | Insn::VMovFromVcc(dst)
            | Insn::VAddNc(dst, ..)
            | Insn::VAnd(dst, ..)
            | Insn::VOr(dst, ..)
            | Insn::VXor(dst, ..)
            | Insn::VShiftLeft(dst, ..)
            | Insn::VShiftRight(dst, ..)
            | Insn::VShiftRightArithmetic(dst, ..)
            | Insn::VInt(_, dst, ..)
            | Insn::VFloatVop3(_, dst, ..)
            | Insn::VTernaryVop3(dst, ..)
            | Insn::VInt3(_, dst, ..)
            | Insn::VUnary(_, dst, _)
            | Insn::VPacked(_, dst, ..)
            | Insn::VPackedMad(_, dst, ..)
            | Insn::VPackedDot(_, dst, ..)
            | Insn::VPackedF16(_, dst, ..)
            | Insn::VPackedF16Fma(dst, ..)
            | Insn::VSwap(dst, _) => {
                if (runtime_exec || execution_mask != 0) && lane.vgpr[usize::from(dst)].is_none() {
                    return Err(format!("{offset:#x}: partial EXEC on uninitialized VGPR"));
                }
                if runtime_exec || execution_mask != 0 {
                    match insn {
                        Insn::VMov(_, Src::Reg(src)) if runtime_exec => {
                            read_vgpr(lane, src, offset)?;
                        }
                        Insn::VAddNc(_, left, right)
                        | Insn::VAnd(_, left, right)
                        | Insn::VOr(_, left, right)
                        | Insn::VXor(_, left, right)
                        | Insn::VShiftLeft(_, left, right)
                        | Insn::VShiftRight(_, left, right)
                        | Insn::VShiftRightArithmetic(_, left, right)
                            if runtime_exec =>
                        {
                            read_vgpr(lane, left, offset)?;
                            read_vgpr(lane, right, offset)?;
                        }
                        Insn::VMovFromSgpr(_, src) => {
                            read_s(src)?;
                        }
                        Insn::VMovFromVcc(_) => {
                            read_vcc()?;
                        }
                        // Sources must be readable even in an inactive lane.
                        Insn::VInt(_, _, src0, src1) => {
                            match src0 {
                                CmpSrc::Sgpr(reg) => {
                                    read_s(reg)?;
                                }
                                CmpSrc::Vcc => {
                                    read_vcc()?;
                                }
                                CmpSrc::Vgpr(reg) => {
                                    read_vgpr(lane, reg, offset)?;
                                }
                                CmpSrc::Imm(_) => {}
                            }
                            read_vgpr(lane, src1, offset)?;
                        }
                        Insn::VFloatVop3(_, _, src0, src1, ..) => {
                            for source in [src0, src1] {
                                match source {
                                    CmpSrc::Sgpr(reg) => {
                                        read_s(reg)?;
                                    }
                                    CmpSrc::Vcc => {
                                        read_vcc()?;
                                    }
                                    CmpSrc::Vgpr(reg) => {
                                        read_vgpr(lane, reg, offset)?;
                                    }
                                    CmpSrc::Imm(_) => {}
                                }
                            }
                        }
                        Insn::VTernaryVop3(_, src0, src1, src2, ..) => {
                            for source in [src0, src1, src2] {
                                match source {
                                    CmpSrc::Sgpr(reg) => {
                                        read_s(reg)?;
                                    }
                                    CmpSrc::Vcc => {
                                        read_vcc()?;
                                    }
                                    CmpSrc::Vgpr(reg) => {
                                        read_vgpr(lane, reg, offset)?;
                                    }
                                    CmpSrc::Imm(_) => {}
                                }
                            }
                        }
                        Insn::VInt3(_, _, src0, src1, src2) => {
                            for reg in [src0, src1, src2] {
                                read_vgpr(lane, reg, offset)?;
                            }
                        }
                        Insn::VUnary(_, _, src0) => match src0 {
                            CmpSrc::Sgpr(reg) => {
                                read_s(reg)?;
                            }
                            CmpSrc::Vcc => {
                                read_vcc()?;
                            }
                            CmpSrc::Vgpr(reg) => {
                                read_vgpr(lane, reg, offset)?;
                            }
                            CmpSrc::Imm(_) => {}
                        },
                        Insn::VSwap(dst, src0) => {
                            read_vgpr(lane, dst, offset)?;
                            read_vgpr(lane, src0, offset)?;
                        }
                        _ => {}
                    }
                }
                if (execution_mask.rotate_right(lane_index as u32) & 1) == 0 {
                    return Ok(());
                }
            }
            _ => {}
        }
    }

    let read_v = |reg: u8| read_vgpr(lane, reg, offset);
    let pending_read = lane.pending_read;
    let value = match insn {
        Insn::TypedLoad {
            data,
            index,
            components,
            memory_words,
            conversion,
        } => {
            if data == 0 || pending_read.is_some() {
                return Err(format!("{offset:#x}: invalid or overlapping load"));
            }
            for component in 0..components {
                check_destination(data + component, pending_read, lane.pending_ds, offset)?;
            }
            let record = if index == 0 {
                (wave_start + lane_index) as u32
            } else {
                read_v(index)?
            };
            let base = u64::from(record) * u64::from(memory_words);
            let end = base + u64::from(memory_words);
            let mut values = [0_u32; 4];
            if end <= input.len() as u64 {
                // Reconstruct the complete little-endian record, then split it
                // into format components independently of its VGPR span.
                let mut packed = 0_u128;
                for (word, &bits) in input[base as usize..end as usize].iter().enumerate() {
                    packed |= u128::from(bits) << (32 * word);
                }
                let width = conversion.width();
                let mask = (1_u128 << width) - 1;
                for component in 0..components {
                    let raw = ((packed >> (u32::from(component) * width)) & mask) as u32;
                    values[usize::from(component)] = typed_load_convert(conversion, raw);
                }
            }
            lane.pending_read = Some(PendingRead {
                base: data,
                width: match components {
                    1 => LoadWidth::Dword,
                    2 => LoadWidth::Dwordx2,
                    _ => LoadWidth::Dwordx4,
                },
                values,
            });
            return Ok(());
        }
        Insn::TypedStore {
            data,
            index,
            components,
            memory_words,
            conversion,
        } => {
            if lane.store_executed {
                return Err(format!("{offset:#x}: multiple output writes"));
            }
            let record = if index == 0 {
                (wave_start + lane_index) as u32
            } else {
                read_v(index)?
            };
            let base = u64::from(record) * u64::from(memory_words);
            let end = base + u64::from(memory_words);
            let mut packed = 0_u128;
            for component in 0..components {
                let value = read_v(data + component)?;
                let raw = typed_store_convert(conversion, value);
                packed |= u128::from(raw) << (u32::from(component) * conversion.width());
            }
            if end <= memory.len() as u64 {
                for word in base as usize..end as usize {
                    if normal_writes[word] || atomic_writes[word] {
                        return Err(format!("{offset:#x}: overlapping output memory writes"));
                    }
                }
                for (index, word) in (base as usize..end as usize).enumerate() {
                    normal_writes[word] = true;
                    memory[word] = (packed >> (32 * index)) as u32;
                }
            }
            lane.pending_write = true;
            lane.store_executed = true;
            return Ok(());
        }
        Insn::Load { data, index, width } => {
            if data == 0 || pending_read.is_some() {
                return Err(format!("{offset:#x}: invalid or overlapping load"));
            }
            for component in 0..width.span() {
                check_destination(data + component, pending_read, lane.pending_ds, offset)?;
            }
            let word = if index == 0 {
                wave_start + lane_index
            } else {
                read_v(index)? as usize
            };
            let mut values = [0_u32; 4];
            for (component, value) in values
                .iter_mut()
                .enumerate()
                .take(usize::from(width.span()))
            {
                *value = word
                    .checked_add(component)
                    .and_then(|word| input.get(word))
                    .copied()
                    .unwrap_or(0);
            }
            lane.pending_read = Some(PendingRead {
                base: data,
                width,
                values,
            });
            return Ok(());
        }
        Insn::Store { data, index, width } => {
            if lane.store_executed {
                return Err(format!("{offset:#x}: multiple output writes"));
            }
            let base = if index == 0 {
                wave_start + lane_index
            } else {
                read_v(index)? as usize
            };
            for component in 0..width.span() {
                let value = read_v(data + component)?;
                if let Some(word) = base.checked_add(usize::from(component))
                    && word < memory.len()
                {
                    if normal_writes[word] || atomic_writes[word] {
                        return Err(format!("{offset:#x}: overlapping output memory writes"));
                    }
                    normal_writes[word] = true;
                    memory[word] = store_part(width, memory[word], value);
                }
            }
            lane.pending_write = true;
            lane.store_executed = true;
            return Ok(());
        }
        Insn::AtomicAdd {
            data,
            index,
            returning,
        }
        | Insn::AtomicCmpSwap {
            data,
            index,
            returning,
        } => {
            if returning && data == 0 {
                return Err(format!(
                    "{offset:#x}: returning atomic writes immutable index VGPR"
                ));
            }
            if returning && lane.pending_read.is_some() {
                return Err(format!("{offset:#x}: overlapping vector-memory read"));
            }
            let cmpswap = matches!(insn, Insn::AtomicCmpSwap { .. });
            let word = if index == 0 {
                wave_start + lane_index
            } else {
                read_v(index)? as usize
            };
            let source = read_v(data)?;
            let compare = if cmpswap { read_v(data + 1)? } else { 0 };
            let old = memory.get(word).copied().unwrap_or(0);
            let new = if cmpswap {
                if old == compare { source } else { old }
            } else {
                old.wrapping_add(source)
            };
            if word < memory.len() {
                if normal_writes[word] || atomic_writes[word] {
                    return Err(format!("{offset:#x}: overlapping output memory writes"));
                }
                atomic_writes[word] = true;
                memory[word] = new;
            }
            if returning {
                lane.pending_read = Some(PendingRead {
                    base: data,
                    width: LoadWidth::Dword,
                    values: [old, 0, 0, 0],
                });
            } else {
                lane.pending_write = true;
            }
            return Ok(());
        }
        Insn::ScratchLoad {
            data,
            addr,
            width,
            imm,
        } => {
            if data == 0 || lane.pending_read.is_some() {
                return Err(format!("{offset:#x}: invalid or overlapping scratch load"));
            }
            if lane.pending_write {
                return Err(format!("{offset:#x}: scratch load before the store wait"));
            }
            for component in 0..width.span() {
                check_destination(data + component, pending_read, lane.pending_ds, offset)?;
            }
            let signed_byte = i64::from(read_vgpr(lane, addr, offset)?) + i64::from(imm);
            let byte = signed_byte.max(0) as u64;
            let width_bytes = match width {
                LoadWidth::U8 | LoadWidth::S8 => 1,
                LoadWidth::U16 | LoadWidth::S16 => 2,
                LoadWidth::Dword => 4,
                LoadWidth::Dwordx2 => 8,
                LoadWidth::Dwordx3 => 12,
                LoadWidth::Dwordx4 => 16,
            };
            let dword_components = matches!(
                width,
                LoadWidth::Dword | LoadWidth::Dwordx2 | LoadWidth::Dwordx3 | LoadWidth::Dwordx4
            );
            let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
            let mut values = [0; 4];
            if in_range {
                for component in 0..width.span() {
                    let component_bytes = if dword_components { 4 } else { width_bytes };
                    let base = byte
                        + if dword_components {
                            u64::from(component) * 4
                        } else {
                            0
                        };
                    let mut raw = 0_u32;
                    for byte_index in 0..component_bytes {
                        raw |= u32::from(lane.scratch[(base + byte_index) as usize])
                            << (byte_index * 8);
                    }
                    values[usize::from(component)] = load_part(width, raw);
                }
            }
            lane.pending_read = Some(PendingRead {
                base: data,
                width,
                values,
            });
            return Ok(());
        }
        Insn::ScratchStore {
            data,
            addr,
            width,
            imm,
        } => {
            if lane.pending_read.is_some() {
                return Err(format!("{offset:#x}: scratch store before the load wait"));
            }
            let signed_byte = i64::from(read_vgpr(lane, addr, offset)?) + i64::from(imm);
            let byte = signed_byte.max(0) as u64;
            let width_bytes = match width {
                StoreWidth::Byte => 1,
                StoreWidth::Short => 2,
                StoreWidth::Dword => 4,
                StoreWidth::Dwordx2 => 8,
                StoreWidth::Dwordx3 => 12,
                StoreWidth::Dwordx4 => 16,
            };
            let dword_components = matches!(
                width,
                StoreWidth::Dword | StoreWidth::Dwordx2 | StoreWidth::Dwordx3 | StoreWidth::Dwordx4
            );
            let in_range = signed_byte >= 0 && signed_byte + width_bytes as i64 <= 64;
            let mut values = Vec::new();
            for component in 0..width.span() {
                values.push(read_vgpr(lane, data + component, offset)?);
            }
            if in_range {
                for (component, value) in values.into_iter().enumerate() {
                    let component_bytes = if dword_components { 4 } else { width_bytes };
                    let base = byte
                        + if dword_components {
                            component as u64 * 4
                        } else {
                            0
                        };
                    for byte_index in 0..component_bytes {
                        lane.scratch[(base + byte_index) as usize] =
                            (value >> (byte_index * 8)) as u8;
                    }
                }
            }
            lane.pending_write = true;
            return Ok(());
        }
        Insn::FlatLoad { data, addr, dwords } => {
            if data == 0 || lane.pending_read.is_some() {
                return Err(format!("{offset:#x}: invalid or overlapping load"));
            }
            let low = read_vgpr(lane, addr, offset)?;
            let high = read_vgpr(lane, addr + 1, offset)?;
            if high != 0 {
                return Err(format!("{offset:#x}: flat load outside the input aperture"));
            }
            let width = u32::from(dwords) * 4;
            if !low.is_multiple_of(width) {
                return Err(format!("{offset:#x}: misaligned flat address"));
            }
            for component in 0..dwords {
                check_destination(data + component, pending_read, lane.pending_ds, offset)?;
            }
            let word = u64::from(low / 4);
            let mut values = [0; 4];
            for component in 0..u64::from(dwords) {
                let slot = word + component;
                if slot >= (input.len() * 4) as u64 {
                    return Err(format!("{offset:#x}: flat address outside the aperture"));
                }
                values[component as usize] = input.get(slot as usize).copied().unwrap_or(0);
            }
            lane.pending_read = Some(PendingRead {
                base: data,
                width: if dwords == 4 {
                    LoadWidth::Dwordx4
                } else {
                    LoadWidth::Dword
                },
                values,
            });
            return Ok(());
        }
        Insn::FlatStore { data, addr, dwords } => {
            let low = read_vgpr(lane, addr, offset)?;
            let high = read_vgpr(lane, addr + 1, offset)?;
            if high != 1 {
                return Err(format!(
                    "{offset:#x}: flat store outside the output aperture"
                ));
            }
            let width = u32::from(dwords) * 4;
            if !low.is_multiple_of(width) {
                return Err(format!("{offset:#x}: misaligned flat address"));
            }
            let word = u64::from(low / 4);
            let mut values = Vec::new();
            for component in 0..dwords {
                values.push(read_vgpr(lane, data + component, offset)?);
            }
            for (component, value) in values.into_iter().enumerate() {
                let slot = word + component as u64;
                if slot >= memory.len() as u64 {
                    return Err(format!("{offset:#x}: flat address outside the aperture"));
                }
                let slot = slot as usize;
                if normal_writes[slot] {
                    return Err(format!("{offset:#x}: overlapping flat output writes"));
                }
                normal_writes[slot] = true;
                memory[slot] = value;
            }
            if lane.pending_write {
                return Err(format!("{offset:#x}: multiple output writes"));
            }
            lane.pending_write = true;
            lane.store_executed = true;
            return Ok(());
        }

        Insn::WaitRead => {
            if let Some(pending) = lane.pending_read.take() {
                match pending.width {
                    LoadWidth::Dwordx2 | LoadWidth::Dwordx3 | LoadWidth::Dwordx4 => {
                        for component in 0..pending.width.span() {
                            lane.vgpr[usize::from(pending.base + component)] =
                                Some(pending.values[usize::from(component)]);
                        }
                    }
                    width => {
                        lane.vgpr[usize::from(pending.base)] =
                            Some(load_part(width, pending.values[0]));
                    }
                }
            }
            return Ok(());
        }
        Insn::WaitWrite => {
            lane.pending_write = false;
            return Ok(());
        }
        Insn::VMov(dst, src) => {
            let value = match src {
                Src::Imm(value) => value,
                Src::Reg(reg) => read_v(reg)?,
            };
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, value)
        }
        Insn::VMovFromSgpr(dst, src) => {
            let value = read_s(src)?;
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, value)
        }
        Insn::VMovFromVcc(dst) => {
            let value = read_vcc()?;
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, value)
        }
        Insn::VAddNc(dst, a, b) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let sum = u64::from(read_v(a)?) + u64::from(read_v(b)?);
            (dst, sum as u32)
        }
        Insn::VAnd(dst, a, b) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, read_v(a)? & read_v(b)?)
        }
        Insn::VOr(dst, a, b) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, read_v(a)? | read_v(b)?)
        }
        Insn::VShiftLeft(dst, count, value) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let factor = 2_u64.pow(read_v(count)? % 32);
            let product = u64::from(read_v(value)?) * factor;
            (dst, (product % (1_u64 << 32)) as u32)
        }
        Insn::VShiftRight(dst, count, value) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let divisor = 2_u32.pow(read_v(count)? % 32);
            (dst, read_v(value)? / divisor)
        }
        Insn::VShiftRightArithmetic(dst, count, value) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            // Floor division of the sign-extended value, reduced modulo
            // 2^32. This is arithmetic shift without using `>>`.
            let shifted =
                i64::from(read_v(value)? as i32).div_euclid(1_i64 << (read_v(count)? % 32));
            (dst, shifted.rem_euclid(1_i64 << 32) as u32)
        }
        Insn::VXor(dst, a, b) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (dst, read_v(a)? ^ read_v(b)?)
        }
        Insn::VInt(opcode, dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let a = match src0 {
                CmpSrc::Sgpr(reg) => read_s(reg)?,
                CmpSrc::Vcc => read_vcc()?,
                CmpSrc::Imm(value) => value,
                CmpSrc::Vgpr(reg) => read_v(reg)?,
            };
            let b = read_v(src1)?;
            let d = if matches!(opcode, 3..=5 | 7..=8 | 15 | 16) {
                vector_float(opcode, a, b, offset)?
            } else {
                vector_integer(opcode, a, b)
            };
            (dst, d)
        }
        Insn::VInt3(opcode, dst, src0, src1, src2) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let a = read_v(src0)?;
            let b = read_v(src1)?;
            let c = read_v(src2)?;
            (dst, vector_int3(opcode, a, b, c))
        }
        Insn::VF16Vop3(opcode, dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| -> Result<u32, String> {
                match source {
                    CmpSrc::Sgpr(reg) => read_s(reg),
                    CmpSrc::Vcc => read_vcc(),
                    CmpSrc::Imm(value) => Ok(value),
                    CmpSrc::Vgpr(reg) => read_v(reg),
                }
            };
            let a = (read_source(src0)? & 0xffff) as u16;
            let b = (read_source(src1)? & 0xffff) as u16;
            let value = match opcode {
                306 => f16_lane(15, a, b),
                307 => f16_lane(15, a, b ^ 0x8000),
                308 => f16_lane(15, b, a ^ 0x8000),
                309 => f16_lane(16, a, b),
                310 => f16_fma_lane(a, b, (read_v(dst)? & 0xffff) as u16),
                313 => f16_lane(18, a, b),
                314 => f16_lane(17, a, b),
                _ => unreachable!("not a VOP3 binary16 opcode"),
            }
            .ok_or_else(|| format!("{offset:#x}: binary16 operand or result outside domain"))?;
            (dst, u32::from(value))
        }
        Insn::VF16TernaryVop3(opcode, dst, src0, src1, src2) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| -> Result<u32, String> {
                match source {
                    CmpSrc::Sgpr(reg) => read_s(reg),
                    CmpSrc::Vcc => read_vcc(),
                    CmpSrc::Imm(value) => Ok(value),
                    CmpSrc::Vgpr(reg) => read_v(reg),
                }
            };
            let first = (read_source(src0)? & 0xffff) as u16;
            let second = (read_source(src1)? & 0xffff) as u16;
            let third = (read_source(src2)? & 0xffff) as u16;
            let value = match opcode {
                843 => f16_fma_lane(first, second, third),
                849 => f16_lane(
                    17,
                    f16_lane(17, first, second)
                        .ok_or_else(|| format!("{offset:#x}: NaN operand outside domain"))?,
                    third,
                ),
                852 => f16_lane(
                    18,
                    f16_lane(18, first, second)
                        .ok_or_else(|| format!("{offset:#x}: NaN operand outside domain"))?,
                    third,
                ),
                _ => {
                    let high = f16_lane(
                        18,
                        f16_lane(18, first, second)
                            .ok_or_else(|| format!("{offset:#x}: NaN operand outside domain"))?,
                        third,
                    )
                    .ok_or_else(|| format!("{offset:#x}: NaN operand outside domain"))?;
                    if high == first {
                        f16_lane(18, second, third)
                    } else if high == second {
                        f16_lane(18, first, third)
                    } else {
                        f16_lane(18, first, second)
                    }
                }
            }
            .ok_or_else(|| format!("{offset:#x}: binary16 operand or result outside domain"))?;
            (dst, u32::from(value))
        }
        Insn::VLdexpF16(dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| -> Result<u32, String> {
                match source {
                    CmpSrc::Sgpr(reg) => read_s(reg),
                    CmpSrc::Vcc => read_vcc(),
                    CmpSrc::Imm(value) => Ok(value),
                    CmpSrc::Vgpr(reg) => read_v(reg),
                }
            };
            let value = f16_ldexp_independent(
                (read_source(src0)? & 0xffff) as u16,
                (read_source(src1)? & 0xffff) as u16,
            )
            .ok_or_else(|| format!("{offset:#x}: NaN operand outside the domain"))?;
            (dst, u32::from(value))
        }
        Insn::VPackB32F16(dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| -> Result<u32, String> {
                match source {
                    CmpSrc::Sgpr(reg) => read_s(reg),
                    CmpSrc::Vcc => read_vcc(),
                    CmpSrc::Imm(value) => Ok(value),
                    CmpSrc::Vgpr(reg) => read_v(reg),
                }
            };
            let first = read_source(src0)? & 0xffff;
            let second = read_source(src1)? & 0xffff;
            (dst, first | (second << 16))
        }
        Insn::VFloatVop3(opcode, dst, src0, src1, abs, neg) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| match source {
                CmpSrc::Sgpr(reg) => read_s(reg),
                CmpSrc::Vcc => read_vcc(),
                CmpSrc::Imm(value) => Ok(value),
                CmpSrc::Vgpr(reg) => read_v(reg),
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
            let a = modify(read_source(src0)?, 0);
            let b = modify(read_source(src1)?, 1);
            (dst, vector_float(opcode, a, b, offset)?)
        }
        Insn::VTernaryVop3(dst, src0, src1, src2, abs, neg) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let read_source = |source: CmpSrc| match source {
                CmpSrc::Sgpr(reg) => read_s(reg),
                CmpSrc::Vcc => read_vcc(),
                CmpSrc::Imm(value) => Ok(value),
                CmpSrc::Vgpr(reg) => read_v(reg),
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
            (dst, binary32_med3(first, second, third, offset)?)
        }
        Insn::VPacked(opcode, dst, src0, src1, select_low, select_high, clamp) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (
                dst,
                packed_integer(
                    opcode,
                    read_v(src0)?,
                    read_v(src1)?,
                    select_low,
                    select_high,
                    clamp,
                ),
            )
        }
        Insn::VPackedMad(opcode, dst, src0, src1, src2, select_low, select_high, clamp) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (
                dst,
                packed_multiply_add(
                    opcode,
                    read_v(src0)?,
                    read_v(src1)?,
                    read_v(src2)?,
                    select_low,
                    select_high,
                    clamp,
                ),
            )
        }
        Insn::VPackedDot(opcode, dst, src0, src1, src2) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            (
                dst,
                packed_dot(opcode, read_v(src0)?, read_v(src1)?, read_v(src2)?),
            )
        }
        Insn::VPackedF16(
            opcode,
            dst,
            src0,
            src1,
            low_neg,
            high_neg,
            select_low,
            select_high,
            clamp,
        ) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let value = packed_f16(
                opcode,
                read_v(src0)?,
                read_v(src1)?,
                0,
                low_neg,
                high_neg,
                select_low,
                select_high,
                clamp,
            )
            .map_err(|()| format!("{offset:#x}: binary16 operand or result outside domain"))?;
            (dst, value)
        }
        Insn::VPackedF16Fma(
            dst,
            src0,
            src1,
            src2,
            low_neg,
            high_neg,
            select_low,
            select_high,
            clamp,
        ) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let value = packed_f16(
                14,
                read_v(src0)?,
                read_v(src1)?,
                read_v(src2)?,
                low_neg,
                high_neg,
                select_low,
                select_high,
                clamp,
            )
            .map_err(|()| format!("{offset:#x}: binary16 operand or result outside domain"))?;
            (dst, value)
        }
        Insn::VPkrtz(dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let a = match src0 {
                CmpSrc::Sgpr(reg) => read_s(reg)?,
                CmpSrc::Vcc => read_vcc()?,
                CmpSrc::Imm(value) => value,
                CmpSrc::Vgpr(reg) => read_v(reg)?,
            };
            let b = read_v(src1)?;
            let value = pack_rtz_independent(a, b).ok_or_else(|| {
                format!("{offset:#x}: NaN conversion input is outside the domain")
            })?;
            (dst, value)
        }
        Insn::VF16(opcode, dst, src0, src1) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let a = match src0 {
                CmpSrc::Sgpr(reg) => read_s(reg)?,
                CmpSrc::Vcc => read_vcc()?,
                CmpSrc::Imm(value) => value,
                CmpSrc::Vgpr(reg) => read_v(reg)?,
            };
            let b = read_v(src1)?;
            let accumulator = if opcode == 54 { read_v(dst)? } else { 0 };
            let value = vector_f16_independent(
                opcode,
                (a & 0xffff) as u16,
                (b & 0xffff) as u16,
                (accumulator & 0xffff) as u16,
            )
            .ok_or_else(|| format!("{offset:#x}: binary16 operand or result outside domain"))?;
            (dst, u32::from(value))
        }
        Insn::VUnary(opcode, dst, src0) => {
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            let a = match src0 {
                CmpSrc::Sgpr(reg) => read_s(reg)?,
                CmpSrc::Vcc => read_vcc()?,
                CmpSrc::Imm(value) => value,
                CmpSrc::Vgpr(reg) => read_v(reg)?,
            };
            let d = if (33..=36).contains(&opcode) {
                vector_round(opcode, a, offset)?
            } else if matches!(opcode, 5 | 6 | 17..=20) {
                vector_convert(opcode, a)
            } else if opcode == 11 {
                f16_to_f32_independent((a & 0xffff) as u16).ok_or_else(|| {
                    format!("{offset:#x}: NaN conversion input is outside the domain")
                })?
            } else if opcode == 10 {
                u32::from(f32_to_f16_independent(a).ok_or_else(|| {
                    format!("{offset:#x}: NaN conversion input is outside the domain")
                })?)
            } else if opcode == 7 {
                f32_to_int_independent(a, false)
            } else if opcode == 8 {
                f32_to_int_independent(a, true)
            } else if opcode == 12 {
                round_f32_to_i32_independent(a, true)
            } else if opcode == 13 {
                round_f32_to_i32_independent(a, false)
            } else if opcode == 14 {
                i4_to_f32_independent(a)
            } else if opcode == 82 {
                u32::from(
                    f16_to_int_independent((a & 0xffff) as u16, false).ok_or_else(|| {
                        format!("{offset:#x}: NaN conversion input is outside the domain")
                    })?,
                )
            } else if opcode == 83 {
                u32::from(
                    f16_to_int_independent((a & 0xffff) as u16, true).ok_or_else(|| {
                        format!("{offset:#x}: NaN conversion input is outside the domain")
                    })?,
                )
            } else if matches!(opcode, 91..=94) {
                let mode = match opcode {
                    91 => 1,
                    92 => 2,
                    93 => 0,
                    _ => 3,
                };
                u32::from(
                    f16_integral_independent((a & 0xffff) as u16, mode).ok_or_else(|| {
                        format!("{offset:#x}: NaN rounding input is outside the domain")
                    })?,
                )
            } else if opcode == 98 {
                sat_pack_u8_i16_independent(a)
            } else if opcode == 95 {
                u32::from(f16_fract_independent((a & 0xffff) as u16).ok_or_else(|| {
                    format!("{offset:#x}: NaN/Infinity fract input is outside the domain")
                })?)
            } else if opcode == 89 {
                u32::from(
                    f16_frexp_mant_independent((a & 0xffff) as u16).ok_or_else(|| {
                        format!("{offset:#x}: NaN mantissa input is outside the domain")
                    })?,
                )
            } else if opcode == 90 {
                f16_frexp_exp_independent((a & 0xffff) as u16)
            } else if opcode == 32 {
                f32_fract_independent(a).ok_or_else(|| {
                    format!("{offset:#x}: NaN/Infinity fract input is outside the domain")
                })?
            } else if opcode == 64 {
                f32_frexp_mant_independent(a).ok_or_else(|| {
                    format!("{offset:#x}: NaN mantissa input is outside the domain")
                })?
            } else if opcode == 63 {
                f32_frexp_exp_independent(a)
            } else if opcode == 80 {
                u32::from(f16_round_independent(false, u128::from(a & 0xffff), 0))
            } else if opcode == 81 {
                let bits = (a & 0xffff) as u16;
                let negative = bits & 0x8000 != 0;
                let magnitude = u128::from(if negative {
                    (!bits).wrapping_add(1)
                } else {
                    bits
                });
                u32::from(f16_round_independent(negative, magnitude, 0))
            } else {
                vector_unary(opcode, a)
            };
            (dst, d)
        }
        // Guide 12.8: tmp = D; D = S0; S0 = tmp. Both are VGPR writes.
        Insn::VSwap(dst, src0) => {
            let (old_dst, old_src0) = (read_v(dst)?, read_v(src0)?);
            check_destination(dst, pending_read, lane.pending_ds, offset)?;
            check_destination(src0, pending_read, lane.pending_ds, offset)?;
            lane.vgpr[dst as usize] = Some(old_src0);
            lane.vgpr[src0 as usize] = Some(old_dst);
            return Ok(());
        }
        _ => unreachable!("scalar instruction in lane_step"),
    };
    lane.vgpr[value.0 as usize] = Some(value.1);
    Ok(())
}

/// D of VOP1 integer to binary32 conversion opcode 5, 6 or 17-20 (guide
/// 12.8, pages 138-139) for S0 = `value`, rounding to nearest, ties to even
/// (MODE.FP_ROUND[1:0] = 0, the pinned mode). No host float conversion: the
/// magnitude is written as q * 2^s + r with 2^23 <= q < 2^24 by repeated
/// division, and r is compared with half of 2^s.
fn vector_convert(opcode: u32, value: u32) -> u32 {
    let (negative, magnitude) = match opcode {
        5 if value >= 0x8000_0000 => (true, (1_u64 << 32) - u64::from(value)),
        5 | 6 => (false, u64::from(value)),
        _ => (
            false,
            u64::from(value) / (1_u64 << (8 * (opcode - 17))) % 256,
        ),
    };
    if magnitude == 0 {
        return 0;
    }
    // Highest power of two not above the magnitude: 2^exponent.
    let mut exponent = 0_u64;
    while magnitude / 2_u64.pow(exponent as u32 + 1) != 0 {
        exponent += 1;
    }
    let (mut q, mut exponent) = if exponent <= 23 {
        (magnitude * 2_u64.pow(23 - exponent as u32), exponent)
    } else {
        let divisor = 2_u64.pow(exponent as u32 - 23);
        let (q, r) = (magnitude / divisor, magnitude % divisor);
        let up = 2 * r > divisor || (2 * r == divisor && q % 2 == 1);
        (q + u64::from(up), exponent)
    };
    if q == 1 << 24 {
        q /= 2;
        exponent += 1;
    }
    let bits = (exponent + 127) * (1 << 23) + (q - (1 << 23));
    bits as u32 + if negative { 0x8000_0000 } else { 0 }
}

/// D of VOP1 binary32 rounding opcode 33-36 (guide 12.8) for S0 = `bits`.
///
/// Widening to binary64 is exact, subnormals included (input denormals
/// allowed), and the binary64 integral result converts back exactly.
fn vector_round(opcode: u32, bits: u32, offset: usize) -> Result<u32, String> {
    let x = f64::from(f32::from_bits(bits));
    if x.is_nan() {
        return Err(format!(
            "{offset:#x}: NaN rounding input is outside the domain"
        ));
    }
    let rounded = match opcode {
        33 => x.trunc(),
        34 => x.ceil(),
        35 => x.round_ties_even(),
        _ => x.floor(),
    };
    Ok((rounded as f32).to_bits())
}

/// D of VOP1 integer opcode `opcode` (guide 12.8 pseudocode) for S0 = `value`.
fn vector_unary(opcode: u32, value: u32) -> u32 {
    // Bit i of S0, by integer division rather than a host shift.
    let bit = |i: u32| (value / 2_u32.pow(i)) % 2 == 1;
    // D = -1 unless the loop finds a position.
    let found = |position: Option<u32>| position.unwrap_or(u32::MAX);
    match opcode {
        55 => u32::MAX - value,
        // D[31:0] = S0[0:31]: S0 bit 0 becomes D bit 31.
        56 => (0..32).fold(0, |word, i| word * 2 + u32::from(bit(i))),
        57 => found((0..32).find(|&i| bit(31 - i))),
        58 => found((0..32).find(|&i| bit(i))),
        _ => found((1..32).find(|&i| bit(31 - i) != bit(31))),
    }
}

/// D of VOP2 integer opcode `opcode` (guide 12.7) for S0 = `a`, S1 = `b`.
fn vector_integer(opcode: u32, a: u32, b: u32) -> u32 {
    // Signed order equals unsigned order after flipping the sign bit.
    let below = |signed: bool| {
        let flip = if signed { 0x8000_0000 } else { 0 };
        (a ^ flip) < (b ^ flip)
    };
    match opcode {
        9 => product_word(multiply_field(a, b, 24, true), false),
        10 => product_word(multiply_field(a, b, 24, true), true),
        11 => product_word(multiply_field(a, b, 24, false), false),
        12 => product_word(multiply_field(a, b, 24, false), true),
        105 => product_word(multiply_field(a, b, 32, false), false),
        106 => product_word(multiply_field(a, b, 32, false), true),
        108 => product_word(multiply_field(a, b, 32, true), true),
        17 | 19 => {
            if below(opcode == 17) {
                a
            } else {
                b
            }
        }
        18 | 20 => {
            if below(opcode == 18) {
                b
            } else {
                a
            }
        }
        22 => b / 2u32.pow(a % 32),
        24 => i64::from(b as i32)
            .div_euclid(2i64.pow(a % 32))
            .rem_euclid(1i64 << 32) as u32,
        26 => (u64::from(b) * 2u64.pow(a % 32)) as u32,
        27 => a & b,
        28 => a | b,
        29 => a ^ b,
        30 => (a & b) | (!a & !b),
        37 => ripple(a, b, false).0,
        38 => ripple(a, !b, true).0,
        _ => ripple(b, !a, true).0,
    }
}

/// The exact product of the low `width` bits of `a` and `b`, read as two's
/// complement when `signed`, by shift-and-add on the magnitudes.
fn multiply_field(a: u32, b: u32, width: u32, signed: bool) -> i128 {
    let read = |value: u32| {
        let low = i128::from(value) % (1_i128 << width);
        if signed && low >= 1_i128 << (width - 1) {
            low - (1_i128 << width)
        } else {
            low
        }
    };
    let (x, y) = (read(a), read(b));
    let (mx, my) = (x.unsigned_abs(), y.unsigned_abs());
    let mut magnitude = 0_u128;
    for bit in 0..width {
        if (my >> bit) & 1 == 1 {
            magnitude += mx << bit;
        }
    }
    let magnitude = magnitude as i128;
    if (x < 0) != (y < 0) {
        -magnitude
    } else {
        magnitude
    }
}

/// Bits 31:0 (or 63:32 when `high`) of `product` in 64-bit two's complement,
/// by Euclidean division rather than a shift.
fn product_word(product: i128, high: bool) -> u32 {
    let word = 1_i128 << 32;
    let part = if high {
        product.div_euclid(word)
    } else {
        product
    };
    part.rem_euclid(word) as u32
}

/// Bit-serial addition with carry-in; returns the sum and the carry-out.
fn ripple(a: u32, b: u32, carry_in: bool) -> (u32, bool) {
    let mut carry = carry_in;
    let mut sum = 0;
    for bit in 0..32 {
        let (x, y) = ((a >> bit) & 1 == 1, (b >> bit) & 1 == 1);
        sum |= u32::from(x ^ y ^ carry) << bit;
        carry = (x && y) || (carry && (x ^ y));
    }
    (sum, carry)
}

fn ds_minmax_word(opcode: u8, word: u32, input: u32) -> Option<u32> {
    match opcode {
        5 | 37 => {
            // Signed min: compare using unsigned keys with XOR 0x80000000.
            let key_word = word ^ 0x8000_0000;
            let key_input = input ^ 0x8000_0000;
            // Priority preserving original high-bit word match: if keys are
            // equal, return `word`.
            if key_word <= key_input {
                Some(word)
            } else {
                Some(input)
            }
        }
        6 | 38 => {
            // Signed max: compare using unsigned keys with XOR 0x80000000.
            let key_word = word ^ 0x8000_0000;
            let key_input = input ^ 0x8000_0000;
            // Priority preserving original high-bit word match: if keys are
            // equal, return `word`.
            if key_word >= key_input {
                Some(word)
            } else {
                Some(input)
            }
        }
        7 | 39 => {
            // Unsigned min: raw u32 comparison.
            if word <= input {
                Some(word)
            } else {
                Some(input)
            }
        }
        8 | 40 => {
            // Unsigned max: raw u32 comparison.
            if word >= input {
                Some(word)
            } else {
                Some(input)
            }
        }
        _ => None,
    }
}

fn ds_arithmetic_word(opcode: u8, old: u32, operand: u32) -> Option<u32> {
    match opcode {
        // DS_SUB_U32 / DS_SUB_RTN_U32
        1 | 33 => Some(old.overflowing_sub(operand).0),
        // DS_RSUB_U32 / DS_RSUB_RTN_U32
        2 | 34 => Some(operand.overflowing_sub(old).0),
        // DS_INC_U32 / DS_INC_RTN_U32
        3 | 35 => {
            if old < operand {
                Some(old.wrapping_add(1))
            } else {
                Some(0)
            }
        }
        // DS_DEC_U32 / DS_DEC_RTN_U32
        4 | 36 => {
            if old == 0 || old > operand {
                Some(operand)
            } else {
                Some(old.overflowing_sub(1).0)
            }
        }
        _ => None,
    }
}

fn swizzle_lane(pattern: u16, lane: usize) -> usize {
    let lane = lane as u8;
    let [low, high] = pattern.to_le_bytes();
    let selected = match high >> 5 {
        7 => {
            let reversed = (0..5).fold(0, |result, bit| 2 * result + ((lane >> bit) & 1));
            (reversed >> (low & 31).count_ones()) | (lane & low & 31)
        }
        6 => {
            let distance = ((pattern >> 5) & 31) as i16;
            let delta = if high & 4 == 0 { distance } else { -distance };
            (i16::from(lane) + delta).rem_euclid(32) as u8
        }
        4 | 5 => {
            let quad = lane / 4;
            let field = lane % 4;
            quad * 4 + ((low >> (2 * field)) % 4)
        }
        _ => (0..5).fold(0, |result, bit| {
            let lane_bit = lane >> bit & 1 != 0;
            let keep = pattern >> bit & 1 != 0;
            let set = pattern >> (bit + 5) & 1 != 0;
            let toggle = pattern >> (bit + 10) & 1 != 0;
            result | (u8::from((lane_bit && keep || set) ^ toggle) << bit)
        }),
    };
    usize::from(selected)
}

fn check_destination(
    dst: u8,
    load: Option<PendingRead>,
    ds: PendingDsValue,
    offset: usize,
) -> Result<(), String> {
    let ds_pending = ds.is_some_and(|(first, words)| {
        dst.checked_sub(first)
            .and_then(|component| words.get(usize::from(component)))
            .is_some_and(Option::is_some)
    });
    if dst == 0 || load.is_some_and(|pending| pending.contains(dst)) || ds_pending {
        return Err(format!("{offset:#x}: write to the index or pending VGPR"));
    }
    Ok(())
}

fn backward_target(insn: Insn) -> Option<usize> {
    match insn {
        Insn::Branch(target) | Insn::BranchScc0(target) | Insn::BranchMask { target, .. } => {
            Some(target)
        }
        _ => None,
    }
}

fn loop_has_countdown(program: &[(usize, Insn)], start: usize, end: usize) -> bool {
    program.iter().any(|(at, insn)| {
        (start..end).contains(at)
            && match insn {
                Insn::SAlu(1, dst, Src::Reg(src), Src::Imm(1)) => dst == src,
                Insn::VInt(38, dst, CmpSrc::Vgpr(src), _) => dst == src,
                _ => false,
            }
    })
}

fn verify_backward_loop_structure(program: &[(usize, Insn)]) -> Result<(), String> {
    for (at, insn) in program {
        let Some(target) = backward_target(*insn) else {
            continue;
        };
        if target <= *at && !loop_has_countdown(program, target, *at) {
            let lane_mask_control = matches!(insn, Insn::BranchMask { .. });
            let crossed_by_forward_region = program.iter().any(|(outer_at, outer_insn)| {
                backward_target(*outer_insn).is_some_and(|outer_target| {
                    *outer_at < *at
                        && outer_target > *at
                        && (*outer_at..outer_target).contains(&target)
                })
            });
            if lane_mask_control || crossed_by_forward_region {
                return Err(format!(
                    "{at:#x}: runtime loop termination is not provable in the structured subset"
                ));
            }
        }
    }
    Ok(())
}

fn contains_backward_branch(program: &[(usize, Insn)], start: usize, end: usize) -> bool {
    program.iter().any(|(at, insn)| {
        (start..end).contains(at) && backward_target(*insn).is_some_and(|target| target < *at)
    })
}

fn inside_backward_loop(program: &[(usize, Insn)], offset: usize) -> bool {
    program.iter().any(|(at, insn)| {
        backward_target(*insn).is_some_and(|target| target < *at && (target..*at).contains(&offset))
    })
}

fn index_of(program: &[(usize, Insn)], target: usize, offset: usize) -> Result<usize, String> {
    program
        .iter()
        .position(|(at, _)| *at == target)
        .ok_or_else(|| format!("{offset:#x}: branch target {target:#x} is not a boundary"))
}

/// D of VOP2 binary32 opcode 3, 4, 5, 8, 15 or 16 (guide 12.7: ADD, SUB,
/// SUBREV and MUL on page 131, MIN on page 132, MAX on page 133) for S0 =
/// `a_bits`, S1 = `b_bits`, from host binary32 arithmetic and comparisons.
/// Refused: subnormal inputs (Metal flushes them; MODE.FP_DENORM is pinned
/// only for inputs), NaN inputs to the arithmetic forms, signalling NaN inputs
/// to MIN and MAX (IEEE_MODE and Quiet() are not pinned), and arithmetic
/// results that are NaN or whose exact value is nonzero and below 2^-126.
/// Binary64 holds the exact product, and the exact sum whenever it is that
/// small, so the size check is made on the binary64 result.
fn binary32_nan(x: u32) -> bool {
    x & 0x7fff_ffff > 0x7f80_0000
}

fn binary32_minmax(minimum: bool, a: u32, b: u32) -> u32 {
    if binary32_nan(a) {
        return b;
    }
    if binary32_nan(b) {
        return a;
    }
    if a & 0x7fff_ffff == 0 && b & 0x7fff_ffff == 0 {
        return if minimum { a | b } else { a & b };
    }
    let ordered = f32::from_bits(a) < f32::from_bits(b);
    if ordered == minimum { a } else { b }
}

/// Guide 12.12 V_MED3_F32: quiet NaNs take the MIN3 branch; +0/-0 compare
/// equal in the MAX3 source-position tests. Signalling NaNs are outside the
/// modeled domain because IEEE_MODE/Quiet() are not pinned by the fixtures.
fn binary32_med3(a: u32, b: u32, c: u32, offset: usize) -> Result<u32, String> {
    for x in [a, b, c] {
        if binary32_nan(x) && x & 0x0040_0000 == 0 {
            return Err(format!("{offset:#x}: signalling NaN outside median domain"));
        }
    }
    let min3 = binary32_minmax(true, binary32_minmax(true, a, b), c);
    if binary32_nan(a) || binary32_nan(b) || binary32_nan(c) {
        return Ok(min3);
    }
    let max3 = binary32_minmax(false, binary32_minmax(false, a, b), c);
    let equal = |x: u32, y: u32| f32::from_bits(x) == f32::from_bits(y);
    Ok(if equal(max3, a) {
        binary32_minmax(false, b, c)
    } else if equal(max3, b) {
        binary32_minmax(false, a, c)
    } else {
        binary32_minmax(false, a, b)
    })
}

fn vector_float(opcode: u32, a_bits: u32, b_bits: u32, offset: usize) -> Result<u32, String> {
    let refuse = |what: &str| {
        Err(format!(
            "{offset:#x}: binary32 {what} is outside the domain"
        ))
    };
    let (a, b) = (f32::from_bits(a_bits), f32::from_bits(b_bits));
    if opcode == 7 && (a == 0.0 || b == 0.0) {
        // The DX9 rule makes zero win over every operand, even a subnormal,
        // NaN or infinity. Its exact zero sign is not pinned by the guide; the
        // tests do not treat it as specified. This oracle uses the
        // multiplication sign bit.
        return Ok((a_bits ^ b_bits) & 0x8000_0000);
    }
    if a.is_subnormal() || b.is_subnormal() {
        return refuse("subnormal input");
    }
    if opcode == 15 || opcode == 16 {
        let signalling = |x: f32, bits: u32| x.is_nan() && bits & 0x0040_0000 == 0;
        if signalling(a, a_bits) || signalling(b, b_bits) {
            return refuse("signalling NaN input");
        }
        // The pseudocode's order of cases.
        return Ok(if a.is_nan() {
            b_bits
        } else if b.is_nan() {
            a_bits
        } else if a == 0.0 && b == 0.0 && a.is_sign_negative() != b.is_sign_negative() {
            if opcode == 15 {
                (-0.0f32).to_bits()
            } else {
                0.0f32.to_bits()
            }
        } else if (opcode == 15 && a < b) || (opcode == 16 && a >= b) {
            a_bits
        } else {
            b_bits
        });
    }
    if a.is_nan() || b.is_nan() {
        return refuse("NaN input");
    }
    let (wide, d) = match opcode {
        3 => (f64::from(a) + f64::from(b), a + b),
        4 => (f64::from(a) - f64::from(b), a - b),
        5 => (f64::from(b) - f64::from(a), b - a),
        _ => (f64::from(a) * f64::from(b), a * b),
    };
    if d.is_nan() {
        return refuse("NaN result");
    }
    if wide != 0.0 && wide.abs() < f64::from(f32::MIN_POSITIVE) {
        return refuse("result below 2^-126");
    }
    Ok(d.to_bits())
}

/// Guide 12.10 integer dot products (printed pages 164-165), evaluated with a
/// 64-bit exact accumulator and reduced modulo 2^32, which differs from the
/// production reference's wrapping 32-bit accumulation by construction.
fn packed_dot(opcode: u32, first: u32, second: u32, third: u32) -> u32 {
    let (lane_bits, lanes) = match opcode {
        20 | 21 => (16u32, 2u32),
        22 | 23 => (8, 4),
        24 | 25 => (4, 8),
        _ => unreachable!("not a packed dot product"),
    };
    let signed = matches!(opcode, 20 | 22 | 24);
    let mask = (1u32 << lane_bits) - 1;
    let sign = 1u32 << (lane_bits - 1);
    let mut sum = i64::from(third);
    for lane in 0..lanes {
        let shift = lane_bits * lane;
        let a = (first >> shift) & mask;
        let b = (second >> shift) & mask;
        let (a, b) = if signed {
            (
                i64::from(a) - i64::from(a & sign) * 2,
                i64::from(b) - i64::from(b & sign) * 2,
            )
        } else {
            (i64::from(a), i64::from(b))
        };
        sum += a * b;
    }
    sum.rem_euclid(1_i64 << 32) as u32
}

/// Exact binary16 value of a finite or zero half, in units of 2^-48. `None`
/// for infinities and NaNs.
fn f16_units(bits: u16) -> Option<(bool, u128)> {
    let sign = bits & 0x8000 != 0;
    let raw_exp = i32::from((bits >> 10) & 0x1f);
    let fraction = u128::from(bits & 0x3ff);
    if raw_exp == 31 {
        return None;
    }
    let (mag, exp) = if raw_exp == 0 {
        (fraction, -24)
    } else {
        (1024 + fraction, raw_exp - 25)
    };
    let shift = exp + 48;
    Some((
        sign,
        if shift >= 0 {
            mag << shift as u32
        } else {
            mag >> (-shift) as u32
        },
    ))
}

/// Rounds `sign * mag * 2^exp` to binary16 with round-to-nearest-even. The
/// caller passes an exact power-of-two-scaled integer, never a host float.
fn f16_round_exact(sign: bool, mag: u128, exp: i32) -> u16 {
    let s = if sign { 0x8000u16 } else { 0 };
    if mag == 0 {
        return s;
    }
    let h = 127 - mag.leading_zeros() as i32;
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
            let rem = mag - (mant << d);
            let half = 1u128 << (d - 1);
            if rem > half || (rem == half && mant & 1 == 1) {
                mant += 1;
            }
        } else {
            mant = mag << (-drop) as u32;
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
        value = mag << shift as u32;
    } else {
        let d = (-shift) as u32;
        if d >= 128 {
            value = 0;
        } else {
            let mut v = mag >> d;
            let rem = mag - (v << d);
            let half = 1u128 << (d - 1);
            if d > 0 && (rem > half || (rem == half && v & 1 == 1)) {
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

fn f16_is_nan(bits: u16) -> bool {
    (bits >> 10) & 0x1f == 31 && bits & 0x3ff != 0
}

fn f16_is_inf(bits: u16) -> bool {
    (bits >> 10) & 0x1f == 31 && bits & 0x3ff == 0
}

fn f16_is_zero(bits: u16) -> bool {
    bits & 0x7fff == 0
}

/// Exact binary16 operation (`opcode` 15 add, 16 multiply, 17 minimum,
/// 18 maximum) of one lane, or `None` when a NaN operand or result is outside
/// the verified domain. The implementation works from exact integers in units
/// of 2^-48 (2^-96 for products), independently of the production reference's
/// significand/exponent form.
fn f16_lane(opcode: u32, a: u16, b: u16) -> Option<u16> {
    if f16_is_nan(a) || f16_is_nan(b) {
        return None;
    }
    match opcode {
        15 => {
            let a_inf = f16_is_inf(a);
            let b_inf = f16_is_inf(b);
            if a_inf || b_inf {
                if a_inf && b_inf && (a ^ b) & 0x8000 != 0 {
                    return None;
                }
                return Some(if a_inf { a } else { b });
            }
            if f16_is_zero(a) && f16_is_zero(b) {
                return Some(if (a & b) & 0x8000 != 0 { 0x8000 } else { 0 });
            }
            if f16_is_zero(a) {
                return Some(b);
            }
            if f16_is_zero(b) {
                return Some(a);
            }
            let (sa, ua) = f16_units(a)?;
            let (sb, ub) = f16_units(b)?;
            if sa == sb {
                Some(f16_round_exact(sa, ua + ub, -48))
            } else if ua == ub {
                Some(0)
            } else if ua > ub {
                Some(f16_round_exact(sa, ua - ub, -48))
            } else {
                Some(f16_round_exact(sb, ub - ua, -48))
            }
        }
        16 => {
            let sign = (a ^ b) & 0x8000 != 0;
            let a_inf = f16_is_inf(a);
            let b_inf = f16_is_inf(b);
            if a_inf || b_inf {
                if f16_is_zero(a) || f16_is_zero(b) {
                    return None;
                }
                return Some(if sign { 0xfc00 } else { 0x7c00 });
            }
            if f16_is_zero(a) || f16_is_zero(b) {
                return Some(if sign { 0x8000 } else { 0 });
            }
            let (_, ua) = f16_units(a)?;
            let (_, ub) = f16_units(b)?;
            Some(f16_round_exact(sign, ua * ub, -96))
        }
        17 | 18 => {
            if f16_is_zero(a) && f16_is_zero(b) {
                return Some(if opcode == 17 { a | b } else { a & b });
            }
            let a_inf = f16_is_inf(a);
            let b_inf = f16_is_inf(b);
            if a_inf || b_inf {
                let a_neg = a & 0x8000 != 0;
                let b_neg = b & 0x8000 != 0;
                let less = match (a_inf, b_inf) {
                    (true, true) => !a_neg && b_neg,
                    (true, false) => a_neg,
                    (false, true) => !b_neg,
                    (false, false) => unreachable!(),
                };
                return Some(if opcode == 17 {
                    if less { a } else { b }
                } else if less {
                    b
                } else {
                    a
                });
            }
            let negative = |bits: u16| bits & 0x8000 != 0;
            let a_neg = negative(a);
            let b_neg = negative(b);
            let less = if a_neg != b_neg {
                a_neg
            } else {
                let (_, ua) = f16_units(a)?;
                let (_, ub) = f16_units(b)?;
                if a_neg { ub < ua } else { ua < ub }
            };
            Some(if opcode == 17 {
                if less { a } else { b }
            } else if less {
                b
            } else {
                a
            })
        }
        _ => unreachable!("not a packed binary16 two-source opcode"),
    }
}

/// Exact binary16 fused multiply-add of one lane, or `None` outside the domain.
fn f16_fma_lane(a: u16, b: u16, c: u16) -> Option<u16> {
    if f16_is_nan(a) || f16_is_nan(b) || f16_is_nan(c) {
        return None;
    }
    let product_sign = (a ^ b) & 0x8000 != 0;
    let a_inf = f16_is_inf(a);
    let b_inf = f16_is_inf(b);
    if a_inf || b_inf {
        if f16_is_zero(a) || f16_is_zero(b) {
            return None;
        }
        if f16_is_inf(c) && ((c & 0x8000 != 0) != product_sign) {
            return None;
        }
        return Some(if product_sign { 0xfc00 } else { 0x7c00 });
    }
    if f16_is_inf(c) {
        return Some(c);
    }
    if f16_is_zero(a) || f16_is_zero(b) {
        let zero = if product_sign { 0x8000 } else { 0 };
        return f16_lane(15, zero, c);
    }
    let (_, ua) = f16_units(a)?;
    let (_, ub) = f16_units(b)?;
    let p = ua * ub; // units of 2^-96
    if f16_is_zero(c) {
        return Some(f16_round_exact(product_sign, p, -96));
    }
    let (sc, uc) = f16_units(c)?;
    let cv = uc << 48; // 2^-48 units -> 2^-96 units
    if product_sign == sc {
        Some(f16_round_exact(product_sign, p + cv, -96))
    } else if p == cv {
        Some(0)
    } else if p > cv {
        Some(f16_round_exact(product_sign, p - cv, -96))
    } else {
        Some(f16_round_exact(sc, cv - p, -96))
    }
}

/// The two binary16 lanes of a packed form, applying the per-half selection,
/// the low/high negate masks and the [0.0, 1.0] CLAMP when set.
#[allow(clippy::too_many_arguments)] // Mirrors VOP3P operand and modifier fields.
fn packed_f16(
    opcode: u32,
    first: u32,
    second: u32,
    third: u32,
    low_neg: u8,
    high_neg: u8,
    select_low: u8,
    select_high: u8,
    clamp: bool,
) -> Result<u32, ()> {
    let mut result = 0u32;
    for half in 0..2u32 {
        let shift = 16 * half;
        let select = if half == 0 { select_low } else { select_high };
        let neg = if half == 0 { low_neg } else { high_neg };
        let apply = |value: u32, bit: u8| -> u16 {
            let chosen = (select >> bit) & 1;
            let bits = ((value >> (16 * u32::from(chosen))) & 0xffff) as u16;
            if neg & (1 << bit) != 0 {
                bits ^ 0x8000
            } else {
                bits
            }
        };
        let a = apply(first, 0);
        let b = apply(second, 1);
        let mut value = if opcode == 14 {
            let c = apply(third, 2);
            f16_fma_lane(a, b, c).ok_or(())?
        } else {
            f16_lane(opcode, a, b).ok_or(())?
        };
        if clamp {
            let raised = f16_lane(18, 0x0000, value).ok_or(())?;
            value = f16_lane(17, 0x3c00, raised).ok_or(())?;
        }
        result |= u32::from(value) << shift;
    }
    Ok(result)
}

/// Guide 12.10 packed 16-bit operation, written from the printed pseudocode.
/// Each dword carries two independent 16-bit lanes selected by OP_SEL. The
/// shifts take the low lane's count from S0[3:0] and the high lane's count from
/// S0[19:16] while shifting S1, and the arithmetic shift is a floor division of
/// the sign-extended lane. Integer results wrap at 16 bits unless CLAMP is set,
/// in which case add, subtract and multiply-add saturate to the signed or
/// unsigned 16-bit range (guide 6.5).
fn packed_integer(
    opcode: u32,
    first: u32,
    second: u32,
    select_low: u8,
    select_high: u8,
    clamp: bool,
) -> u32 {
    let signed_less = |a: u32, b: u32| (a ^ 0x8000) < (b ^ 0x8000);
    let mut packed = 0;
    for half in 0..2u32 {
        let select = if half == 0 { select_low } else { select_high };
        let pick = |word: u32, bit: u8| (word >> (16 * u32::from(bit))) & 0xffff;
        let a = pick(first, select & 1);
        let b = pick(second, (select >> 1) & 1);
        let count = a & 0xf;
        let value = match opcode {
            2 | 10 => {
                if clamp {
                    if opcode == 2 {
                        (i32::from(a as i16) + i32::from(b as i16)).clamp(-32768, 32767) as u16
                            as u32
                    } else {
                        (i64::from(a) + i64::from(b)).min(65535) as u32
                    }
                } else {
                    a.wrapping_add(b)
                }
            }
            3 | 11 => {
                if clamp {
                    if opcode == 3 {
                        (i32::from(a as i16) - i32::from(b as i16)).clamp(-32768, 32767) as u16
                            as u32
                    } else {
                        (i64::from(a) - i64::from(b)).clamp(0, 65535) as u32
                    }
                } else {
                    a.wrapping_sub(b)
                }
            }
            1 => a.wrapping_mul(b),
            7 => {
                if signed_less(a, b) {
                    b
                } else {
                    a
                }
            }
            8 => {
                if signed_less(a, b) {
                    a
                } else {
                    b
                }
            }
            12 => {
                if a >= b {
                    a
                } else {
                    b
                }
            }
            13 => {
                if a < b {
                    a
                } else {
                    b
                }
            }
            4 => b.wrapping_mul(1 << count),
            5 => b >> count,
            _ => {
                let wide = if b & 0x8000 != 0 {
                    i64::from(b) - 0x1_0000
                } else {
                    i64::from(b)
                };
                (wide.div_euclid(1_i64 << count) & 0xffff) as u32
            }
        };
        packed |= (value & 0xffff) << (16 * half);
    }
    packed
}

/// Guide 12.10 opcodes 0 and 9: per lane `S0 * S1 + S2`, wrapping at 16 bits or
/// saturating when CLAMP is set.
fn packed_multiply_add(
    opcode: u32,
    first: u32,
    second: u32,
    third: u32,
    select_low: u8,
    select_high: u8,
    clamp: bool,
) -> u32 {
    let signed = opcode == 0;
    let mut packed = 0;
    for half in 0..2u32 {
        let select = if half == 0 { select_low } else { select_high };
        let pick = |word: u32, bit: u8| (word >> (16 * u32::from(bit))) & 0xffff;
        let a = pick(first, select & 1);
        let b = pick(second, (select >> 1) & 1);
        let c = pick(third, (select >> 2) & 1);
        let value = if clamp {
            if signed {
                (i64::from(a as i16) * i64::from(b as i16) + i64::from(c as i16))
                    .clamp(-32768, 32767) as u16 as u32
            } else {
                (i64::from(a) * i64::from(b) + i64::from(c)).min(65535) as u32
            }
        } else {
            a.wrapping_mul(b).wrapping_add(c)
        };
        packed |= (value & 0xffff) << (16 * half);
    }
    packed
}

fn decode(code: &[u8]) -> Result<Vec<(usize, Insn)>, String> {
    let mut program = Vec::new();
    let mut offset = 0;
    while offset < code.len() {
        let (insn, len) = decode_one(code, offset)?;
        if matches!(insn, Insn::End) && offset + len != code.len() {
            return Err(format!("{offset:#x}: code after s_endpgm"));
        }
        program.push((offset, insn));
        offset += len;
    }
    for &(at, insn) in &program {
        if let Insn::Branch(target) | Insn::BranchScc0(target) | Insn::BranchMask { target, .. } =
            insn
            && !program.iter().any(|(boundary, _)| *boundary == target)
        {
            return Err(format!(
                "{at:#x}: branch target {target:#x} is not a boundary"
            ));
        }
    }
    Ok(program)
}

fn decode_one(code: &[u8], offset: usize) -> Result<(Insn, usize), String> {
    let first = word(code, offset)?;
    let fail = |detail: &str| format!("{offset:#x}: {detail}");

    // MTBUF encoding 111010: non-D16 x/xy/xyzw typed forms with IDXEN alone,
    // zero offsets and cache-control bits clear. Table 47 supplies the
    // component-count-matched 32-bit identity formats and whole-dword
    // 8/16-bit UNORM/SNORM formats selected below.
    if first >> 26 == 0b111010 {
        let second = word(code, offset + 4)?;
        let opcode = ((first >> 16) & 7) | (((second >> 21) & 1) << 3);
        let format = (first >> 19) & 0x7f;
        let components = match opcode & 3 {
            0 => 1_u8,
            1 => 2,
            3 => 4,
            _ => 0,
        };
        let conversion = match (components, format) {
            (1, 20..=22) | (2, 62..=64) | (4, 75..=77) => TypedConversion::Identity,
            (2, 23) => TypedConversion::Unorm16,
            (2, 24) => TypedConversion::Snorm16,
            (4, 56) => TypedConversion::Unorm8,
            (4, 57) => TypedConversion::Snorm8,
            (4, 65) => TypedConversion::Unorm16,
            (4, 66) => TypedConversion::Snorm16,
            _ => return Err(fail("typed buffer operand outside synthetic ABI")),
        };
        if opcode >= 8
            || matches!(opcode, 2 | 6)
            || first & 0xffff != 1 << 13
            || second & 0xffe0_0000 != 0x8000_0000
        {
            return Err(fail("typed buffer operand outside synthetic ABI"));
        }
        let index = second as u8;
        let data = (second >> 8) as u8;
        let resource = ((second >> 16) & 0x1f) * 4;
        let load = opcode < 4;
        if (load && resource != 0)
            || (!load && resource != 4)
            || !data.is_multiple_of(components)
            || data.checked_add(components - 1).is_none()
        {
            return Err(fail("typed buffer operand outside synthetic ABI"));
        }
        let payload_bits = u32::from(components) * conversion.width();
        let memory_words = (payload_bits / 32) as u8;
        let insn = if load {
            Insn::TypedLoad {
                data,
                index,
                components,
                memory_words,
                conversion,
            }
        } else {
            Insn::TypedStore {
                data,
                index,
                components,
                memory_words,
                conversion,
            }
        };
        return Ok((insn, 8));
    }

    // MUBUF: the bounded synthetic ABI uses IDXEN with zero immediate,
    // vector and scalar offsets. Loads and stores require GLC=0; for atomics
    // GLC selects the old-value return rather than a cache policy here.
    if first >> 26 == 0b111000 {
        let opcode = (first >> 18) & 0xff;
        if matches!(
            opcode,
            8 | 9 | 10 | 11 | 12 | 13 | 14 | 24 | 26 | 28 | 29 | 30 | 49 | 50
        ) {
            let mode = first & 0x0003_ffff;
            let idxen = 1 << 13;
            let glc = 1 << 14;
            let atomic = matches!(opcode, 49 | 50);
            if (mode != idxen && (!atomic || mode != idxen | glc)) || (!atomic && mode & glc != 0) {
                return Err(fail("buffer operand outside synthetic ABI"));
            }
            let second = word(code, offset + 4)?;
            if second & 0xffe0_0000 != 0x8000_0000 {
                return Err(fail("buffer operand outside synthetic ABI"));
            }
            let index = second as u8;
            let data = (second >> 8) as u8;
            let resource = ((second >> 16) & 0x1f) * 4;
            let returning = atomic && mode & glc != 0;
            let load_width = |width| Insn::Load { data, index, width };
            let store_width = |width| Insn::Store { data, index, width };
            let insn = match opcode {
                8 if index == 0 && resource == 0 => load_width(LoadWidth::U8),
                9 if index == 0 && resource == 0 => load_width(LoadWidth::S8),
                10 if index == 0 && resource == 0 => load_width(LoadWidth::U16),
                11 if index == 0 && resource == 0 => load_width(LoadWidth::S16),
                12 if resource == 0 => load_width(LoadWidth::Dword),
                13 if resource == 0 && data.is_multiple_of(2) => load_width(LoadWidth::Dwordx2),
                14 if resource == 0 && data.is_multiple_of(4) => load_width(LoadWidth::Dwordx4),
                24 if index == 0 && resource == 4 => store_width(StoreWidth::Byte),
                26 if index == 0 && resource == 4 => store_width(StoreWidth::Short),
                28 if resource == 4 => store_width(StoreWidth::Dword),
                29 if resource == 4 && data.is_multiple_of(2) => store_width(StoreWidth::Dwordx2),
                30 if resource == 4 && data.is_multiple_of(4) => store_width(StoreWidth::Dwordx4),
                49 if resource == 4 && data.is_multiple_of(2) => Insn::AtomicCmpSwap {
                    data,
                    index,
                    returning,
                },
                50 if resource == 4 => Insn::AtomicAdd {
                    data,
                    index,
                    returning,
                },
                _ => return Err(fail("buffer operand outside synthetic ABI")),
            };
            return Ok((insn, 8));
        }
    }
    // SCRATCH (SEG 1) loads and stores: signed immediate offset, null SADDR,
    // cache-control bits clear and no LDS route.
    if first & 0xfc00_0000 == 0xdc00_0000 && first & 0xc000 == 0x4000 {
        if first & 0x0003_3000 != 0 {
            return Err(fail("scratch operand outside the synthetic space"));
        }
        let op = (first >> 18) & 0x7f;
        let (load, width) = match op {
            8 => (true, 0_u8),
            9 => (true, 1),
            10 => (true, 2),
            11 => (true, 3),
            12 => (true, 4),
            13 => (true, 5),
            15 => (true, 6),
            14 => (true, 7),
            24 => (false, 0),
            26 => (false, 1),
            28 => (false, 4),
            29 => (false, 5),
            31 => (false, 6),
            30 => (false, 7),
            _ => return Err(fail("unsupported scratch opcode")),
        };
        let load_width = match width {
            0 => LoadWidth::U8,
            1 => LoadWidth::S8,
            2 => LoadWidth::U16,
            3 => LoadWidth::S16,
            4 => LoadWidth::Dword,
            5 => LoadWidth::Dwordx2,
            6 => LoadWidth::Dwordx3,
            _ => LoadWidth::Dwordx4,
        };
        let store_width = match width {
            0 => StoreWidth::Byte,
            1 => StoreWidth::Short,
            4 => StoreWidth::Dword,
            5 => StoreWidth::Dwordx2,
            6 => StoreWidth::Dwordx3,
            _ => StoreWidth::Dwordx4,
        };
        let second = word(code, offset + 4)?;
        let bytes = second.to_le_bytes();
        let (addr, data_field, saddr, vdst) = (bytes[0], bytes[1], bytes[2], bytes[3]);
        if saddr != 0x7d {
            return Err(fail("scratch scalar address is not null"));
        }
        if load && data_field != 0 || !load && vdst != 0 {
            return Err(fail("malformed scratch memory operands"));
        }
        let data = if load { vdst } else { data_field };
        if usize::from(data)
            + usize::from(if load {
                load_width.span()
            } else {
                store_width.span()
            })
            > 256
        {
            return Err(fail("scratch register range exceeds the file"));
        }
        let raw = first & 0xfff;
        let imm = if raw & 0x800 != 0 {
            (raw | 0xf000) as u16 as i16
        } else {
            raw as i16
        };
        return Ok((
            if load {
                Insn::ScratchLoad {
                    data,
                    addr,
                    width: load_width,
                    imm,
                }
            } else {
                Insn::ScratchStore {
                    data,
                    addr,
                    width: store_width,
                    imm,
                }
            },
            8,
        ));
    }
    // FLAT (SEG 0) and GLOBAL (SEG 2) dword and dwordx4 loads and stores:
    // zero immediate offset, null SADDR, every cache-control bit clear.
    if first & 0xfc00_0000 == 0xdc00_0000 {
        // SEG is 0 (flat) or 2 (global); OFFSET, DLC, LDS, GLC and SLC clear.
        if first & 0x0003_3fff != 0 || !matches!(first & 0xc000, 0 | 0x8000) {
            return Err(fail("flat operand outside the synthetic space"));
        }
        let op = (first >> 18) & 0x7f;
        let (load, dwords) = match op {
            12 => (true, 1_u8),
            14 => (true, 4),
            28 => (false, 1),
            30 => (false, 4),
            _ => {
                return Err(fail("unsupported flat opcode"));
            }
        };
        let second = word(code, offset + 4)?;
        let bytes = second.to_le_bytes();
        let (addr, data_field, saddr, vdst) = (bytes[0], bytes[1], bytes[2], bytes[3]);
        if saddr != 0x7d {
            return Err(fail("flat scalar address is not null"));
        }
        if load && data_field != 0 || !load && vdst != 0 {
            return Err(fail("malformed flat memory operands"));
        }
        let data = if load { vdst } else { data_field };
        if usize::from(data) + usize::from(dwords) > 256 || addr == u8::MAX {
            return Err(fail("flat register range exceeds the file"));
        }
        return Ok((
            if load {
                Insn::FlatLoad { data, addr, dwords }
            } else {
                Insn::FlatStore { data, addr, dwords }
            },
            8,
        ));
    }
    if first & 0xfe01_fe00 == 0x7e00_0200 {
        let dst = (first >> 17) as u8;
        let selector = first & 0x1ff;
        if selector <= 105 {
            return Ok((Insn::VMovFromSgpr(dst, selector as u8), 4));
        }
        if selector == 106 {
            return Ok((Insn::VMovFromVcc(dst), 4));
        }
        let (src, len) = if selector == 255 {
            (Src::Imm(word(code, offset + 4)?), 8)
        } else {
            (
                vector_source(selector).ok_or_else(|| fail("bad VOP1 source"))?,
                4,
            )
        };
        return Ok((Insn::VMov(dst, src), len));
    }
    // VOP1 integer forms: bits 31:25 = 0b0111111, VDST 24:17, OP 16:9, SRC0 8:0.
    if first >> 25 == 0b011_1111 {
        let dst = (first >> 17) as u8;
        match (first >> 9) & 0xff {
            opcode @ (5..=8
            | 10
            | 11
            | 12
            | 13
            | 14
            | 17..=20
            | 33..=36
            | 55..=59
            | 80..=83
            | 89..=95
            | 98
            | 32
            | 63
            | 64) => {
                let float_source = (33..=36).contains(&opcode)
                    || matches!(
                        opcode,
                        7 | 8 | 10 | 11 | 12 | 13 | 82 | 83 | 89..=95 | 32 | 63 | 64
                    );
                if float_source && (128..=208).contains(&(first & 0x1ff)) {
                    return Err(fail("integer inline constant as a floating-point source"));
                }
                let (src0, len) = vector_src0(code, offset, first, "VOP1")?;
                return Ok((Insn::VUnary(opcode, dst, src0), len));
            }
            // The destination field is an SGPR (s0-s105); it receives the
            // SRC0 value of lane 0 of the wave.
            2 if dst <= 105 => {
                let (src0, len) = vector_src0(code, offset, first, "VOP1")?;
                return Ok((Insn::VReadFirstLane(dst, src0), len));
            }
            // SRC0 is written back, so only a VGPR is meaningful.
            101 => {
                return match vector_src0(code, offset, first, "VOP1")? {
                    (CmpSrc::Vgpr(src0), _) => Ok((Insn::VSwap(dst, src0), 4)),
                    _ => Err(fail("v_swap_b32 needs a VGPR SRC0")),
                };
            }
            _ => {}
        }
    }
    // VOPC: bits 31:25 = 0b0111110, OP 24:17, VSRC1 16:9, SRC0 8:0.
    if first >> 25 == 0b011_1110 {
        let opcode = (first >> 17) & 0xff;
        // Guide 12.9 Table 61 opcode groups (16-bit groups lack F and T).
        let (signed, bits, relation) = match opcode {
            // Binary32 compares (#786); `signed` is unused for them.
            0..=15 => (false, 32, opcode),
            128..=135 => (true, 32, opcode - 128),
            192..=199 => (false, 32, opcode - 192),
            137..=142 => (true, 16, opcode - 136),
            169..=174 => (false, 16, opcode - 168),
            160..=167 => (true, 64, opcode - 160),
            224..=231 => (false, 64, opcode - 224),
            _ => return Err(fail("unsupported VOPC opcode")),
        };
        let (src0, len) = vector_src0(code, offset, first, "VOPC")?;
        let src1 = (first >> 9) as u8;
        // Accepted subset: no literal for 16-bit forms; 64-bit forms take an
        // even SGPR pair below VCC, a VGPR pair below v255 or an inline integer.
        let float = opcode < 16;
        let allowed = match (bits, src0) {
            // No integer inline constant for a float compare; a literal is kept.
            (32, CmpSrc::Imm(_)) if float => len == 8,
            (16 | 64, CmpSrc::Imm(_)) if len == 8 => false,
            (64, CmpSrc::Vcc) => false,
            (64, CmpSrc::Sgpr(reg)) => reg % 2 == 0 && src1 != 255,
            (64, CmpSrc::Vgpr(reg)) => reg != 255 && src1 != 255,
            (64, _) => src1 != 255,
            _ => true,
        };
        if !allowed {
            return Err(fail("unsupported VOPC operand"));
        }
        let insn = Insn::VCmp {
            dst: 106,
            relation: relation as u8,
            signed,
            float,
            bits,
            src0,
            src1,
            abs: 0,
            neg: 0,
        };
        return Ok((insn, len));
    }
    // VOP2 integer forms: bit 31 = 0, OP 30:25, VDST 24:17, VSRC1 16:9, SRC0 8:0.
    let vop2_op = (first >> 25) & 0x3f;
    if first >> 31 == 0 && matches!(vop2_op, 1 | 40..=42) {
        let (src0, len) = vector_src0(code, offset, first, "VOP2")?;
        return Ok((
            Insn::VIntVcc(vop2_op, (first >> 17) as u8, src0, (first >> 9) as u8),
            len,
        ));
    }
    // Binary32 forms: integer inline constants (128-208) are refused.
    if first >> 31 == 0
        && matches!(vop2_op, 3..=5 | 7..=8 | 15 | 16)
        && (128..=208).contains(&(first & 0x1ff))
    {
        return Err(fail("integer inline constant as a binary32 source"));
    }
    if first >> 31 == 0 && matches!(vop2_op, 3..=5 | 7..=12 | 15..=20 | 30 | 37..=39) {
        let (src0, len) = vector_src0(code, offset, first, "VOP2")?;
        let insn = Insn::VInt(vop2_op, (first >> 17) as u8, src0, (first >> 9) as u8);
        return Ok((insn, len));
    }
    // VOP2 binary16 forms: same fields as the integer forms; inline integer
    // constants are refused for the float source.
    if first >> 31 == 0
        && matches!(vop2_op, 50..=54 | 57 | 58)
        && (128..=208).contains(&(first & 0x1ff))
    {
        return Err(fail("integer inline constant as a binary16 source"));
    }
    if first >> 31 == 0 && matches!(vop2_op, 50..=54 | 57 | 58) {
        let (src0, len) = vector_src0(code, offset, first, "VOP2")?;
        return Ok((
            Insn::VF16(vop2_op, (first >> 17) as u8, src0, (first >> 9) as u8),
            len,
        ));
    }
    // VOP2 packed binary16 conversion: integer inline constants are refused
    // for the binary32 sources.
    if first >> 31 == 0 && vop2_op == 47 && (128..=208).contains(&(first & 0x1ff)) {
        return Err(fail("integer inline constant as a binary32 source"));
    }
    if first >> 31 == 0 && vop2_op == 47 {
        let (src0, len) = vector_src0(code, offset, first, "VOP2")?;
        return Ok((
            Insn::VPkrtz((first >> 17) as u8, src0, (first >> 9) as u8),
            len,
        ));
    }
    // VOP3P (guide 13.3.6, printed pages 263-265): ENCODING 0b110011 in
    // bits 31:26, VDST in bits 7:0, OP[6:0] in bits 22:16, the three 9-bit
    // source selectors and the per-half selection, negate and clamp fields.
    if first >> 26 == 0b110011 {
        let dst = first as u8;
        let mods = (first >> 8) & 0xff;
        let opcode = (first >> 16) & 0x7f;
        let second = word(code, offset + 4).map_err(|_| fail("truncated VOP3P"))?;
        let select_low = ((first >> 11) & 7) as u8;
        let select_high =
            (((second >> 27) & 1) | (((second >> 28) & 1) << 1) | (((first >> 14) & 1) << 2)) as u8;
        let clamp = first & 0x8000 != 0;
        let low_neg = ((second >> 29) & 7) as u8;
        let high_neg = (mods & 7) as u8;
        let f16 = matches!(opcode, 14..=18);
        let dot = matches!(opcode, 20..=25);
        if dot {
            if mods != 0x40 || second >> 27 != 3 {
                return Err(fail("unsupported VOP3P selection or clamp fields"));
            }
        } else {
            if !f16 && (low_neg != 0 || high_neg != 0) {
                return Err(fail("unsupported VOP3P negate modifiers"));
            }
            if clamp && !matches!(opcode, 0 | 2 | 3 | 9 | 10 | 11 | 14..=18) {
                return Err(fail("unsupported VOP3P clamp"));
            }
        }
        let src0 = second & 0x1ff;
        let src1 = (second >> 9) & 0x1ff;
        let src2 = (second >> 18) & 0x1ff;
        if src0 < 256 || src1 < 256 {
            return Err(fail("unsupported VOP3P source"));
        }
        if !dot && !matches!(opcode, 0 | 9 | 14) && src2 != 128 {
            return Err(fail("unsupported VOP3P SRC2 source"));
        }
        let (select_low, select_high) = if !dot && !matches!(opcode, 0 | 9 | 14) {
            (select_low & 0b011, (select_high & 0b011) | 0b100)
        } else {
            (select_low, select_high)
        };
        if f16 {
            if opcode == 14 {
                if src2 < 256 {
                    return Err(fail("unsupported VOP3P SRC2 source"));
                }
                return Ok((
                    Insn::VPackedF16Fma(
                        dst,
                        src0 as u8,
                        src1 as u8,
                        src2 as u8,
                        low_neg,
                        high_neg,
                        select_low,
                        select_high,
                        clamp,
                    ),
                    8,
                ));
            }
            return Ok((
                Insn::VPackedF16(
                    opcode,
                    dst,
                    src0 as u8,
                    src1 as u8,
                    low_neg,
                    high_neg,
                    select_low,
                    select_high,
                    clamp,
                ),
                8,
            ));
        }
        if dot {
            if src2 < 256 {
                return Err(fail("unsupported VOP3P source"));
            }
            return Ok((
                Insn::VPackedDot(opcode, dst, src0 as u8, src1 as u8, src2 as u8),
                8,
            ));
        }
        if !matches!(opcode, 0..=13) {
            return Err(fail("unsupported VOP3P opcode"));
        }
        if matches!(opcode, 0 | 9) {
            if src2 < 256 {
                return Err(fail("unsupported VOP3P source"));
            }
            return Ok((
                Insn::VPackedMad(
                    opcode,
                    dst,
                    src0 as u8,
                    src1 as u8,
                    src2 as u8,
                    select_low,
                    select_high,
                    clamp,
                ),
                8,
            ));
        }
        return Ok((
            Insn::VPacked(
                opcode,
                dst,
                src0 as u8,
                src1 as u8,
                select_low,
                select_high,
                clamp,
            ),
            8,
        ));
    }
    if first >> 26 == 0b110101 {
        let dst = first as u8;
        let opcode = (first >> 16) & 0x3ff;
        let second = word(code, offset + 4).map_err(|_| fail("truncated VOP3A"))?;
        let src0 = second & 0x1ff;
        let src1 = (second >> 9) & 0x1ff;
        let abs = ((first >> 8) & 7) as u8;
        let neg = ((second >> 29) & 7) as u8;
        let float_compare = matches!(opcode, 0..=15);
        if opcode == 315 {
            if first & 0xff00 != 0 || second & 0xf800_0000 != 0 || (second >> 18) & 0x1ff != 128 {
                return Err(fail("unsupported VOP3A binary16 modifiers"));
            }
            let mut literals = 0;
            let mut sources = [None, None];
            for (index, selector) in [src0, src1].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A binary16 source"));
            }
            return Ok((
                Insn::VLdexpF16(dst, sources[0].unwrap(), sources[1].unwrap()),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if opcode == 785 {
            if first & 0xff00 != 0 || second & 0xf800_0000 != 0 || (second >> 18) & 0x1ff != 128 {
                return Err(fail("unsupported VOP3A binary16 modifiers"));
            }
            let mut literals = 0;
            let mut sources = [None, None];
            for (index, selector) in [src0, src1].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A binary16 source"));
            }
            return Ok((
                Insn::VPackB32F16(dst, sources[0].unwrap(), sources[1].unwrap()),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if matches!(opcode, 843 | 849 | 852 | 855) {
            if first & 0xff00 != 0 || second & 0xf800_0000 != 0 {
                return Err(fail("unsupported VOP3A binary16 modifiers"));
            }
            let mut literals = 0;
            let mut sources = [None, None, None];
            for (index, selector) in [src0, src1, (second >> 18) & 0x1ff].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A binary16 source"));
            }
            return Ok((
                Insn::VF16TernaryVop3(
                    opcode,
                    dst,
                    sources[0].unwrap(),
                    sources[1].unwrap(),
                    sources[2].unwrap(),
                ),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if opcode == 343 {
            if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
                return Err(fail("unsupported VOP3A output modifiers"));
            }
            let src2 = (second >> 18) & 0x1ff;
            let mut literals = 0;
            let mut sources = [None, None, None];
            for (index, selector) in [src0, src1, src2].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A float source"));
            }
            return Ok((
                Insn::VTernaryVop3(
                    dst,
                    sources[0].unwrap(),
                    sources[1].unwrap(),
                    sources[2].unwrap(),
                    abs,
                    neg,
                ),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if matches!(opcode, 306..=310 | 313 | 314) {
            if first & 0xff00 != 0 || second & 0xf800_0000 != 0 || (second >> 18) & 0x1ff != 128 {
                return Err(fail("unsupported VOP3A binary16 modifiers"));
            }
            let mut literals = 0;
            let mut sources = [None, None];
            for (index, selector) in [src0, src1].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A binary16 source"));
            }
            return Ok((
                Insn::VF16Vop3(opcode, dst, sources[0].unwrap(), sources[1].unwrap()),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if opcode == 263 {
            // V_MUL_LEGACY_F32: the scoped float source domain is wider than
            // the integer encodings, but OP_SEL/CLAMP/OMOD and SRC2 stay refused.
            if first & 0xf800 != 0 || second & 0x1800_0000 != 0 {
                return Err(fail("unsupported VOP3A output modifiers"));
            }
            if (second >> 18) & 0x1ff != 128 || abs & 4 != 0 || neg & 4 != 0 {
                return Err(fail("unsupported VOP3A SRC2 or modifier"));
            }
            let mut literals = 0;
            let mut sources = [None, None];
            for (index, selector) in [src0, src1].into_iter().enumerate() {
                sources[index] = match selector {
                    0..=105 => Some(CmpSrc::Sgpr(selector as u8)),
                    106 => Some(CmpSrc::Vcc),
                    256..=511 => Some(CmpSrc::Vgpr(selector as u8)),
                    255 => {
                        literals += 1;
                        Some(CmpSrc::Imm(
                            word(code, offset + 8).map_err(|_| fail("truncated VOP3A literal"))?,
                        ))
                    }
                    _ => None,
                };
            }
            if literals > 1 || sources.iter().any(Option::is_none) {
                return Err(fail("unsupported VOP3A float source"));
            }
            return Ok((
                Insn::VFloatVop3(7, dst, sources[0].unwrap(), sources[1].unwrap(), abs, neg),
                if literals == 0 { 8 } else { 12 },
            ));
        }
        if opcode == 257 {
            if first & 0xff00 != 0
                || second >> 27 != 0
                || src0 < 256
                || src1 < 256
                || (second >> 18) & 0x1ff != 106
            {
                return Err(fail(
                    "unsupported VOP3A conditional-select modifiers or sources",
                ));
            }
            return Ok((
                Insn::VIntVcc(1, dst, CmpSrc::Vgpr(src0 as u8), src1 as u8),
                8,
            ));
        }
        if matches!(opcode, 296..=298) {
            if first & 0x8000 != 0
                || (first >> 8) & 0x7f != 106
                || second >> 27 != 0
                || src0 < 256
                || src1 < 256
                || (second >> 18) & 0x1ff != 106
            {
                return Err(fail("unsupported VOP3SDST carry modifiers or sources"));
            }
            return Ok((
                Insn::VIntVcc(opcode - 256, dst, CmpSrc::Vgpr(src0 as u8), src1 as u8),
                8,
            ));
        }
        if matches!(
            opcode,
            328..=330
                | 334
                | 335
                | 338
                | 339
                | 341
                | 342
                | 344
                | 345
                | 838
                | 839
                | 877
                | 879
                | 881
                | 882
        ) {
            let src2 = (second >> 18) & 0x1ff;
            if first & 0xff00 != 0 || second >> 27 != 0 || src0 < 256 || src1 < 256 || src2 < 256 {
                return Err(fail(
                    "unsupported VOP3A integer ternary modifiers or sources",
                ));
            }
            return Ok((
                Insn::VInt3(opcode, dst, src0 as u8, src1 as u8, src2 as u8),
                8,
            ));
        }
        if matches!(
            opcode,
            389 | 390 | 394 | 395 | 396 | 397 | 401..=404 | 417..=420 | 439..=443
                | 464..=467 | 473..=479
        ) {
            if first & 0xff00 != 0
                || second >> 27 != 0
                || src0 < 256
                || src1 != 128
                || (second >> 18) & 0x1ff != 128
            {
                return Err(fail("unsupported VOP3A unary modifiers or sources"));
            }
            return Ok((Insn::VUnary(opcode - 384, dst, CmpSrc::Vgpr(src0 as u8)), 8));
        }
        // RDNA 2 ISA §12.7.1 re-encodes VOP2 as VOP3. These forms have two
        // operands, so the unused SRC2 may carry the zero selector or the
        // assembler's inline-zero selector (the decoder's VGPR2 and compare
        // arms admit both) in this reviewed subset.
        let unused_src2 = (second >> 18) & 0x1ff;
        // FP arithmetic ops tolerate CLAMP (first-word bit 15), a no-op
        // there per guide §6.5; compares/integer ops stay strict.
        let modifier_mask = if matches!(opcode, 259..=261 | 264 | 271..=272) {
            0x7800
        } else {
            0xf800
        };
        if first & modifier_mask != 0
            || second & 0x1800_0000 != 0
            || (second >> 18) & 0x1ff != 128
            || src0 < 256
            || src1 < 256
            || abs & 4 != 0
            || neg & 4 != 0
            || (!float_compare && (abs != 0 || neg != 0))
        {
            return Err(fail("unsupported VOP3A modifiers or sources"));
        }
        // Guide §§3.9, 12.7.1 and 12.9.1: re-encoded VOP2 writes a VGPR,
        // while VOPC uses the destination field for the scalar mask.
        let (src0, src1) = (src0 as u8, src1 as u8);
        let insn = match opcode {
            128..=135 | 137..=142 | 169..=174 | 192..=199 if dst <= 106 => Insn::VCmp {
                dst,
                relation: (opcode % 8) as u8,
                signed: opcode < 169,
                float: false,
                bits: if matches!(opcode, 137..=142 | 169..=174) {
                    16
                } else {
                    32
                },
                src0: CmpSrc::Vgpr(src0),
                src1,
                abs,
                neg,
            },
            160..=167 | 224..=231 if dst <= 106 && src0 != 255 && src1 != 255 => Insn::VCmp {
                dst,
                relation: (opcode % 8) as u8,
                signed: opcode < 200,
                float: false,
                bits: 64,
                src0: CmpSrc::Vgpr(src0),
                src1,
                abs,
                neg,
            },
            0..=15 if dst <= 106 => Insn::VCmp {
                dst,
                relation: opcode as u8,
                signed: false,
                float: true,
                bits: 32,
                src0: CmpSrc::Vgpr(src0),
                src1,
                abs,
                neg,
            },
            259..=261 | 264 | 271..=272 => Insn::VFloatVop3(
                opcode - 256,
                dst,
                CmpSrc::Vgpr(src0),
                CmpSrc::Vgpr(src1),
                0,
                0,
            ),
            278 => Insn::VShiftRight(dst, src0, src1),
            280 => Insn::VShiftRightArithmetic(dst, src0, src1),
            282 => Insn::VShiftLeft(dst, src0, src1),
            283 => Insn::VAnd(dst, src0, src1),
            284 => Insn::VOr(dst, src0, src1),
            285 => Insn::VXor(dst, src0, src1),
            293 => Insn::VAddNc(dst, src0, src1),
            265..=268 | 273..=276 | 286 | 294..=295 | 361..=362 | 364 => {
                Insn::VInt(opcode - 256, dst, CmpSrc::Vgpr(src0), src1)
            }
            _ => return Err(fail("unsupported VOP3A opcode or destination")),
        };
        return Ok((insn, 8));
    }
    // SOP1: ENCODING 0b10_1111101 in bits 23-31, SDST 16-22, OP 8-15.
    let sop1_op = (first >> 8) & 0xff;
    if first >> 23 == 0b1_0111_1101
        && matches!(sop1_op, 7 | 11 | 13 | 15 | 17 | 19 | 21 | 23 | 25 | 26 | 52)
    {
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(fail("unsupported SOP1 destination"));
        }
        let selector = first as u8;
        if matches!(selector, 106 | 107) {
            return Err(fail("VCC is outside the unary integer source domain"));
        }
        let (src, len) = scalar_source(code, offset, selector)?;
        return Ok((Insn::SUnary(sop1_op, dst, src), len));
    }
    // The twelve SAVEEXEC and WREXEC forms share the SOP1 encoding. Guide
    // 12.3, printed pages 120-122: the destination is a normal SGPR, so
    // EXEC_LO and EXEC_HI are refused as destinations.
    if first >> 23 == 0b1_0111_1101 && (60..=71).contains(&sop1_op) {
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(fail("unsupported SOP1 destination"));
        }
        let (src, len) = scalar_source(code, offset, first as u8)?;
        return Ok((Insn::SSaveExec(sop1_op, dst, src), len));
    }
    if first & 0xff80_ff00 == 0xbe80_0300 {
        let dst = ((first >> 16) & 0x7f) as u8;
        if !matches!(dst, 0..=107 | 124 | 126..=127) {
            return Err(fail("unsupported SOP1 destination"));
        }
        let (src, len) = scalar_source(code, offset, first as u8)?;
        return Ok((Insn::SMov(dst, src), len));
    }
    // SOPK: ENCODING 0b1011 in bits 28-31, OP 23-27, SDST 16-22, SIMM16 0-15
    // (guide 13.1.2). Guide 12.2: no literal dword may follow.
    if first >> 28 == 0b1011 && matches!((first >> 23) & 0x1f, 0 | 2..=16) {
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(fail("unsupported SOPK register"));
        }
        return Ok((Insn::SImm((first >> 23) & 0x1f, dst, first as u16), 4));
    }
    // SOP2: ENCODING 0b10 in bits 30-31, OP in bits 23-29, SDST in 16-22.
    if first >> 30 == 0b10
        && matches!(
            (first >> 23) & 0x7f,
            0..=10
                | 14
                | 16
                | 18
                | 20
                | 22
                | 24
                | 26
                | 28
                | 30
                | 32
                | 34
                | 36
                | 38..=40
                | 44
                | 46..=49
                | 53
                | 54
        )
    {
        let dst = ((first >> 16) & 0x7f) as u8;
        if dst > 105 {
            return Err(fail("unsupported SOP2 destination"));
        }
        let (a, b) = (first as u8, (first >> 8) as u8);
        if a == 255 && b == 255 {
            return Err(fail("two scalar literals"));
        }
        let (sa, la) = scalar_source(code, offset, a)?;
        let (sb, lb) = scalar_source(code, offset, b)?;
        return Ok((Insn::SAlu((first >> 23) & 0x7f, dst, sa, sb), la.max(lb)));
    }
    // SOPC: ENCODING 0b10_1111110 in bits 23-31, OP in 16-22.
    if first >> 23 == 0b1_0111_1110 && (first >> 16) & 0x7f <= 11 {
        let a = first as u8;
        let b = (first >> 8) as u8;
        if a == 255 && b == 255 {
            return Err(fail("two scalar literals"));
        }
        let (sa, la) = scalar_source(code, offset, a)?;
        let (sb, lb) = scalar_source(code, offset, b)?;
        return Ok((Insn::SCmp((first >> 16) & 0x7f, sa, sb), la.max(lb)));
    }
    // SOPC register-only forms: bit tests opcodes 12-15 (B32 then B64) and
    // 64-bit unsigned equality compares opcodes 18-19. Wide forms read even
    // register pairs; neither admits inline constants or literals.
    if first >> 23 == 0b1_0111_1110 && matches!((first >> 16) & 0x7f, 12..=15 | 18..=19) {
        let opcode = (first >> 16) & 0x7f;
        let a = first as u8;
        let b = (first >> 8) as u8;
        let bit_test = opcode <= 15;
        let (a_valid, b_valid) = if bit_test {
            if opcode >= 14 {
                (a <= 104 && a.is_multiple_of(2), b <= 105)
            } else {
                (a <= 105, b <= 105)
            }
        } else {
            (
                a <= 104 && a.is_multiple_of(2),
                b <= 104 && b.is_multiple_of(2),
            )
        };
        if !a_valid || !b_valid {
            return Err(fail("unsupported SOPC source selector"));
        }
        let insn = if bit_test {
            Insn::SBitCmp(opcode, a, b)
        } else {
            Insn::SCmp64(opcode, a, b)
        };
        return Ok((insn, 4));
    }
    if first & 0xffff_0000 == 0xbf82_0000 {
        return Ok((Insn::Branch(branch_target(first, offset)?), 4));
    }
    if first & 0xffff_0000 == 0xbf84_0000 {
        return Ok((Insn::BranchScc0(branch_target(first, offset)?), 4));
    }
    let tested_register = match first >> 16 {
        0xbf86 | 0xbf87 => Some(106),
        0xbf88 | 0xbf89 => Some(126),
        _ => None,
    };
    if let Some(register) = tested_register {
        return Ok((
            Insn::BranchMask {
                target: branch_target(first, offset)?,
                register,
                nonzero: first >> 16 & 1 == 1,
            },
            4,
        ));
    }
    for (mask, value, kind) in [
        (0xfe00_0000, 0x3600_0000u32, 0u8),
        (0xfe00_0000, 0x3a00_0000, 1),
        (0xfe00_0000, 0x3800_0000, 4),
        (0xfe00_0000, 26 << 25, 5),
        (0xfe00_0000, 22 << 25, 6),
        (0xfe00_0000, 24 << 25, 7),
    ] {
        if first & mask == value {
            if first & 0x100 == 0 {
                let (src0, len) = vector_src0(code, offset, first, "VOP2")?;
                return Ok((
                    Insn::VInt(
                        (first >> 25) & 0x3f,
                        (first >> 17) as u8,
                        src0,
                        (first >> 9) as u8,
                    ),
                    len,
                ));
            }
            let dst = (first >> 17) as u8;
            let a = first as u8;
            let b = (first >> 9) as u8;
            let insn = match kind {
                0 => Insn::VAnd(dst, a, b),
                1 => Insn::VXor(dst, a, b),
                4 => Insn::VOr(dst, a, b),
                5 => Insn::VShiftLeft(dst, a, b),
                6 => Insn::VShiftRight(dst, a, b),
                _ => Insn::VShiftRightArithmetic(dst, a, b),
            };
            return Ok((insn, 4));
        }
    }
    if first & 0xffff_0000 == 0xbf8c_0000 {
        return match first {
            0xbf8c_3f70 => Ok((Insn::WaitRead, 4)),
            0xbf8c_c07f => Ok((Insn::WaitScalar, 4)),
            _ => Err(fail("waitcnt not vmcnt(0) or lgkmcnt(0)")),
        };
    }
    if first & 0xff80_0000 == 0xbb80_0000 {
        if first != 0xbbfd_0000 {
            return Err(fail("waitcnt_vscnt not null,0"));
        }
        return Ok((Insn::WaitWrite, 4));
    }
    if first & 0xffff_0000 == 0xbf81_0000 {
        if first != 0xbf81_0000 {
            return Err(fail("endpgm immediate"));
        }
        return Ok((Insn::End, 4));
    }
    // SMEM s_buffer_load_dword/_x2/_x4 (guide 13.2.1, Tables 73 and 74). The
    // synthetic ABI uses the input buffer as s[0:3] with no additional offset.
    if first & 0xff00_0000 == 0xf400_0000 {
        let opcode = (first >> 16) & 0xff;
        let dwords = match opcode {
            0x20 => 1u8,
            0x24 => 2,
            0x28 => 4,
            _ => return Err(fail("unsupported scalar load width")),
        };
        let low = first & 0xff;
        let middle = (first >> 8) & 0x1f;
        let data = ((middle << 2) | (low >> 6)) as u8;
        let resource = ((low & 0x3f) * 2) as u8;
        let second = word(code, offset + 4)?;
        let byte_offset = second & 0x00ff_ffff;
        let selector = (second >> 24) as u8;
        if resource != 0 || selector >> 1 != 125 {
            return Err(fail("scalar load outside the synthetic ABI"));
        }
        if u16::from(data) + u16::from(dwords) > 106 {
            return Err(fail("scalar load register span"));
        }
        return Ok((
            Insn::SLoad {
                dst: data,
                dwords,
                offset: byte_offset,
            },
            8,
        ));
    }
    // DS (guide 13.5): LDS only, reserved bit 16 and GDS bit 17 clear.
    if first >> 26 == 0x36 {
        if first & 0x0003_0000 != 0 {
            return Err(fail("unsupported DS encoding"));
        }
        let second = word(code, offset + 4).map_err(|_| fail("truncated DS"))?;
        let opcode = ((first >> 18) & 0xff) as u8;
        let [addr, data0, data1, vdst] = second.to_le_bytes();
        let off0 = (first & 0xff) as u8;
        let off1 = ((first >> 8) & 0xff) as u8;
        let combined = (first & 0xffff) as u16;
        let insn = match opcode {
            1..=11 | 33..=43 | 45 if data1 == 0 && (opcode >= 33 || vdst == 0) => {
                Insn::DsAtomic32 {
                    addr,
                    data: data0,
                    extra: None,
                    dst: (opcode >= 33).then_some(vdst),
                    offset: combined,
                    opcode,
                }
            }
            21 | 85 if data1 == 0 && (opcode == 85 || vdst == 0) => Insn::DsAtomic32 {
                addr,
                data: data0,
                extra: None,
                dst: (opcode == 85).then_some(vdst),
                offset: combined,
                opcode,
            },
            12 | 16 | 17 | 44 | 48 | 49 if opcode >= 44 || vdst == 0 => Insn::DsAtomic32 {
                addr,
                data: data0,
                extra: Some(data1),
                dst: (opcode >= 44).then_some(vdst),
                offset: combined,
                opcode,
            },
            78 | 79 | 119 | 120 => {
                let load = opcode >= 119;
                if load && (vdst > 252 || data0 != 0 || data1 != 0)
                    || !load
                        && (vdst != 0 || data0 == u8::MAX || (off0 != off1 && data1 == u8::MAX))
                {
                    return Err(fail(
                        "unsupported qword pair operand span or unused DS field",
                    ));
                }
                let scale = if matches!(opcode, 79 | 120) { 512 } else { 8 };
                Insn::DsQwordPair {
                    addr,
                    data: if load { vdst } else { data0 },
                    second_input: (!load).then_some(data1),
                    byte_offsets: [u32::from(off0), u32::from(off1)].map(|raw| raw * scale),
                }
            }
            77 | 118 | 222..=223 | 254..=255 => {
                let load = matches!(opcode, 118 | 254 | 255);
                if data1 != 0 || (load && data0 != 0) || (!load && vdst != 0) {
                    return Err(fail("unused wide DS field is nonzero"));
                }
                let words = match opcode {
                    77 | 118 => 2,
                    222 | 254 => 3,
                    _ => 4,
                };
                let data = if load { vdst } else { data0 };
                if u16::from(data) + u16::from(words) > 256 {
                    return Err(fail("wide DS register span exceeds v255"));
                }
                Insn::DsWide {
                    addr,
                    data,
                    byte_offset: combined,
                    words,
                    load,
                }
            }
            0 => Insn::Ds(4, addr, data0, 0, combined, 0),
            13 => Insn::Ds(0, addr, data0, 0, combined, 0),
            14 => Insn::Ds(
                1,
                addr,
                data0,
                data1,
                u16::from(off0) << 2,
                u16::from(off1) << 2,
            ),
            15 if vdst == 0 => Insn::Ds(
                1,
                addr,
                data0,
                data1,
                u16::from(off0) << 8,
                u16::from(off1) << 8,
            ),
            30 | 31 | 160 | 161 if data1 == 0 && vdst == 0 => Insn::DsWriteNarrow {
                addr,
                data: data0,
                offset: combined,
                bytes: 1 + (opcode & 1),
                source_hi: opcode >= 160,
            },
            32 => Insn::Ds(5, addr, vdst, data0, combined, 0),
            54 => Insn::Ds(2, addr, vdst, 0, combined, 0),
            46 | 47 if vdst != u8::MAX => {
                let shift = if opcode == 46 { 2 } else { 8 };
                Insn::DsExchangePair {
                    addr,
                    dst: vdst,
                    input: [data0, data1],
                    byte_offsets: [u16::from(off0) << shift, u16::from(off1) << shift],
                }
            }
            55 if vdst != u8::MAX => {
                Insn::Ds(3, addr, vdst, 0, u16::from(off0) << 2, u16::from(off1) << 2)
            }
            56 if vdst != u8::MAX && data0 == 0 && data1 == 0 => {
                Insn::Ds(3, addr, vdst, 0, u16::from(off0) << 8, u16::from(off1) << 8)
            }
            53 if data0 == 0 && data1 == 0 => {
                if combined & 0xe000 == 0xc000 && combined & 0x1f != 0 {
                    return Err(fail("unsupported masked DS_SWIZZLE rotate"));
                }
                Insn::DsSwizzle {
                    dst: vdst,
                    data: addr,
                    pattern: combined,
                }
            }
            178 | 179 if data1 == 0 => Insn::DsPermute {
                dst: vdst,
                addr,
                data: data0,
                immediate: combined,
                scatter: opcode == 178,
            },
            176 if addr == 0 && data1 == 0 && vdst == 0 => Insn::DsAddTid {
                data: data0,
                immediate: combined,
                load: false,
            },
            177 if addr == 0 && data0 == 0 && data1 == 0 => Insn::DsAddTid {
                data: vdst,
                immediate: combined,
                load: true,
            },
            57..=60 | 162..=167 if data0 == 0 && data1 == 0 => Insn::DsNarrow {
                addr,
                dst: vdst,
                offset: combined,
                opcode,
            },
            _ => return Err(fail("unsupported DS opcode or destination")),
        };
        return Ok((insn, 8));
    }
    if first == 0xbf8a_0000 {
        return Ok((Insn::Barrier, 4));
    }
    // MIMG (guide 8.2 and 13.9 Table 100, printed page 277): byte 3 (bits
    // 24-31) carries the ENCODING 0b111100, opcode bit 6 and SLC clear. Only
    // the bounded typed, query, explicit-LOD sample and gather forms are accepted.
    if (first >> 24) & 0xfe == 0xf0 {
        let opcode = ((first & 1) << 7) | ((first >> 18) & 0x7f);
        enum MimgKind {
            Load { explicit_mip: bool },
            Store { explicit_mip: bool },
            ResInfo,
            Sample { explicit_lod: bool, biased: bool },
            SampleD,
            Gather4,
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
            _ => return Err(fail("unsupported MIMG opcode")),
        };
        let typed = matches!(
            kind,
            MimgKind::Load { .. } | MimgKind::Store { .. } | MimgKind::ResInfo
        );
        // Non-NSA, DIM 2D, DLC/GLC/DA/R128/TFE/LWE and the reserved bit clear,
        // DMASK nonzero. Samples use normalized addresses; typed integer texel
        // operations require the UNORM encoding bit.
        let expected = if typed { 0x1008 } else { 0x8 };
        let dmask_bits = ((first >> 8) & 0xf) as u8;
        if first & 0x0203_f0fe != expected
            || dmask_bits == 0
            || (matches!(kind, MimgKind::ResInfo) && dmask_bits != 0xf)
            || (matches!(kind, MimgKind::Gather4) && !dmask_bits.is_power_of_two())
        {
            return Err(fail("unsupported MIMG encoding or data mask"));
        }
        let second = word(code, offset + 4).map_err(|_| fail("truncated MIMG"))?;
        if second & 0xfc00_0000 != 0 {
            return Err(fail("unsupported MIMG A16/D16"));
        }
        let dmask = dmask_bits;
        let coord = (second & 0xff) as u8;
        let dst = ((second >> 8) & 0xff) as u8;
        let resource = (((second >> 16) & 0x1f) * 4) as u8;
        let sampler = (((second >> 21) & 0x1f) * 4) as u8;
        if resource > 98 || (!typed && sampler > 102) || (typed && sampler != 0) {
            return Err(fail("unsupported MIMG descriptor registers"));
        }
        let components = if matches!(kind, MimgKind::Gather4) {
            4
        } else {
            u16::from(dmask.count_ones() as u8)
        };
        let address = match kind {
            MimgKind::Load { explicit_mip } if explicit_mip => 3,
            MimgKind::Load { .. } => 2,
            MimgKind::Store { explicit_mip } if explicit_mip => 3,
            MimgKind::Store { .. } => 2,
            MimgKind::ResInfo => 1,
            MimgKind::Gather4 => 2,
            MimgKind::SampleD => 6,
            MimgKind::Sample { explicit_lod, .. } if explicit_lod => 3,
            MimgKind::Sample { .. } => 2,
        };
        if u16::from(dst) + components - 1 > 255 || u16::from(coord) + address - 1 > 255 {
            return Err(fail("unsupported MIMG register span"));
        }
        return Ok((
            match kind {
                MimgKind::Load { explicit_mip } => Insn::ImageLoad {
                    dst,
                    coord,
                    resource,
                    dmask,
                    explicit_mip,
                },
                MimgKind::Store { explicit_mip } => Insn::ImageStore {
                    data: dst,
                    coord,
                    resource,
                    dmask,
                    explicit_mip,
                },
                MimgKind::ResInfo => Insn::ImageGetResInfo {
                    dst,
                    coord,
                    resource,
                    dmask,
                },
                MimgKind::SampleD => Insn::ImageSampleD {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                MimgKind::Gather4 => Insn::ImageGather4 {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                },
                MimgKind::Sample {
                    explicit_lod,
                    biased,
                } => Insn::ImageSample {
                    dst,
                    coord,
                    resource,
                    sampler,
                    dmask,
                    explicit_lod,
                    biased,
                },
            },
            8,
        ));
    }
    Err(fail("unsupported opcode"))
}

/// SRC0 (bits 8:0 of `first`) of a VOPC or VOP2 integer word: an SGPR,
/// `vcc_lo`, an inline integer, a literal dword or a VGPR.
fn vector_src0(
    code: &[u8],
    offset: usize,
    first: u32,
    what: &str,
) -> Result<(CmpSrc, usize), String> {
    let selector = first & 0x1ff;
    Ok(match selector {
        0..=105 => (CmpSrc::Sgpr(selector as u8), 4),
        106 => (CmpSrc::Vcc, 4),
        128..=192 => (CmpSrc::Imm(selector - 128), 4),
        193..=208 => (CmpSrc::Imm(192u32.wrapping_sub(selector)), 4),
        255 => (
            CmpSrc::Imm(
                word(code, offset + 4)
                    .map_err(|_| format!("{offset:#x}: truncated {what} literal"))?,
            ),
            8,
        ),
        256..=511 => (CmpSrc::Vgpr(selector as u8), 4),
        _ => return Err(format!("{offset:#x}: bad {what} source")),
    })
}

fn vector_source(selector: u32) -> Option<Src> {
    match selector {
        128..=192 => Some(Src::Imm(selector - 128)),
        193..=208 => Some(Src::Imm(192u32.wrapping_sub(selector))),
        242 => Some(Src::Imm(0x3f80_0000)),
        256..=511 => Some(Src::Reg(selector as u8)),
        _ => None,
    }
}

fn scalar_source(code: &[u8], offset: usize, selector: u8) -> Result<(Src, usize), String> {
    match selector {
        0..=107 => Ok((Src::Reg(selector), 4)),
        128..=192 => Ok((Src::Imm(u32::from(selector - 128)), 4)),
        193..=208 => Ok((Src::Imm(192u32.wrapping_sub(u32::from(selector))), 4)),
        255 => Ok((Src::Imm(word(code, offset + 4)?), 8)),
        _ => Err(format!("{offset:#x}: bad scalar source")),
    }
}

fn branch_target(first: u32, offset: usize) -> Result<usize, String> {
    let displacement = first as u16 as i16;
    usize::try_from(offset as i64 + 4 + i64::from(displacement) * 4)
        .map_err(|_| format!("{offset:#x}: branch target outside stream"))
}

fn word(code: &[u8], offset: usize) -> Result<u32, String> {
    let bytes = code
        .get(offset..offset + 4)
        .ok_or_else(|| format!("{offset:#x}: truncated instruction"))?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

/// Exact binary16 to binary32 conversion (guide 12.8), without host floats:
/// zero, subnormal, normal and infinity keep their exact value; NaN is
/// outside the verified domain.
fn f16_to_f32_independent(half: u16) -> Option<u32> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    let sign = u32::from(negative) << 31;
    if raw_exp == 0x1f {
        if fraction != 0 {
            return None;
        }
        return Some(sign | 0x7f80_0000);
    }
    if raw_exp == 0 && fraction == 0 {
        return Some(sign);
    }
    // Normalize through the value's highest set bit, using integer division by
    // powers of two rather than host floating-point conversions.
    let (significand, exponent) = if raw_exp == 0 {
        let mut value = fraction;
        let mut exponent = -24;
        while value % 2 == 0 {
            value /= 2;
            exponent += 1;
        }
        (value, exponent)
    } else {
        (fraction + 1024, i32::from(raw_exp) - 25)
    };
    let top = 31 - significand.leading_zeros();
    let unbiased = exponent + top as i32;
    let mantissa = (significand << (23 - top)) & 0x7f_ffff;
    Some(sign | (((unbiased + 127) as u32) << 23) | mantissa)
}

/// Round `sign * magnitude * 2^exponent` to binary16 with round-to-nearest-even
/// and the guide's denormal mode, using integer division and remainders.
fn f16_round_independent(negative: bool, magnitude: u128, exponent: i32) -> u16 {
    let sign = if negative { 0x8000u16 } else { 0 };
    if magnitude == 0 {
        return sign;
    }
    let top = 127 - magnitude.leading_zeros() as i32;
    let value_exp = exponent + top;
    if value_exp > 15 {
        return sign | 0x7c00;
    }
    let (mut mantissa, mut value_exp) = if value_exp >= -14 {
        let drop = top - 10;
        if drop > 0 {
            let divisor = 1u128 << drop as u32;
            let quotient = magnitude / divisor;
            let remainder = magnitude % divisor;
            let twice = remainder * 2;
            let rounded =
                quotient + u128::from(twice > divisor || (twice == divisor && quotient % 2 == 1));
            (rounded, value_exp)
        } else {
            (magnitude << (-drop) as u32, value_exp)
        }
    } else {
        // Subnormal result: round the exact value to a multiple of 2^-24.
        let shift = exponent + 24;
        let (quotient, remainder, divisor) = if shift >= 0 {
            (magnitude << shift as u32, 0u128, 1u128)
        } else {
            let divisor = 1u128 << (-shift) as u32;
            (magnitude / divisor, magnitude % divisor, divisor)
        };
        let twice = remainder * 2;
        let rounded = quotient
            + u128::from(shift < 0 && (twice > divisor || (twice == divisor && quotient % 2 == 1)));
        return if rounded > 1023 {
            sign | 0x0400
        } else {
            sign | rounded as u16
        };
    };
    if mantissa == 0x800 {
        mantissa = 0x400;
        value_exp += 1;
    }
    if value_exp > 15 {
        return sign | 0x7c00;
    }
    sign | (((value_exp + 15) as u16) << 10) | ((mantissa & 0x3ff) as u16)
}

/// Exact binary32 to binary16 conversion (guide 12.8) on the pinned
/// round-to-nearest-even and allow-denormals mode. NaN is outside the domain.
fn f32_to_f16_independent(bits: u32) -> Option<u16> {
    let negative = bits & 0x8000_0000 != 0;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return if fraction != 0 {
            None
        } else {
            Some(if negative { 0xfc00 } else { 0x7c00 })
        };
    }
    if raw_exp == 0 {
        // Every binary32 subnormal is far below the binary16 range.
        return Some(if negative { 0x8000 } else { 0 });
    }
    Some(f16_round_independent(
        negative,
        u128::from(fraction | 0x80_0000),
        raw_exp as i32 - 127 - 23,
    ))
}

/// Truncating binary32 to 32-bit integer conversion with saturation and the
/// guide's NaN-to-zero rule (12.8, page 138), using exact integer shifts and
/// division rather than a host float cast.
fn f32_to_int_independent(bits: u32, signed: bool) -> u32 {
    let negative = bits & 0x8000_0000 != 0;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = u64::from(bits & 0x7f_ffff);
    if raw_exp == 0xff {
        return if fraction != 0 {
            0
        } else if signed {
            if negative { 0x8000_0000 } else { 0x7fff_ffff }
        } else if negative {
            0
        } else {
            0xffff_ffff
        };
    }
    if raw_exp == 0 || (negative && !signed) {
        return 0;
    }
    let exponent = raw_exp as i32 - 127;
    if exponent < 0 {
        return 0;
    }
    // Every value at or above the destination limit saturates before the exact
    // integer shift could leave the 64-bit magnitude.
    let limit = if signed { 31 } else { 32 };
    if exponent >= limit {
        return if signed {
            if negative { 0x8000_0000 } else { 0x7fff_ffff }
        } else {
            0xffff_ffff
        };
    }
    let magnitude = fraction + (1u64 << 23);
    let value = if exponent >= 23 {
        magnitude << (exponent - 23) as u32
    } else {
        magnitude >> (23 - exponent) as u32
    };
    if signed {
        if negative {
            if value >= 0x8000_0000 {
                0x8000_0000
            } else {
                (0x1_0000_0000u64 - value) as u32
            }
        } else {
            value.min(0x7fff_ffff) as u32
        }
    } else {
        value.min(0xffff_ffff) as u32
    }
}

/// The exact 4-bit signed offset table of guide 12.8 (page 139), encoded from
/// the printed values as sign, integer and fraction bits.
fn i4_to_f32_independent(value: u32) -> u32 {
    let nibble = value & 0xf;
    let negative = nibble & 0x8 != 0;
    let magnitude = if negative { 16 - nibble } else { nibble };
    if magnitude == 0 {
        return 0;
    }
    let top = 31 - magnitude.leading_zeros();
    let exponent = 123 + top;
    let fraction = (magnitude << (23 - top)) & 0x7f_ffff;
    (u32::from(negative) << 31) | (exponent << 23) | fraction
}

/// Independent binary16 rounding to an integral value (guide 12.8, printed
/// page 148): the exact rational value is formed over a power-of-two
/// denominator and floor/ceil/trunc are integer divisions. Mode 0 truncates,
/// 1 floors, 2 ceilings and 3 follows the printed round-to-nearest-even
/// pseudocode. NaN is outside the verified domain.
fn f16_integral_independent(half: u16, mode: u8) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 { None } else { Some(half) };
    }
    if raw_exp == 0 && fraction == 0 {
        return Some(half);
    }
    // Exact magnitude = numerator / 2^denominator_bits.
    let (numerator, denominator_bits) = if raw_exp == 0 {
        (i128::from(fraction), 24u32)
    } else {
        let exponent = raw_exp as i32 - 15;
        if exponent >= 11 {
            return Some(half);
        }
        (i128::from(fraction + 1024), (10 - exponent) as u32)
    };
    let denominator = 1i128 << denominator_bits;
    // Round the magnitude, then reapply the sign (including on a zero result).
    let magnitude = match mode {
        0 => numerator / denominator,
        1 if negative => -((-numerator).div_euclid(denominator)),
        1 => numerator.div_euclid(denominator),
        2 if negative => numerator.div_euclid(denominator),
        2 => -((-numerator).div_euclid(denominator)),
        _ => {
            let whole = numerator.div_euclid(denominator);
            let rem = numerator - whole * denominator;
            let half = denominator / 2;
            let up = denominator_bits > 0 && (rem > half || (rem == half && whole % 2 == 1));
            whole + i128::from(up)
        }
    };
    Some(f16_encode_integer_independent(negative, magnitude as u64))
}

/// Independent encoding of a sign and a small integral magnitude as binary16,
/// preserving a negative zero.
fn f16_encode_integer_independent(negative: bool, magnitude: u64) -> u16 {
    let sign = if negative { 0x8000u16 } else { 0 };
    if magnitude == 0 {
        return sign;
    }
    let mut top = 0u32;
    while magnitude / (1u64 << (top + 1)) != 0 {
        top += 1;
    }
    let fraction = if top <= 10 {
        ((magnitude << (10 - top)) % 1024) as u16
    } else {
        0
    };
    sign | (((top as u16) + 15) << 10) | fraction
}

/// Independent packed saturation (guide 12.8, printed page 149): the two
/// signed 16-bit lanes are extracted with integer division and clamped to
/// [-128, 127] before packing.
fn sat_pack_u8_i16_independent(source: u32) -> u32 {
    let low = (source % 65536) as u16 as i16;
    let high = (source / 65536) as u16 as i16;
    let saturate = |lane: i16| -> u32 {
        let clamped = (lane as i32).clamp(-128, 127);
        (clamped & 0xff) as u32
    };
    saturate(low) | (saturate(high) << 8)
}

/// Independent binary16 fractional part (guide 12.8, printed page 149): the
/// exact residual is formed from the binary fields and rounded once through the
/// exact binary16 rounding kernel. NaN and infinity produce a NaN and are
fn f16_fract_independent(half: u16) -> Option<u16> {
    let sign = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return Some(if sign {
            f16_round_exact(false, u128::from((1u32 << 24) - fraction), -24)
        } else {
            half
        });
    }
    let exponent = raw_exp as i32 - 15;
    if exponent >= 11 {
        return Some(0);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = u128::from(fraction + 1024);
    let remainder = magnitude % (1u128 << drop);
    if remainder == 0 {
        return Some(0);
    }
    let residual = if sign {
        (1u128 << drop) - remainder
    } else {
        remainder
    };
    Some(f16_round_exact(false, residual, exponent - 10))
}

/// Independent binary16 binary significant (guide 12.8, printed page 148):
/// normalized into [0.5, 1) by shifting the significand with integer division.
fn f16_frexp_mant_independent(half: u16) -> Option<u16> {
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
        while significand / 1024 == 0 {
            significand *= 2;
        }
        return Some(sign | (14 << 10) | (significand % 1024));
    }
    Some(sign | (14 << 10) | fraction)
}

/// Independent binary16 free exponent (guide 12.8, printed page 148), with the
/// low 16 two's-complement bits and zero for zero, infinity and NaN.
fn f16_frexp_exp_independent(half: u16) -> u32 {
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
        while significand / 1024 == 0 {
            significand *= 2;
            shift += 1;
        }
        return u32::from((-13 - shift) as i16 as u16);
    }
    u32::from((raw_exp as i32 - 14) as i16 as u16)
}

/// Independent binary32 rounding of an exact positive integer-scaled residual.
fn f32_from_parts_independent(magnitude: u128, exponent: i32) -> u32 {
    if magnitude == 0 {
        return 0;
    }
    let top = 127 - magnitude.leading_zeros() as i32;
    let mut value_exp = exponent + top;
    if value_exp > 127 {
        return 0x7f80_0000;
    }
    if value_exp >= -126 {
        let drop = top - 23;
        let mut mantissa = if drop > 0 {
            let divisor = 1u128 << drop as u32;
            let quotient = magnitude / divisor;
            let remainder = magnitude % divisor;
            let twice = remainder * 2;
            quotient + u128::from(twice > divisor || (twice == divisor && quotient % 2 == 1))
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
    if !(0..128).contains(&shift) {
        return 0;
    }
    let mut value = if shift >= 128 {
        0
    } else {
        magnitude >> shift as u32
    };
    if shift > 0 {
        let divisor = 1u128 << shift as u32;
        let remainder = magnitude % divisor;
        let twice = remainder * 2;
        if twice > divisor || (twice == divisor && value % 2 == 1) {
            value += 1;
        }
    }
    value as u32
}

/// Independent binary32 fractional part (guide 12.8, printed page 148). NaN
/// and infinity produce a NaN and are outside the verified domain.
fn f32_fract_independent(bits: u32) -> Option<u32> {
    let negative = bits & 0x8000_0000 != 0;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return Some(if negative { 0x3f80_0000 } else { bits });
    }
    let exponent = raw_exp as i32 - 127;
    if exponent >= 23 {
        return Some(0);
    }
    let magnitude = u128::from(fraction + 0x80_0000);
    if !negative {
        if exponent < 0 {
            return Some(bits);
        }
        let drop = (23 - exponent) as u32;
        let remainder = magnitude % (1u128 << drop);
        if remainder == 0 {
            return Some(0);
        }
        return Some(f32_from_parts_independent(remainder, exponent - 23));
    }
    if exponent <= -26 {
        return Some(0x3f80_0000);
    }
    let drop = (23 - exponent) as u32;
    let remainder = magnitude % (1u128 << drop);
    if remainder == 0 {
        return Some(0);
    }
    Some(f32_from_parts_independent(
        (1u128 << drop) - remainder,
        exponent - 23,
    ))
}

/// Independent binary32 binary significant, normalized with division loops.
fn f32_frexp_mant_independent(bits: u32) -> Option<u32> {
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
        while significand / (1 << 23) == 0 {
            significand *= 2;
        }
        return Some(sign | (126 << 23) | (significand % (1 << 23)));
    }
    Some(sign | (126 << 23) | fraction)
}

/// Independent binary32 free exponent, zero for zero, infinity and NaN.
fn f32_frexp_exp_independent(bits: u32) -> u32 {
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
        while significand / (1 << 23) == 0 {
            significand *= 2;
            shift += 1;
        }
        return (-125 - shift) as u32;
    }
    (raw_exp as i32 - 126) as u32
}

/// Truncating binary16 to 16-bit integer conversion with saturation (guide
/// 12.8, printed page 146), using integer division for the truncation. The
/// result is the low 16 bits (two's complement for the signed form); NaN is
fn f16_to_int_independent(half: u16, signed: bool) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = i64::from(half & 0x3ff);
    let (low, high) = if signed {
        (i64::from(i16::MIN), i64::from(i16::MAX))
    } else {
        (0i64, i64::from(u16::MAX))
    };
    if raw_exp == 0x1f {
        return if fraction != 0 {
            None
        } else if negative {
            Some(low as i16 as u16)
        } else {
            Some(high as u16)
        };
    }
    if raw_exp == 0 || (negative && !signed) {
        return Some(0);
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = fraction + 1024;
    let shift = 10 - exponent;
    let mut value = if shift > 0 {
        // Division by a power of two is the truncation toward zero.
        magnitude / 2_i64.pow(shift as u32)
    } else {
        magnitude * 2_i64.pow((-shift) as u32)
    };
    if negative {
        value = -value;
    }
    Some(value.clamp(low, high) as u16)
}

/// Independent exact binary16 scaling by `2^exponent`, normalising through a
/// 64-bit significand. `None` for a NaN input.
fn f16_ldexp_independent(bits: u16, exponent_bits: u16) -> Option<u16> {
    let sign = u16::from(bits & 0x8000 != 0) << 15;
    let raw = (bits >> 10) & 0x1f;
    let fraction = bits & 0x3ff;
    if raw == 31 {
        return (fraction == 0).then_some(bits);
    }
    if raw == 0 && fraction == 0 {
        return Some(sign);
    }
    let mut mag = u64::from(if raw == 0 { fraction } else { 1024 + fraction });
    let mut exp =
        if raw == 0 { -24 } else { i32::from(raw) - 25 } + i32::from(exponent_bits as i16);
    if exp > 5 {
        return Some(sign | 0x7c00);
    }
    while mag < 1024 && exp > -24 {
        mag *= 2;
        exp -= 1;
    }
    if mag >= 1024 && exp >= -24 {
        return Some(sign | (((exp + 25) as u16) << 10) | ((mag - 1024) as u16));
    }
    let shift = (-(exp + 24)) as u32;
    let mut q = 0u64;
    if shift == 0 {
        q = mag;
    } else if shift < 64 {
        q = mag / (1u64 << shift);
        let remainder = mag % (1u64 << shift);
        let halfway = 1u64 << (shift - 1);
        if remainder > halfway || (remainder == halfway && q & 1 == 1) {
            q += 1;
        }
    }
    Some(sign | if q >= 1024 { 0x0400 } else { q as u16 })
}

/// Independent binary32 floor/nearest to i32 with saturation and NaN to zero,
/// using binary64 for the integral step and explicit i32 clamping.
fn round_f32_to_i32_independent(bits: u32, nearest: bool) -> u32 {
    let value = f64::from(f32::from_bits(bits));
    if value.is_nan() {
        return 0;
    }
    let rounded = if nearest {
        (value + 0.5).floor()
    } else {
        value.floor()
    };
    let clamped = rounded.clamp(f64::from(i32::MIN), f64::from(i32::MAX));
    (clamped as i32) as u32
}

/// Independent binary32 to binary16 round-toward-zero conversion, using
/// integer division for the subnormal truncation. `None` for a NaN input.
fn f32_to_f16_rtz_independent(bits: u32) -> Option<u16> {
    let sign = (bits >> 31) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some((sign << 15) | 0x7c00);
    }
    if raw_exp == 0 {
        return Some(sign << 15);
    }
    let exponent = raw_exp as i32 - 127;
    if exponent > 15 {
        return Some((sign << 15) | 0x7c00);
    }
    let significand = fraction | 0x80_0000;
    if exponent >= -14 {
        let e16 = (exponent + 15) as u16;
        let mantissa = ((significand / 8192) % 1024) as u16;
        return Some((sign << 15) | (e16 << 10) | mantissa);
    }
    let shift = (-exponent - 1) as u32;
    let value = if shift >= 32 {
        0
    } else {
        significand / 2u32.pow(shift)
    };
    Some((sign << 15) | (value as u16))
}

/// Pack the two converted halves; `None` if either source is NaN.
fn pack_rtz_independent(first: u32, second: u32) -> Option<u32> {
    Some(
        u32::from(f32_to_f16_rtz_independent(first)?)
            | (u32::from(f32_to_f16_rtz_independent(second)?) << 16),
    )
}

/// D of a VOP2 binary16 opcode (guide 12.7, printed page 135) for the low
/// halves of S0 and S1, or `None` outside the verified domain.
fn vector_f16_independent(opcode: u32, a: u16, b: u16, accumulator: u16) -> Option<u16> {
    match opcode {
        50 => f16_lane(15, a, b),
        51 => f16_lane(15, a, b ^ 0x8000),
        52 => f16_lane(15, b, a ^ 0x8000),
        53 => f16_lane(16, a, b),
        54 => f16_fma_lane(a, b, accumulator),
        57 => f16_lane(18, a, b),
        58 => f16_lane(17, a, b),
        _ => unreachable!("not a VOP2 binary16 opcode"),
    }
}

/// Width and extension behavior of a sub-dword or dword buffer load.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoadWidth {
    U8,
    S8,
    U16,
    S16,
    Dword,
    Dwordx2,
    Dwordx3,
    Dwordx4,
}

impl LoadWidth {
    /// Number of consecutive destination VGPRs a load of this width writes.
    fn span(self) -> u8 {
        match self {
            LoadWidth::Dwordx2 => 2,
            LoadWidth::Dwordx3 => 3,
            LoadWidth::Dwordx4 => 4,
            _ => 1,
        }
    }
}

/// Width of a byte-granular buffer store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StoreWidth {
    Byte,
    Short,
    Dword,
    Dwordx2,
    Dwordx3,
    Dwordx4,
}

impl StoreWidth {
    /// Number of consecutive source VGPRs a store of this width reads.
    fn span(self) -> u8 {
        match self {
            StoreWidth::Dwordx2 => 2,
            StoreWidth::Dwordx3 => 3,
            StoreWidth::Dwordx4 => 4,
            _ => 1,
        }
    }
}

const OUTPUT_POISON: u32 = 0xa5a5_a5a5;

fn load_part(width: LoadWidth, word: u32) -> u32 {
    match width {
        LoadWidth::U8 => word % 0x100,
        LoadWidth::S8 => {
            let low = word % 0x100;
            if low >= 0x80 { low + 0xffff_ff00 } else { low }
        }
        LoadWidth::U16 => word % 0x1_0000,
        LoadWidth::S16 => {
            let low = word % 0x1_0000;
            if low >= 0x8000 {
                low + 0xffff_0000
            } else {
                low
            }
        }
        LoadWidth::Dword | LoadWidth::Dwordx2 | LoadWidth::Dwordx3 | LoadWidth::Dwordx4 => word,
    }
}

fn store_part(width: StoreWidth, old: u32, value: u32) -> u32 {
    match width {
        StoreWidth::Byte => (old / 0x100 * 0x100) + value % 0x100,
        StoreWidth::Short => (old / 0x1_0000 * 0x1_0000) + value % 0x1_0000,
        StoreWidth::Dword | StoreWidth::Dwordx2 | StoreWidth::Dwordx3 | StoreWidth::Dwordx4 => {
            value
        }
    }
}

/// Native VOP3 three-input integer operation (guide 12.12). Shifts use
/// multiplication or division by a power of two, addition uses the independent
/// ripple adder, and the signed extract reconstructs the sign bit explicitly.
fn vector_int3(opcode: u32, a: u32, b: u32, c: u32) -> u32 {
    let shl = |value: u32, count: u32| {
        ((u64::from(value) * (1_u64 << (count & 31))) & u64::from(u32::MAX)) as u32
    };
    match opcode {
        877 => ripple(ripple(a, b, false).0, c, false).0,
        879 => shl(a, b) | c,
        881 => (a & b) | c,
        882 => a | b | c,
        334 => ((((u64::from(a)) << 32) | u64::from(b)) >> (c & 31)) as u32,
        335 => {
            let shift = 8 * (c & 31);
            if shift >= 64 {
                0
            } else {
                ((((u64::from(a)) << 32) | u64::from(b)) >> shift) as u32
            }
        }
        338 => (a as i32).min(b as i32).min(c as i32) as u32,
        339 => a.min(b).min(c),
        341 => (a as i32).max(b as i32).max(c as i32) as u32,
        342 => a.max(b).max(c),
        344 => {
            let (x, y) = ((a as i32).min(b as i32), (a as i32).max(b as i32));
            x.max(y.min(c as i32)) as u32
        }
        345 => {
            let (x, y) = (a.min(b), a.max(b));
            x.max(y.min(c))
        }
        328 => {
            let divisor = 1_u32 << (b & 31);
            (a / divisor) & ((1_u32 << (c & 31)) - 1)
        }
        329 => {
            let width = c & 31;
            if width == 0 {
                return 0;
            }
            let divisor = 1_i64 << (b & 31);
            let shifted = i64::from(a as i32).div_euclid(divisor);
            let field = (shifted as u32) & ((1_u32 << width) - 1);
            if field & (1_u32 << (width - 1)) == 0 {
                field
            } else {
                field | (u32::MAX << width)
            }
        }
        330 => (a & b) | (!a & c),
        838 => ripple(shl(a, b), c, false).0,
        _ => shl(ripple(a, b, false).0, c),
    }
}
