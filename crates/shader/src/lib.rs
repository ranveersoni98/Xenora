// SPDX-License-Identifier: GPL-3.0-or-later

//! Verified compilation for Xenora's synthetic compute and graphics ABIs.

use std::collections::HashMap;
use std::fmt::{self, Write};

mod graphics;
// PHOENIX_FIRST_LIGHT_V11
pub mod native_wave64;
// PHOENIX_FIRST_LIGHT_V13
pub mod wave64_execution;
// PHOENIX_FIRST_LIGHT_V14
pub mod native_resources;
pub mod native_v15;
pub use graphics::{
    ConstantBuffer, GraphicsAbi, InputRate, PIXEL_ENTRY_POINT, ScalarBuffer, ScalarConstant,
    TextureBinding, VERTEX_ENTRY_POINT, VertexAttribute, VertexBuffer, VertexFormat,
    compile_graphics, compile_graphics_with_abi, compile_graphics_with_stage_abi, validate_graphics_abi,
};

pub use xenora_decoder::Architecture;
use xenora_decoder::{
    BufferLoadWidth, BufferStoreWidth, CompareRelation, DataShareArithmeticOp, DataShareBitwiseOp,
    DataShareExchangeOp, DataShareMinMaxOp, DataSharePairStride, DataShareReadWidth,
    DataShareWriteWidth, Signedness, SoppControlOp,
};
use xenora_decoder::{
    DecodeError, DecodedInstruction, Instruction, PackedSelect, ScalarSource, ScalarUnaryOp,
    VectorAluOp, VectorAluVop3Op, VectorBinary, VectorCompareOp, VectorF16TernaryVop3Op,
    VectorLowering, VectorPacked, VectorSource, VectorTernary, VectorUnary, VectorVcc,
};

/// SGPR index of `vcc_lo`.
const VCC_LO: usize = 106;
/// SGPR index of `vcc_hi`.
const VCC_HI: usize = 107;
/// Scalar selector for the LDS base register M0.
const M0: usize = 124;
/// SGPR index of `exec_lo`.
const EXEC_LO: usize = 126;

/// Entry point of all kernels produced by this compiler.
pub const ENTRY_POINT: &str = "xenora_compute";
// PHOENIX_NATIVE_BATCH_V9: admit larger programs while retaining lifting fuel.
const MAX_CODE_BYTES: usize = 4096;

/// Output buffer size and initialization required by a translated compute kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeOutputMemory {
    /// Each invocation writes its own word. Use the diagnostic poison fill.
    LaneLocal,
    /// Indexed memory shares the dispatch-wide output image. Initialize it to zero.
    SharedIndexed,
    /// Flat memory output aperture contains four zero-initialized words per invocation.
    FlatAperture,
}

#[derive(Debug)]
pub struct CompiledShader {
    pub disassembly: String,
    pub ir: String,
    pub msl: String,
    /// Compute output memory contract. Graphics pipelines have no compute output.
    pub compute_output: Option<ComputeOutputMemory>,
    /// Fragment sampler slots actually consumed by sampled operations,
    /// sorted and deduplicated. Empty for compute shaders and for pixel
    /// stages that only load texels. Metal reflection drops unused
    /// sampler arguments, so backend checks must compare against this
    /// used set rather than every declared binding.
    pub used_sampler_slots: Vec<u8>,
}

/// Optional translation passes applied after verification.
///
/// Default options preserve the historical IR shape: constants from scalar
/// evaluation and immediates remain, pure vector expressions between
/// constants are not rewritten, and duplicate pure expressions are not reused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompileOptions {
    /// Replace pure vector unary/binary ops whose operands are already
    /// `const.u32` with a single constant. Floating-point ops fold only when
    /// the existing exact positive-normal rules accept the result. Loads,
    /// stores, lane masks, merges and branches are never folded.
    pub fold_constants: bool,
    /// Reuse the first result of an equivalent pure vector unary or binary
    /// expression. Equivalence is the same operation and the same operand
    /// values in the same order; constant operands compare by bit pattern.
    /// Loads, stores, constants, lane masks, merges, branches and other
    /// mask-dependent or side-effecting ops are never reused.
    pub eliminate_common_subexpressions: bool,
}

#[derive(Debug)]
pub enum CompileError {
    InvalidLength {
        bytes: usize,
    },
    Decode(DecodeError),
    GraphicsStage {
        stage: &'static str,
        error: Box<CompileError>,
    },
    GraphicsLink {
        reason: &'static str,
    },
    /// The explicit graphics ABI metadata is malformed or ambiguous.
    GraphicsAbi {
        reason: &'static str,
    },
    Verify {
        offset: usize,
        reason: &'static str,
    },
    /// An image sample must read descriptors that were loaded into s[8:19] by
    /// the synthetic binding ABI's `s_buffer_load_dwordx4` sequence.
    DescriptorProvenance {
        offset: usize,
        register: u8,
        expected: &'static str,
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { bytes } => write!(
                formatter,
                "fixture length must be a nonzero multiple of four up to {MAX_CODE_BYTES} bytes, got {bytes}"
            ),
            Self::Decode(error) => error.fmt(formatter),
            Self::GraphicsStage { stage, error } => write!(formatter, "{stage} shader: {error}"),
            Self::GraphicsLink { reason } => write!(formatter, "graphics linking: {reason}"),
            Self::GraphicsAbi { reason } => write!(formatter, "graphics ABI: {reason}"),
            Self::Verify { offset, reason } => {
                write!(
                    formatter,
                    "shader verification at byte 0x{offset:x}: {reason}"
                )
            }
            Self::DescriptorProvenance {
                offset,
                register,
                expected,
            } => write!(
                formatter,
                "shader verification at byte 0x{offset:x}: s{register} was not written by {expected}"
            ),
        }
    }
}

impl std::error::Error for CompileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::GraphicsStage { error, .. } => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Value(usize);

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "t{}", self.0)
    }
}

/// A statically tractable per-lane affine word index `lane * coefficient +
/// constant`. Multiplication and addition are accepted only while no lane of
/// the maximum synthetic dispatch can wrap a 32-bit VGPR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AffineIndex {
    coefficient: u64,
    constant: u64,
}

impl AffineIndex {
    const MAX_LANES: u64 = 4096;

    fn lane() -> Self {
        Self {
            coefficient: 1,
            constant: 0,
        }
    }

    fn constant(value: u32) -> Self {
        Self {
            coefficient: 0,
            constant: u64::from(value),
        }
    }

    fn valid(self) -> bool {
        self.coefficient
            .saturating_mul(Self::MAX_LANES - 1)
            .saturating_add(self.constant)
            <= u64::from(u32::MAX)
    }

    fn add(self, other: Self) -> Option<Self> {
        let result = Self {
            coefficient: self.coefficient.checked_add(other.coefficient)?,
            constant: self.constant.checked_add(other.constant)?,
        };
        result.valid().then_some(result)
    }

    fn scale(self, shift: u32) -> Option<Self> {
        if shift >= 32 {
            return None;
        }
        let factor = 1_u64 << shift;
        let result = Self {
            coefficient: self.coefficient.checked_mul(factor)?,
            constant: self.constant.checked_mul(factor)?,
        };
        result.valid().then_some(result)
    }

    fn at(self, lane: u64) -> u64 {
        self.coefficient * lane + self.constant
    }
}

/// One output-memory footprint: `width` consecutive words at the affine base.
#[derive(Clone, Copy, Debug)]
struct MemoryFootprint {
    base: AffineIndex,
    width: u8,
}

fn footprints_overlap(first: MemoryFootprint, second: MemoryFootprint) -> bool {
    // Solve `first.base(a) + i == second.base(b) + j` exactly over the bounded
    // lane domains. Iterating one side and solving the other affine equation
    // avoids a quadratic lane search while preserving the same result.
    for first_lane in 0..AffineIndex::MAX_LANES {
        let first_base = first.base.at(first_lane) as i128;
        for first_component in 0..i128::from(first.width) {
            for second_component in 0..i128::from(second.width) {
                let difference =
                    first_base + first_component - second.base.constant as i128 - second_component;
                let coefficient = second.base.coefficient as i128;
                if coefficient == 0 {
                    if difference == 0 {
                        return true;
                    }
                } else if difference >= 0
                    && difference % coefficient == 0
                    && difference / coefficient < AffineIndex::MAX_LANES as i128
                {
                    return true;
                }
            }
        }
    }
    false
}

fn self_disjoint(base: AffineIndex, width: u8) -> bool {
    // A positive stride of at least the access width keeps consecutive lanes
    // disjoint for every nonnegative lane. The bounded affine validator rules
    // out 32-bit wraparound, so no modular aliasing is hidden here.
    base.coefficient >= u64::from(width)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchLoadKind {
    U8,
    S8,
    U16,
    S16,
    Dword,
}

impl ScratchLoadKind {
    fn bytes(self) -> u8 {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::U16 | Self::S16 => 2,
            Self::Dword => 4,
        }
    }

    fn mnemonic(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::S8 => "s8",
            Self::U16 => "u16",
            Self::S16 => "s16",
            Self::Dword => "u32",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchStoreKind {
    Byte,
    Short,
    Dword,
}

impl ScratchStoreKind {
    fn bytes(self) -> u8 {
        match self {
            Self::Byte => 1,
            Self::Short => 2,
            Self::Dword => 4,
        }
    }

    fn mnemonic(self) -> &'static str {
        match self {
            Self::Byte => "u8",
            Self::Short => "u16",
            Self::Dword => "u32",
        }
    }
}

#[derive(Clone, Copy)]
enum DsAtomicKind {
    Add,
    AddF32,
    Bitwise(DataShareBitwiseOp),
    MinMax(DataShareMinMaxOp),
    Arithmetic(DataShareArithmeticOp),
    Exchange(DataShareExchangeOp, Option<Value>),
}

#[derive(Clone, Copy)]
enum DsLaneSelection {
    Indexed {
        address: Value,
        byte_offset: u16,
        scatter: bool,
    },
    Swizzle(u16),
}

#[derive(Clone, Copy)]
enum Op {
    Load(BufferLoadWidth),
    /// The immutable dispatch index initially present in v0.
    LaneIndex,
    /// Byte offset of this lane within its Wave32 LDS span.
    DsLaneAddress,
    /// One component of an indexed input-buffer read.
    BufferLoad {
        address: Value,
        component: u8,
    },
    /// One component of an indexed output-buffer write.
    BufferStore {
        address: Value,
        value: Value,
        component: u8,
    },
    /// One component of an MTBUF typed-buffer read. `address` is already the
    /// record index scaled to dwords. Unlike component-wise MUBUF accesses,
    /// formatted typed-buffer accesses are all-or-nothing.
    TypedBufferLoad {
        address: Value,
        component: u8,
        components: u8,
    },
    /// One component of an MTBUF typed-buffer write under the same
    /// all-or-nothing bounds rule as [`Op::TypedBufferLoad`].
    TypedBufferStore {
        address: Value,
        value: Value,
        component: u8,
        components: u8,
    },
    /// Indexed wrapping unsigned add in the output buffer.
    BufferAtomicAdd {
        address: Value,
        value: Value,
    },
    /// Indexed compare-and-swap in the output buffer.
    BufferAtomicCmpSwap {
        address: Value,
        source: Value,
        compare: Value,
    },
    /// One component of a flat input-aperture read: word
    /// `(offset >> 2) + component`, zero where the input has no such word.
    FlatLoad {
        offset: Value,
        component: u8,
    },
    /// One component of a flat output-aperture write at word
    /// `(offset >> 2) + component`.
    FlatStore {
        offset: Value,
        value: Value,
        component: u8,
    },
    /// One component of a scratch private-memory read. Dword accesses read at
    /// byte offset `offset + component * 4`; subword accesses have only
    /// component zero. `width_bytes` is the whole instruction's access width;
    /// the bounded model returns zero for the whole access when any part is
    /// outside the 64-byte per-thread allocation.
    ScratchLoad {
        offset: Value,
        component: u8,
        width_bytes: u8,
        kind: ScratchLoadKind,
        imm: i16,
    },
    /// One component of a scratch private-memory write under the same
    /// whole-access bounds rule as [`Op::ScratchLoad`].
    ScratchStore {
        offset: Value,
        value: Value,
        component: u8,
        width_bytes: u8,
        kind: ScratchStoreKind,
        imm: i16,
    },
    /// One word of a scalar buffer load: `input[word]`, or the register's old
    /// value where the dispatch has no such word. Wave-uniform.
    ScalarLoad {
        word: u32,
        old: Value,
    },
    Constant(u32),
    Binary(Binary, Value, Value),
    Ternary(VectorTernary, Value, Value, Value),
    /// VOP3P packed 16-bit operation on two dword operands, with the per-half
    /// OP_SEL selection and CLAMP fields.
    Packed {
        op: VectorPacked,
        first: Value,
        second: Value,
        select: PackedSelect,
    },
    /// VOP3P packed 16-bit multiply-add on three dword operands.
    PackedMad {
        op: VectorPacked,
        first: Value,
        second: Value,
        third: Value,
        select: PackedSelect,
    },
    /// VOP3P integer dot product on two lane source dwords and a 32-bit
    /// accumulator, producing one dword.
    PackedDot(VectorPacked, Value, Value, Value),
    /// VOP3P packed binary16 form on two dword operands, with the low-half and
    /// high-half negate masks transported from the encoding.
    PackedF16 {
        op: VectorPacked,
        first: Value,
        second: Value,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    /// VOP3P packed binary16 fused multiply-add on three dword operands.
    PackedF16Fma {
        op: VectorPacked,
        first: Value,
        second: Value,
        third: Value,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    Unary(VectorUnary, Value),
    MergeLanes {
        mask: u32,
        active: Value,
        inactive: Value,
    },
    /// Per-lane select under a run-time EXEC mask: the lane keeps its previous
    /// value when its bit of the wave-uniform recomputed mask is clear.
    MergeRuntime {
        mask: Value,
        active: Value,
        inactive: Value,
    },
    Store {
        value: Value,
        width: BufferStoreWidth,
    },
    VccArithmetic {
        primitive: VectorVcc,
        left: Value,
        right: Value,
        mask: Value,
        flag: bool,
    },
    CarryMask {
        flag: Value,
        exec: u32,
        exec_runtime: Option<Value>,
    },
    ScalarBranch {
        target: usize,
        taken: bool,
    },
    /// Wave32 VOPC result: bit n is EXEC[n] & (lane n exists) & test(lane n).
    /// The value is wave-uniform; every thread computes it for its own wave.
    LaneMask {
        op: VectorCompareOp,
        /// Assembly name of the decoded encoding (`_e32` or `_e64`).
        name: &'static str,
        /// The explicit SGPR destination of the VOP3A encoding (IR text only).
        sdst: Option<usize>,
        src0: Value,
        src1: Value,
        high: Option<(Value, Value)>,
        /// VOP3A binary32 input modifier bits for SRC0/SRC1, zero otherwise.
        abs: u8,
        neg: u8,
        exec: u32,
        /// The run-time EXEC mask when the compare executes under one: the
        /// per-lane gate of the recomputation loop reads this wave-uniform
        /// value instead of the compile-time `exec` constant.
        exec_runtime: Option<Value>,
    },
    /// A wave-uniform SOPC or SOPK compare with a run-time operand: the SCC bit.
    ScalarTest {
        relation: CompareRelation,
        signed: bool,
        left: Value,
        right: Value,
    },
    /// A wave-uniform 64-bit SOPC equality compare (`s_cmp_{eq,lg}_u64`).
    ScalarTest64Eq {
        not_equal: bool,
        left_lo: Value,
        left_hi: Value,
        right_lo: Value,
        right_hi: Value,
    },
    /// A wave-uniform 32- or 64-bit SOPC bit test (`s_bitcmp{0,1}_b{32,64}`).
    ScalarBitTest {
        expected: bool,
        low: Value,
        high: Option<Value>,
        bit_index: Value,
    },
    /// A branch taken when `mask` is zero: `s_cbranch_vccz` on a lane-derived
    /// VCC_LO or `s_cbranch_scc0` on a run-time SCC (IR annotation only).
    RuntimeBranch {
        test: &'static str,
        mask: Value,
        target: usize,
    },
    /// The `s_branch` between the two parts of a run-time `if`/`else` (IR
    /// annotation only).
    RuntimeElse {
        target: usize,
    },
    /// Join after a runtime branch: the fall-through value when the mask is
    /// nonzero (branch not taken), else the value on the taken path.
    JoinRuntime {
        test: &'static str,
        mask: Value,
        fallthrough: Value,
        taken: Value,
    },
    /// The value is the earlier pure result `source`. The definition index stays
    /// so later operands do not need renumbering.
    Reuse(Value),
    /// DS indexed dword write at `address + offset` in the wave's bounded LDS.
    DsWrite {
        address: Value,
        value: Value,
        offset: u16,
        width: Option<DataShareWriteWidth>,
    },
    /// DS indexed pair of dword writes. When the scaled offsets are equal the
    /// second write is suppressed, as guide 10.4.3 requires.
    DsWrite2 {
        address: Value,
        first: Value,
        second: Value,
        offset0: u8,
        offset1: u8,
        stride: DataSharePairStride,
    },
    /// DS indexed read. `second` is only an IR annotation for the second
    /// word of a DS_READ2 pair. `width` is `None` for dword and read2
    /// (u32) forms and `Some` for narrow byte/word forms.
    DsRead {
        address: Value,
        offset: u16,
        second: bool,
        width: Option<DataShareReadWidth>,
    },
    /// DS indexed dword atomic. A returning form yields the previous word.
    DsAtomic {
        kind: DsAtomicKind,
        address: Value,
        value: Value,
        offset: u16,
        returns: bool,
    },
    /// `s_barrier`: synchronize the synthetic workgroup's threadgroup memory.
    /// A wave-local LDS-hardware permutation with its issue-time EXEC mask.
    DsPermute {
        selection: DsLaneSelection,
        data: Value,
        previous: Option<Value>,
        exec: u32,
    },
    DsBarrier,
    /// MIMG 2D typed texel load: the selected channel of `tex0.read` as float bits.
    /// Coordinates and the mip are integer bit patterns. Out-of-range lanes read zero
    /// under Xenora's explicit bounded image-memory contract.
    ImageLoad {
        x: Value,
        y: Value,
        mip: Value,
        component: u8,
        explicit_mip: bool,
    },
    /// MIMG 2D resource-information query. `component` is 0 width, 1 height,
    /// 2 depth or 3 mip count. An out-of-range mip yields zero under Xenora's
    /// explicit bounded query contract.
    ImageGetResInfo {
        mip: Value,
        component: u8,
    },
    /// MIMG 2D typed texel store. The four values are the R,G,B,A source bits;
    /// unselected entries are ignored. Active out-of-range lanes or non-finite
    /// data set the typed-store fault word instead of writing.
    ImageStore {
        x: Value,
        y: Value,
        mip: Value,
        components: [Value; 4],
        dmask: u8,
        explicit_mip: bool,
        exec: u32,
    },
    /// Completion point of outstanding typed-image stores. Metal requires a
    /// texture-memory barrier before a later read can rely on those writes.
    ImageStoreBarrier,
    /// MIMG 2D texture sample: the selected channel of
    /// `tex0.sample(samp0, float2(u, v), level(lod))` as float bits. The texture
    /// and sampler are the synthetic ABI bindings, not register operands.
    /// `exec` is the compile-time EXEC mask: only its lanes check the sample
    /// domain (finite coordinates and, for `explicit_lod`, a whole mip level).
    Sample {
        u: Value,
        v: Value,
        lod: Value,
        component: u8,
        explicit_lod: bool,
        /// Whether `lod` is the leading instruction bias of IMAGE_SAMPLE_B and
        /// the coordinate operands are the following two address words.
        biased: bool,
        exec: u32,
    },
    /// MIMG 2D texture sample with explicit user derivatives. Xenora's
    /// bounded contract derives one exact integer mip from the maximum scaled
    /// derivative component, then samples that level.
    SampleD {
        dudx: Value,
        dvdx: Value,
        dudy: Value,
        dvdy: Value,
        u: Value,
        v: Value,
        component: u8,
        exec: u32,
    },
    /// MIMG 2D single-component gather. `component` is the DMASK-selected
    /// texture channel and `gather_index` selects one of the four texels in
    /// Xenora's documented counter-clockwise result order.
    Gather4 {
        u: Value,
        v: Value,
        component: u8,
        gather_index: u8,
        exec: u32,
    },
}

impl Op {
    fn operands(self) -> Vec<Value> {
        match self {
            Self::Load(_)
            | Self::LaneIndex
            | Self::DsLaneAddress
            | Self::Constant(_)
            | Self::ScalarBranch { .. }
            | Self::ImageStoreBarrier => Vec::new(),
            Self::BufferLoad { address, .. } => vec![address],
            Self::BufferStore { address, value, .. } => vec![address, value],
            Self::TypedBufferLoad { address, .. } => vec![address],
            Self::TypedBufferStore { address, value, .. } => vec![address, value],
            Self::BufferAtomicAdd { address, value } => vec![address, value],
            Self::BufferAtomicCmpSwap {
                address,
                source,
                compare,
            } => vec![address, source, compare],
            Self::FlatLoad { offset, .. } => vec![offset],
            Self::FlatStore { offset, value, .. } => vec![offset, value],
            Self::ScratchLoad { offset, .. } => vec![offset],
            Self::ScratchStore { offset, value, .. } => vec![offset, value],
            Self::ScalarLoad { old, .. } => vec![old],
            Self::Binary(_, left, right) => vec![left, right],
            Self::Ternary(_, first, second, third) => vec![first, second, third],
            Self::Packed { first, second, .. } => vec![first, second],
            Self::PackedMad {
                first,
                second,
                third,
                ..
            } => vec![first, second, third],
            Self::PackedDot(_, first, second, third) => vec![first, second, third],
            Self::PackedF16 { first, second, .. } => vec![first, second],
            Self::PackedF16Fma {
                first,
                second,
                third,
                ..
            } => vec![first, second, third],
            Self::Unary(_, source) => vec![source],
            Self::MergeLanes {
                active, inactive, ..
            } => vec![active, inactive],
            Self::MergeRuntime {
                mask,
                active,
                inactive,
            } => vec![mask, active, inactive],
            Self::Store { value, .. } => vec![value],
            Self::DsWrite { address, value, .. } => vec![address, value],
            Self::DsWrite2 {
                address,
                first,
                second,
                ..
            } => vec![address, first, second],
            Self::DsRead { address, .. } => vec![address],
            Self::DsPermute {
                selection,
                data,
                previous,
                ..
            } => {
                let address = match selection {
                    DsLaneSelection::Indexed { address, .. } => Some(address),
                    DsLaneSelection::Swizzle(_) => None,
                };
                std::iter::once(data)
                    .chain(address)
                    .chain(previous)
                    .collect()
            }

            Self::DsAtomic {
                kind,
                address,
                value,
                ..
            } => {
                let mut operands = vec![address, value];
                if let DsAtomicKind::Exchange(_, Some(extra)) = kind {
                    operands.push(extra);
                }
                operands
            }
            Self::DsBarrier => Vec::new(),
            Self::LaneMask {
                src0,
                src1,
                high,
                exec_runtime,
                ..
            } => {
                let mut operands = vec![src0, src1];
                if let Some((left, right)) = high {
                    operands.extend([left, right]);
                }
                operands.extend(exec_runtime);
                operands
            }
            Self::RuntimeBranch { mask, .. } => vec![mask],
            Self::RuntimeElse { .. } => Vec::new(),
            Self::ScalarTest { left, right, .. } => vec![left, right],
            Self::ScalarTest64Eq {
                left_lo,
                left_hi,
                right_lo,
                right_hi,
                ..
            } => vec![left_lo, left_hi, right_lo, right_hi],
            Self::ScalarBitTest {
                low,
                high,
                bit_index,
                ..
            } => {
                let mut operands = vec![low, bit_index];
                if let Some(high) = high {
                    operands.push(high);
                }
                operands
            }
            Self::VccArithmetic {
                left, right, mask, ..
            } => vec![left, right, mask],
            Self::CarryMask {
                flag, exec_runtime, ..
            } => {
                let mut operands = vec![flag];
                operands.extend(exec_runtime);
                operands
            }
            Self::JoinRuntime {
                mask,
                fallthrough,
                taken,
                ..
            } => vec![mask, fallthrough, taken],
            Self::Reuse(source) => vec![source],
            Self::ImageLoad { x, y, mip, .. } => vec![x, y, mip],
            Self::ImageGetResInfo { mip, .. } => vec![mip],
            Self::ImageStore {
                x,
                y,
                mip,
                components,
                dmask,
                ..
            } => {
                let mut values = vec![x, y, mip];
                values.extend(
                    (0..4)
                        .filter(|&c| dmask & (1 << c) != 0)
                        .map(|c| components[c]),
                );
                values
            }
            Self::Sample { u, v, lod, .. } => vec![u, v, lod],
            Self::SampleD {
                dudx,
                dvdx,
                dudy,
                dvdy,
                u,
                v,
                ..
            } => vec![dudx, dvdx, dudy, dvdy, u, v],
            Self::Gather4 { u, v, .. } => vec![u, v],
        }
    }

    /// The MSL expression of a per-thread value, with operand names, the
    /// dispatch index and the lane given by the caller.
    fn expression(self, name: &dyn Fn(Value) -> String, index: &str, lane: &str) -> String {
        match self {
            Self::Load(width) => {
                let word = format!("input[{index}]");
                match width {
                    BufferLoadWidth::U8 => format!("({word} & 0xffu)"),
                    BufferLoadWidth::S8 => format!(
                        "((({word} & 0x80u) != 0u) ? (({word} & 0xffu) | 0xffffff00u) : ({word} & 0xffu))"
                    ),
                    BufferLoadWidth::U16 => format!("({word} & 0xffffu)"),
                    BufferLoadWidth::S16 => format!(
                        "((({word} & 0x8000u) != 0u) ? (({word} & 0xffffu) | 0xffff0000u) : ({word} & 0xffffu))"
                    ),
                    BufferLoadWidth::Dword
                    | BufferLoadWidth::Dwordx2
                    | BufferLoadWidth::Dwordx4 => word,
                }
            }
            Self::LaneIndex => index.to_string(),
            Self::DsLaneAddress => format!("(({index} & 31u) << 2u)"),
            Self::BufferLoad { address, component } => {
                let word = format!("(ulong({}) + {component}ul)", name(address));
                format!("{word} < grid ? input[{word}] : 0u")
            }
            Self::TypedBufferLoad {
                address,
                component,
                components,
            } => {
                let base = format!("ulong({})", name(address));
                let word = format!("({base} + {component}ul)");
                format!("{base} + {components}ul <= ulong(grid) ? input[{word}] : 0u")
            }
            Self::TypedBufferStore { .. }
            | Self::BufferStore { .. }
            | Self::BufferAtomicAdd { .. }
            | Self::BufferAtomicCmpSwap { .. } => {
                unreachable!("output memory writes have no pure expression")
            }
            Self::FlatLoad { offset, component } => {
                let word = format!("(ulong({}) / 4ul + {component}ul)", name(offset));
                format!("{word} < grid ? input[{word}] : 0u")
            }
            Self::FlatStore { .. } => {
                unreachable!("flat memory writes have no pure expression")
            }
            Self::ScratchLoad {
                offset,
                component,
                width_bytes,
                kind,
                imm,
            } => {
                let base = format!("(long({}) + long({imm}))", name(offset));
                let in_range = format!("(long(0) <= {base} && {base} + {width_bytes} <= long(64))");
                let mut bytes = Vec::new();
                for byte in 0..kind.bytes() {
                    let index = format!(
                        "uint({base} + {})",
                        u32::from(component) * 4 + u32::from(byte)
                    );
                    bytes.push(format!("(uint(xenora_scratch[{index}]) << {}u)", byte * 8));
                }
                let raw = bytes.join(" | ");
                let value = match kind {
                    ScratchLoadKind::S8 => {
                        format!("((({raw}) & 0x80u) != 0u ? (({raw}) | 0xffffff00u) : ({raw}))")
                    }
                    ScratchLoadKind::S16 => {
                        format!("((({raw}) & 0x8000u) != 0u ? (({raw}) | 0xffff0000u) : ({raw}))")
                    }
                    ScratchLoadKind::U8 | ScratchLoadKind::U16 | ScratchLoadKind::Dword => raw,
                };
                format!("{in_range} ? ({value}) : 0u")
            }
            Self::ScratchStore { .. } => {
                unreachable!("scratch memory writes have no pure expression")
            }
            Self::ScalarLoad { word, old } => {
                format!("{word}u < grid ? input[{word}u] : {}", name(old))
            }
            Self::Constant(value) => format!("0x{value:08x}u"),
            Self::Unary(op, source) => unary_expression(op, &name(source)),
            Self::Binary(operator, left, right) => {
                let (left, right) = (name(left), name(right));
                let Binary::Vector(operation) = operator;
                vector_expression(operation, &left, &right)
            }
            Self::Ternary(operation, first, second, third) => {
                let (first, second, third) = (name(first), name(second), name(third));
                match operation {
                    VectorTernary::Med3F32 => {
                        format!("xenora_med3_f32({first}, {second}, {third})")
                    }
                    VectorTernary::BfeU32 => {
                        format!("(({first} >> ({second} & 31u)) & ((1u << ({third} & 31u)) - 1u))")
                    }
                    VectorTernary::BfeI32 => format!(
                        "(((as_type<uint>(as_type<int>({first}) >> ({second} & 31u)) & ((1u << ({third} & 31u)) - 1u)) ^ (1u << ((({third} & 31u) + 31u) & 31u))) - (1u << ((({third} & 31u) + 31u) & 31u)))"
                    ),
                    VectorTernary::BfiB32 => {
                        format!("(({first} & {second}) | (~{first} & {third}))")
                    }
                    VectorTernary::LshlAddU32 => {
                        format!("(({first} << ({second} & 31u)) + {third})")
                    }
                    VectorTernary::AddLshlU32 => {
                        format!("(({first} + {second}) << ({third} & 31u))")
                    }
                    VectorTernary::Add3U32 => format!("{first} + {second} + {third}"),
                    VectorTernary::LshlOrB32 => {
                        format!("(({first} << ({second} & 31u)) | {third})")
                    }
                    VectorTernary::AndOrB32 => format!("(({first} & {second}) | {third})"),
                    VectorTernary::Or3B32 => format!("({first} | {second} | {third})"),
                    VectorTernary::AlignBitB32 => format!(
                        "uint((((ulong({first}) << 32u) | ulong({second})) >> ({third} & 31u)))"
                    ),
                    VectorTernary::AlignByteB32 => format!(
                        "(8u * ({third} & 31u)) >= 64u ? 0u : uint((((ulong({first}) << 32u) | ulong({second})) >> min(8u * ({third} & 31u), 63u)))"
                    ),
                    VectorTernary::Min3I32 => format!(
                        "as_type<uint>(min(min(as_type<int>({first}), as_type<int>({second})), as_type<int>({third})))"
                    ),
                    VectorTernary::Min3U32 => format!("min(min({first}, {second}), {third})"),
                    VectorTernary::Max3I32 => format!(
                        "as_type<uint>(max(max(as_type<int>({first}), as_type<int>({second})), as_type<int>({third})))"
                    ),
                    VectorTernary::Max3U32 => format!("max(max({first}, {second}), {third})"),
                    VectorTernary::Med3I32 => {
                        let x = format!("min(as_type<int>({first}), as_type<int>({second}))");
                        let y = format!("max(as_type<int>({first}), as_type<int>({second}))");
                        format!("as_type<uint>(max({x}, min({y}, as_type<int>({third}))))")
                    }
                    VectorTernary::Med3U32 => {
                        let x = format!("min({first}, {second})");
                        let y = format!("max({first}, {second})");
                        format!("max({x}, min({y}, {third}))")
                    }
                    VectorTernary::FmaF16 => format!(
                        "xenora_f16_fma(({first}) & 0xffffu, ({second}) & 0xffffu, ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Min3F16 => format!(
                        "xenora_f16_min(xenora_f16_min(({first}) & 0xffffu, ({second}) & 0xffffu), ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Max3F16 => format!(
                        "xenora_f16_max(xenora_f16_max(({first}) & 0xffffu, ({second}) & 0xffffu), ({third}) & 0xffffu)"
                    ),
                    VectorTernary::Med3F16 => format!(
                        "xenora_f16_med3(({first}) & 0xffffu, ({second}) & 0xffffu, ({third}) & 0xffffu)"
                    ),
                }
            }
            Self::Packed {
                op,
                first,
                second,
                select,
            } => packed_expression(op, &name(first), &name(second), select),
            Self::PackedMad {
                op,
                first,
                second,
                third,
                select,
            } => packed_mad_expression(op, &name(first), &name(second), &name(third), select),
            Self::PackedDot(operation, first, second, third) => format!(
                "xenora_{}({}, {}, {})",
                dot_helper_name(operation),
                name(first),
                name(second),
                name(third)
            ),
            Self::PackedF16 {
                op,
                first,
                second,
                low_neg,
                high_neg,
                select,
            } => format!(
                "xenora_pk_f16_{}({}, {}, {}u, {}u, {}u, {}u, {}u)",
                f16_helper_name(op),
                name(first),
                name(second),
                low_neg,
                high_neg,
                select.low,
                select.high,
                if select.clamp { 1 } else { 0 }
            ),
            Self::PackedF16Fma {
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
                ..
            } => format!(
                "xenora_pk_f16_fma({}, {}, {}, {}u, {}u, {}u, {}u, {}u)",
                name(first),
                name(second),
                name(third),
                low_neg,
                high_neg,
                select.low,
                select.high,
                if select.clamp { 1 } else { 0 }
            ),
            Self::MergeLanes {
                mask,
                active,
                inactive,
            } => format!(
                "((0x{mask:08x}u >> {lane}) & 1u) != 0u ? {} : {}",
                name(active),
                name(inactive)
            ),
            Self::MergeRuntime {
                mask,
                active,
                inactive,
            } => format!(
                "(({} >> {lane}) & 1u) != 0u ? {} : {}",
                name(mask),
                name(active),
                name(inactive)
            ),
            Self::JoinRuntime {
                test,
                mask,
                fallthrough,
                taken,
            } => {
                // `execnz` is the only nonzero-taken test: for it a nonzero mask
                // selects the taken path instead of the fall-through.
                let (nonzero, zero) = if test == "execnz" || test == "scc1" || test == "vccnz" {
                    (name(taken), name(fallthrough))
                } else {
                    (name(fallthrough), name(taken))
                };
                format!("{} != 0u ? {} : {}", name(mask), nonzero, zero)
            }
            Self::ScalarTest64Eq {
                not_equal,
                left_lo,
                left_hi,
                right_lo,
                right_hi,
            } => {
                let (llo, lhi, rlo, rhi) =
                    (name(left_lo), name(left_hi), name(right_lo), name(right_hi));
                if not_equal {
                    format!("({llo} != {rlo} || {lhi} != {rhi}) ? 1u : 0u")
                } else {
                    format!("({llo} == {rlo} && {lhi} == {rhi}) ? 1u : 0u")
                }
            }
            Self::ScalarBitTest {
                expected,
                low,
                high,
                bit_index,
                ..
            } => {
                let low = name(low);
                let index = name(bit_index);
                let word = match high {
                    Some(high) => format!("((({index} & 32u) != 0u) ? {} : {low})", name(high)),
                    None => low,
                };
                format!(
                    "((({word} >> ({index} & 31u)) & 1u) == {}u) ? 1u : 0u",
                    u32::from(expected)
                )
            }
            Self::VccArithmetic {
                primitive,
                left,
                right,
                mask,
                flag,
            } => {
                let (left, right) = (name(left), name(right));
                let bit = format!("(({} >> {lane}) & 1u)", name(mask));
                // Guide 12.7: widen the carry/borrow check before adding the input bit.
                match (primitive, flag) {
                    (VectorVcc::Select, false) => format!("{bit} != 0u ? {right} : {left}"),
                    (VectorVcc::AddCarry, false) => format!("{left} + {right} + {bit}"),
                    (VectorVcc::AddCarry, true) => {
                        format!("uint((ulong({left}) + ulong({right}) + {bit}) >> 32u)")
                    }
                    (VectorVcc::SubtractBorrow, false) => format!("{left} - {right} - {bit}"),
                    (VectorVcc::SubtractBorrow, true) => {
                        format!("uint(ulong({right}) + {bit} > ulong({left}))")
                    }
                    _ => unreachable!("not a VCC arithmetic operation"),
                }
            }
            Self::Reuse(source) => name(source),
            Self::ImageLoad {
                x,
                y,
                mip,
                component,
                ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (x, y, mip) = (name(x), name(y), name(mip));
                format!(
                    "((({mip} < tex0.get_num_mip_levels()) && ({x} < tex0.get_width({mip})) && ({y} < tex0.get_height({mip}))) ? as_type<uint>(tex0.read(uint2({x}, {y}), {mip}).{channel}) : 0u)"
                )
            }
            Self::ImageGetResInfo { mip, component } => {
                let mip = name(mip);
                let valid = format!("({mip} < tex0.get_num_mip_levels())");
                let value = match component {
                    0 => format!("tex0.get_width({mip})"),
                    1 => format!("tex0.get_height({mip})"),
                    2 => "1u".to_string(),
                    3 => "tex0.get_num_mip_levels()".to_string(),
                    _ => unreachable!("resource-information component"),
                };
                format!("(({valid}) ? {value} : 0u)")
            }
            Self::Sample {
                u,
                v,
                lod,
                component,
                ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                format!(
                    "as_type<uint>(tex0.sample(samp0, float2(as_type<float>({}), as_type<float>({})), level(as_type<float>({}))).{channel})",
                    name(u),
                    name(v),
                    name(lod),
                )
            }
            Self::SampleD {
                u, v, component, ..
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                format!(
                    "as_type<uint>(tex0.sample(samp0, float2(as_type<float>({}), as_type<float>({})), level(float(sample_d_safe_mip))).{channel})",
                    name(u),
                    name(v),
                )
            }
            Self::Gather4 {
                u,
                v,
                component,
                gather_index,
                ..
            } => {
                let channel = ["x", "y", "z", "w"][usize::from(component)];
                let element = ["x", "y", "z", "w"][usize::from(gather_index)];
                format!(
                    "as_type<uint>(tex0.gather(samp0, float2(as_type<float>({}), as_type<float>({})), int2(0), component::{channel}).{element})",
                    name(u),
                    name(v),
                )
            }
            Self::ScalarTest {
                relation,
                signed,
                left,
                right,
            } => {
                let (left, right) = (name(left), name(right));
                let test = relation_expression(relation, signed, &left, &right);
                format!("({test}) ? 1u : 0u")
            }
            Self::Store { .. }
            | Self::DsWrite { .. }
            | Self::DsWrite2 { .. }
            | Self::DsRead { .. }
            | Self::DsPermute { .. }
            | Self::DsAtomic { .. }
            | Self::DsBarrier
            | Self::ScalarBranch { .. }
            | Self::CarryMask { .. }
            | Self::LaneMask { .. }
            | Self::RuntimeElse { .. }
            | Self::RuntimeBranch { .. }
            | Self::ImageStore { .. }
            | Self::ImageStoreBarrier => unreachable!("not a per-thread expression"),
        }
    }
}

/// The MSL operator of a relation; `None` for F and T, which read no operand.
fn relation_symbol(relation: CompareRelation) -> Option<&'static str> {
    Some(match relation {
        CompareRelation::Less => "<",
        CompareRelation::Equal => "==",
        CompareRelation::LessOrEqual => "<=",
        CompareRelation::Greater => ">",
        CompareRelation::NotEqual => "!=",
        CompareRelation::GreaterOrEqual => ">=",
        // F and T read no operand; the float-only relations (#786) have no
        // single MSL operator and are lowered by `float_compare_expression`.
        CompareRelation::False
        | CompareRelation::True
        | CompareRelation::Ordered
        | CompareRelation::Unordered
        | CompareRelation::NotGreaterOrEqual
        | CompareRelation::NotLessOrGreater
        | CompareRelation::NotGreater
        | CompareRelation::NotLessOrEqual
        | CompareRelation::NotEqualOrUnordered
        | CompareRelation::NotLess => return None,
    })
}

/// A VOPC binary32 compare (#786) on the raw `uint` bits, with no float
/// arithmetic, so the result cannot depend on the Metal math mode: a NaN is an
/// exponent of all ones with a nonzero fraction (quiet or signalling), and an
/// ordered pair compares through a key that maps the binary32 order onto
/// unsigned order with both zeros mapped to one key (+0 == -0).
fn float_compare_expression(relation: CompareRelation, left: &str, right: &str) -> String {
    let nan = |v: &str| format!("(({v} & 0x7fffffffu) > 0x7f800000u)");
    let key = |v: &str| {
        format!(
            "((({v} << 1u) == 0u) ? 0x80000000u : ((({v} & 0x80000000u) != 0u) ? ~{v} : ({v} | 0x80000000u)))"
        )
    };
    let ordered = format!("!({} || {})", nan(left), nan(right));
    let holds = |symbol: &str| format!("({ordered} && {} {symbol} {})", key(left), key(right));
    match relation {
        CompareRelation::False => "false".to_string(),
        CompareRelation::True => "true".to_string(),
        CompareRelation::Less => holds("<"),
        CompareRelation::Equal => holds("=="),
        CompareRelation::LessOrEqual => holds("<="),
        CompareRelation::Greater => holds(">"),
        // LG: S0 < S1 || S0 > S1, false on unordered operands.
        CompareRelation::NotEqual => holds("!="),
        CompareRelation::GreaterOrEqual => holds(">="),
        CompareRelation::Ordered => format!("({ordered})"),
        CompareRelation::Unordered => format!("!({ordered})"),
        CompareRelation::NotGreaterOrEqual => format!("!{}", holds(">=")),
        CompareRelation::NotLessOrGreater => format!("!{}", holds("!=")),
        CompareRelation::NotGreater => format!("!{}", holds(">")),
        CompareRelation::NotLessOrEqual => format!("!{}", holds("<=")),
        CompareRelation::NotEqualOrUnordered => format!("!{}", holds("==")),
        CompareRelation::NotLess => format!("!{}", holds("<")),
    }
}

/// A 32-bit integer relation.
fn relation_expression(relation: CompareRelation, signed: bool, left: &str, right: &str) -> String {
    match relation_symbol(relation) {
        None => (relation == CompareRelation::True).to_string(),
        Some(symbol) if signed => {
            format!("as_type<int>({left}) {symbol} as_type<int>({right})")
        }
        Some(symbol) => format!("{left} {symbol} {right}"),
    }
}

fn compare_expression(op: VectorCompareOp, left: &str, right: &str) -> String {
    if op.semantics().signedness == Signedness::Float {
        return float_compare_expression(op.relation(), left, right);
    }
    let Some(symbol) = relation_symbol(op.relation()) else {
        return (op.relation() == CompareRelation::True).to_string();
    };
    if op.semantics().width == 16 {
        // Guide §§6.2, 6.2.5 and 6.8: the e32 form reads the low half.
        let half = |value| {
            if op.signed() {
                format!("as_type<short>(ushort({value}))")
            } else {
                format!("ushort({value})")
            }
        };
        format!("{} {symbol} {}", half(left), half(right))
    } else if op.signed() && op.semantics().width == 64 {
        format!("as_type<long>({left}) {symbol} as_type<long>({right})")
    } else if op.semantics().width == 64 {
        format!("{left} {symbol} {right}")
    } else {
        relation_expression(op.relation(), op.signed(), left, right)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binary {
    /// A registry VOP2 integer or binary32 operation (or a VOP3 integer
    /// encoding), lowered by its typed template.
    Vector(VectorBinary),
}

impl Binary {
    fn operator(self) -> (&'static str, &'static str) {
        match self {
            // The graphics path prints binary32 values with these symbols.
            Self::Vector(VectorBinary::AddF32) => ("add.f32", "+"),
            Self::Vector(VectorBinary::SubF32) => ("sub.f32", "-"),
            Self::Vector(VectorBinary::MulF32) => ("mul.f32", "*"),
            Self::Vector(VectorBinary::MulLegacyF32) => ("mul_legacy.f32", "*"),
            Self::Vector(operation) => (
                match operation {
                    VectorBinary::Add => "add.u32",
                    VectorBinary::Sub => "sub.u32",
                    VectorBinary::Xnor => "xnor.b32",
                    VectorBinary::MinSigned => "min.i32",
                    VectorBinary::MinUnsigned => "min.u32",
                    VectorBinary::MaxSigned => "max.i32",
                    VectorBinary::MaxUnsigned => "max.u32",
                    VectorBinary::Mul24Signed => "mul24.i32",
                    VectorBinary::Mul24Unsigned => "mul24.u32",
                    VectorBinary::MulHi24Signed => "mulhi24.i32",
                    VectorBinary::MulHi24Unsigned => "mulhi24.u32",
                    VectorBinary::MulUnsigned => "mul.u32",
                    VectorBinary::MulHiUnsigned => "mulhi.u32",
                    VectorBinary::MulHiSigned => "mulhi.i32",
                    VectorBinary::And => "and.b32",
                    VectorBinary::Or => "or.b32",
                    VectorBinary::Xor => "xor.b32",
                    VectorBinary::ShiftLeft => "lshl.b32",
                    VectorBinary::ShiftRight => "lshr.b32",
                    VectorBinary::ArithmeticShiftRight => "ashr.i32",
                    VectorBinary::MinF32 => "min.f32",
                    VectorBinary::MaxF32 => "max.f32",
                    VectorBinary::AddF16 => "add.f16",
                    VectorBinary::SubF16 => "sub.f16",
                    VectorBinary::MulF16 => "mul.f16",
                    VectorBinary::MinF16 => "min.f16",
                    VectorBinary::MaxF16 => "max.f16",
                    VectorBinary::FmacF16 => "fmac.f16",
                    VectorBinary::CvtPkrtzF16F32 => "cvt.pkrtz.f16.f32",
                    VectorBinary::PackB32F16 => "pack.b32.f16",
                    VectorBinary::LdexpF16 => "ldexp.f16",
                    VectorBinary::AddF32
                    | VectorBinary::SubF32
                    | VectorBinary::MulF32
                    | VectorBinary::MulLegacyF32 => {
                        unreachable!("binary32 arithmetic has a symbol")
                    }
                },
                "",
            ),
        }
    }
}

/// The MSL template of each per-lane registry operation. Integer arithmetic is
/// on `uint` (wrapping); signed forms reinterpret with `as_type`, and the
/// 24-bit forms sign-extend bit 23 with a shift pair or mask to 24 bits first.
/// The MSL expression of a one-source vector operation on the raw dword bits.
///
/// The compute and graphics emitters share this builder so the VOP1 unary
/// semantics have a single implementation; callers keep the value in a dword
/// slot and reinterpret it with `as_type` when a floating-point result is
/// needed.
pub(crate) fn unary_expression(operation: VectorUnary, src: &str) -> String {
    // AMD guide 12.8: all three scans return -1 if no bit matches.
    match operation {
        VectorUnary::Not => format!("~{src}"),
        VectorUnary::ReverseBits => format!("reverse_bits({src})"),
        VectorUnary::FindHighUnsigned => {
            format!("{src} == 0u ? 0xffffffffu : clz({src})")
        }
        VectorUnary::FindLow => format!("{src} == 0u ? 0xffffffffu : ctz({src})"),
        VectorUnary::FindHighSigned => format!(
            "({src} == 0u || {src} == 0xffffffffu) ? 0xffffffffu : clz({src} ^ (0u - ({src} >> 31u)))"
        ),
        VectorUnary::TruncateF32
        | VectorUnary::CeilingF32
        | VectorUnary::RoundNearestEvenF32
        | VectorUnary::FloorF32 => float_rounding_expression(operation, src),
        VectorUnary::ConvertI32ToF32
        | VectorUnary::ConvertU32ToF32
        | VectorUnary::ConvertUbyte0ToF32
        | VectorUnary::ConvertUbyte1ToF32
        | VectorUnary::ConvertUbyte2ToF32
        | VectorUnary::ConvertUbyte3ToF32 => int_to_f32_expression(operation, src),
        VectorUnary::ConvertF16ToF32 => format!("xenora_f16_to_f32({src})"),
        VectorUnary::ConvertF32ToF16 => format!("xenora_f32_to_f16({src})"),
        VectorUnary::ConvertU16ToF16 => format!("xenora_u16_to_f16({src})"),
        VectorUnary::ConvertI16ToF16 => format!("xenora_i16_to_f16({src})"),
        VectorUnary::ConvertF16ToU16 => format!("xenora_f16_to_u16({src})"),
        VectorUnary::ConvertF16ToI16 => format!("xenora_f16_to_i16({src})"),
        VectorUnary::ConvertF32ToU32 => format!("xenora_f32_to_u32({src})"),
        VectorUnary::ConvertF32ToI32 => format!("xenora_f32_to_i32({src})"),
        VectorUnary::ConvertRpiF32ToI32 => format!(
            "xenora_f32_to_i32({})",
            float_rounding_expression(VectorUnary::ConvertRpiF32ToI32, src)
        ),
        VectorUnary::ConvertFlrF32ToI32 => format!(
            "xenora_f32_to_i32({})",
            float_rounding_expression(VectorUnary::FloorF32, src)
        ),
        VectorUnary::ConvertI4ToF32 => format!("xenora_i4_to_f32({src})"),
        VectorUnary::TruncateF16 => format!("xenora_f16_integral({src}, 0u)"),
        VectorUnary::FloorF16 => format!("xenora_f16_integral({src}, 1u)"),
        VectorUnary::CeilingF16 => format!("xenora_f16_integral({src}, 2u)"),
        VectorUnary::RoundNearestEvenF16 => format!("xenora_f16_integral({src}, 3u)"),
        VectorUnary::SatPackU8I16 => format!(
            "(uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort({src} & 0xffffu))), -128, 127)))) | (uint(as_type<uchar>(char(clamp(int(as_type<short>(ushort({src} >> 16u))), -128, 127)))) << 8u))"
        ),
        VectorUnary::FractF16 => format!("xenora_f16_fract({src})"),
        VectorUnary::FrexpMantF16 => format!("xenora_f16_frexp_mant({src})"),
        VectorUnary::FrexpExpI16F16 => format!("xenora_f16_frexp_exp({src})"),
        VectorUnary::FractF32 => format!("xenora_f32_fract({src})"),
        VectorUnary::FrexpMantF32 => format!("xenora_f32_frexp_mant({src})"),
        VectorUnary::FrexpExpI32F32 => format!("xenora_f32_frexp_exp({src})"),
    }
}

pub(crate) fn vector_expression(operation: VectorBinary, left: &str, right: &str) -> String {
    let f16 = |value: &str| format!("(({value}) & 0xffffu)");
    match operation {
        VectorBinary::AddF16 => {
            return format!("xenora_f16_add({}, {})", f16(left), f16(right));
        }
        VectorBinary::SubF16 => {
            return format!("xenora_f16_add({}, ({}) ^ 0x8000u)", f16(left), f16(right));
        }
        VectorBinary::MulF16 => {
            return format!("xenora_f16_mul({}, {})", f16(left), f16(right));
        }
        VectorBinary::MinF16 => {
            return format!("xenora_f16_min({}, {})", f16(left), f16(right));
        }
        VectorBinary::MaxF16 => {
            return format!("xenora_f16_max({}, {})", f16(left), f16(right));
        }
        VectorBinary::CvtPkrtzF16F32 => {
            return format!("xenora_pkrtz_f16({left}, {right})");
        }
        VectorBinary::PackB32F16 => {
            return format!("(({left}) & 0xffffu) | ((({right}) & 0xffffu) << 16u)");
        }
        VectorBinary::LdexpF16 => {
            return format!("xenora_f16_ldexp(({left}) & 0xffffu, ({right}) & 0xffffu)");
        }
        _ => {}
    }
    let int = |value: &str| format!("as_type<int>({value})");
    let i24 = |value: &str| format!("(as_type<int>({value} << 8u) >> 8)");
    let u24 = |value: &str| format!("({value} & 0x00ffffffu)");
    match operation {
        VectorBinary::AddF16
        | VectorBinary::SubF16
        | VectorBinary::MulF16
        | VectorBinary::MinF16
        | VectorBinary::MaxF16
        | VectorBinary::FmacF16
        | VectorBinary::CvtPkrtzF16F32
        | VectorBinary::PackB32F16
        | VectorBinary::LdexpF16 => unreachable!("binary16 operations are handled above"),
        VectorBinary::Add => format!("{left} + {right}"),
        VectorBinary::Sub => format!("{left} - {right}"),
        VectorBinary::Xnor => format!("~({left} ^ {right})"),
        VectorBinary::MinSigned => format!("as_type<uint>(min({}, {}))", int(left), int(right)),
        VectorBinary::MinUnsigned => format!("min({left}, {right})"),
        VectorBinary::MaxSigned => format!("as_type<uint>(max({}, {}))", int(left), int(right)),
        VectorBinary::MaxUnsigned => format!("max({left}, {right})"),
        // The low 32 bits of a product do not depend on signedness, so the
        // sign-extended factors multiply as wrapping uint.
        VectorBinary::Mul24Signed => format!(
            "as_type<uint>({}) * as_type<uint>({})",
            i24(left),
            i24(right)
        ),
        VectorBinary::Mul24Unsigned => format!("{} * {}", u24(left), u24(right)),
        VectorBinary::MulHi24Signed => {
            format!("as_type<uint>(mulhi({}, {}))", i24(left), i24(right))
        }
        VectorBinary::MulHi24Unsigned => format!("mulhi({}, {})", u24(left), u24(right)),
        VectorBinary::MulUnsigned => format!("{left} * {right}"),
        VectorBinary::MulHiUnsigned => format!("mulhi({left}, {right})"),
        VectorBinary::MulHiSigned => {
            format!("as_type<uint>(mulhi({}, {}))", int(left), int(right))
        }
        VectorBinary::And => format!("{left} & {right}"),
        VectorBinary::Or => format!("{left} | {right}"),
        VectorBinary::Xor => format!("{left} ^ {right}"),
        // MSL leaves shifts by 32 or more undefined; the guide reads S0[4:0].
        VectorBinary::ShiftLeft => format!("{left} << ({right} & 31u)"),
        VectorBinary::ShiftRight => format!("{left} >> ({right} & 31u)"),
        VectorBinary::ArithmeticShiftRight => {
            format!("as_type<uint>(as_type<int>({left}) >> ({right} & 31u))")
        }
        // Guide 12.7 page 131: IEEE binary32 arithmetic, rounded to nearest
        // even. The kernel turns off contraction and reassociation, and the
        // library is built in safe math mode. Metal flushes subnormal inputs
        // and results, which the interpreters refuse (vector-binary-f32.md).
        VectorBinary::AddF32 => float_arithmetic(left, "+", right),
        VectorBinary::SubF32 => float_arithmetic(left, "-", right),
        VectorBinary::MulF32 => float_arithmetic(left, "*", right),
        VectorBinary::MulLegacyF32 => legacy_multiply_expression(left, right),
        VectorBinary::MinF32 => float_select_expression(true, left, right),
        VectorBinary::MaxF32 => float_select_expression(false, left, right),
    }
}

/// One 16-bit lane of a dword operand: the low half, or the high half moved
/// down. The shift is on the unsigned word so the conversion only truncates.
fn packed_half(operand: &str, high: bool) -> String {
    if high {
        format!("ushort({operand} >> 16u)")
    } else {
        format!("ushort({operand})")
    }
}

/// The IR mnemonic of a packed operation (guide 12.10 naming).
fn packed_ir_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::AddU16 => "add.u16",
        VectorPacked::AddI16 => "add.i16",
        VectorPacked::SubU16 => "sub.u16",
        VectorPacked::SubI16 => "sub.i16",
        VectorPacked::MultiplyLowU16 => "mul_lo.u16",
        VectorPacked::MultiplyAddI16 => "mad.i16",
        VectorPacked::MultiplyAddU16 => "mad.u16",
        VectorPacked::MinU16 => "min.u16",
        VectorPacked::MinI16 => "min.i16",
        VectorPacked::MaxU16 => "max.u16",
        VectorPacked::MaxI16 => "max.i16",
        VectorPacked::ShiftLeftB16 => "lshlrev.b16",
        VectorPacked::ShiftRightB16 => "lshrrev.b16",
        VectorPacked::ArithmeticShiftRightI16 => "ashrrev.i16",
        VectorPacked::Dot2I16 => "dot2.i16",
        VectorPacked::Dot2U16 => "dot2.u16",
        VectorPacked::Dot4I8 => "dot4.i8",
        VectorPacked::Dot4U8 => "dot4.u8",
        VectorPacked::Dot8I4 => "dot8.i4",
        VectorPacked::Dot8U4 => "dot8.u4",
        VectorPacked::AddF16 => "add.f16",
        VectorPacked::MulF16 => "mul.f16",
        VectorPacked::MinF16 => "min.f16",
        VectorPacked::MaxF16 => "max.f16",
        VectorPacked::FmaF16 => "fma.f16",
    }
}

/// The extra IR text of a packed binary16 negate modifier pair, or nothing
/// when both masks are clear.
fn packed_neg_suffix(low_neg: u8, high_neg: u8) -> String {
    let mut suffix = String::new();
    if low_neg != 0 {
        suffix.push_str(&format!(" neg_lo={low_neg}"));
    }
    if high_neg != 0 {
        suffix.push_str(&format!(" neg_hi={high_neg}"));
    }
    suffix
}

/// The IR text of the non-default VOP3P selection and clamp fields.
fn packed_select_ir_suffix(select: PackedSelect) -> String {
    let mut suffix = String::new();
    if select.low != 0 {
        suffix.push_str(&format!(" sel_lo={}", select.low));
    }
    if select.high != 0b111 {
        suffix.push_str(&format!(" sel_hi={}", select.high));
    }
    if select.clamp {
        suffix.push_str(" clamp");
    }
    suffix
}

/// MSL helper suffix of a packed binary16 form (guide 12.10, page 164).
fn f16_helper_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::AddF16 => "add",
        VectorPacked::MulF16 => "mul",
        VectorPacked::MinF16 => "min",
        VectorPacked::MaxF16 => "max",
        VectorPacked::FmaF16 => "fma",
        _ => unreachable!("only the packed binary16 forms use the binary16 template"),
    }
}

/// MSL helper suffix of a dot product (guide 12.10, printed pages 164-165).
pub(crate) fn dot_helper_name(operation: VectorPacked) -> &'static str {
    match operation {
        VectorPacked::Dot2I16 => "dot2_i16",
        VectorPacked::Dot2U16 => "dot2_u16",
        VectorPacked::Dot4I8 => "dot4_i8",
        VectorPacked::Dot4U8 => "dot4_u8",
        VectorPacked::Dot8I4 => "dot8_i4",
        VectorPacked::Dot8U4 => "dot8_u4",
        _ => unreachable!("only the six dot products use the dot template"),
    }
}

/// The MSL expression of a two-source VOP3P packed operation on the raw dword
/// words, honouring the OP_SEL/OP_SEL_HI half selection and CLAMP.
///
/// Every half is computed on `ushort` or a wider integer, so the 16-bit
/// results wrap at 16 bits unless CLAMP is set, in which case the integer
/// add and subtract forms saturate to their signed or unsigned range (guide
/// 6.5, printed page 48). The shifts read the low-half count from S0[3:0] and
/// the high-half count from S0[19:16] of the selected count half.
pub(crate) fn packed_expression(
    operation: VectorPacked,
    left: &str,
    right: &str,
    select: PackedSelect,
) -> String {
    let half = |high: bool| {
        let mask = if high { select.high } else { select.low };
        let first = packed_half(left, mask & 1 != 0);
        let second = packed_half(right, (mask >> 1) & 1 != 0);
        match operation {
            VectorPacked::AddI16 => {
                if select.clamp {
                    format!(
                        "xenora_sat_i16(int(as_type<short>(ushort({first}))) + int(as_type<short>(ushort({second}))))"
                    )
                } else {
                    format!("ushort({first} + {second})")
                }
            }
            VectorPacked::AddU16 => {
                if select.clamp {
                    format!("xenora_sat_u16(ulong({first}) + ulong({second}))")
                } else {
                    format!("ushort({first} + {second})")
                }
            }
            VectorPacked::SubI16 => {
                if select.clamp {
                    format!(
                        "xenora_sat_i16(int(as_type<short>(ushort({first}))) - int(as_type<short>(ushort({second}))))"
                    )
                } else {
                    format!("ushort({first} - {second})")
                }
            }
            VectorPacked::SubU16 => {
                if select.clamp {
                    format!("xenora_sat_u16_signed(long({first}) - long({second}))")
                } else {
                    format!("ushort({first} - {second})")
                }
            }
            VectorPacked::MultiplyLowU16 => {
                format!("ushort(uint({first}) * uint({second}))")
            }
            // Guide 12.10: MIN keeps S0 on a strict compare, MAX keeps S0 when
            // S0 >= S1. The operands are 16-bit integers, so equal halves have
            // identical bits and the tie direction only matters as documentation.
            VectorPacked::MinU16 => format!("({first} < {second} ? {first} : {second})"),
            VectorPacked::MaxU16 => format!("({first} >= {second} ? {first} : {second})"),
            VectorPacked::MinI16 => {
                format!("as_type<short>({first}) < as_type<short>({second}) ? {first} : {second}")
            }
            VectorPacked::MaxI16 => {
                format!("as_type<short>({first}) >= as_type<short>({second}) ? {first} : {second}")
            }
            VectorPacked::ShiftLeftB16 => format!("ushort(uint({second}) << ({first} & 0xfu))"),
            VectorPacked::ShiftRightB16 => format!("ushort(uint({second}) >> ({first} & 0xfu))"),
            VectorPacked::ArithmeticShiftRightI16 => {
                format!("ushort(as_type<short>({second}) >> ({first} & 0xfu))")
            }
            VectorPacked::MultiplyAddI16
            | VectorPacked::MultiplyAddU16
            | VectorPacked::Dot2I16
            | VectorPacked::Dot2U16
            | VectorPacked::Dot4I8
            | VectorPacked::Dot4U8
            | VectorPacked::Dot8I4
            | VectorPacked::Dot8U4
            | VectorPacked::FmaF16
            | VectorPacked::AddF16
            | VectorPacked::MulF16
            | VectorPacked::MinF16
            | VectorPacked::MaxF16 => {
                unreachable!("this operation has a dedicated three-source or binary16 template")
            }
        }
    };
    format!("(uint({}) | (uint({}) << 16u))", half(false), half(true))
}

/// The MSL expression of a VOP3P packed multiply-add, honouring OP_SEL and
/// CLAMP. The product and the sum wrap at 16 bits, or saturate to the signed or
/// unsigned 16-bit range when CLAMP is set.
pub(crate) fn packed_mad_expression(
    operation: VectorPacked,
    first: &str,
    second: &str,
    third: &str,
    select: PackedSelect,
) -> String {
    debug_assert!(operation.is_multiply_add());
    let signed = matches!(operation, VectorPacked::MultiplyAddI16);
    let half = |high: bool| {
        let mask = if high { select.high } else { select.low };
        let a = packed_half(first, mask & 1 != 0);
        let b = packed_half(second, (mask >> 1) & 1 != 0);
        let c = packed_half(third, (mask >> 2) & 1 != 0);
        if select.clamp {
            if signed {
                format!(
                    "xenora_sat_i16(int(as_type<short>(ushort({a}))) * int(as_type<short>(ushort({b}))) + int(as_type<short>(ushort({c}))))"
                )
            } else {
                format!("xenora_sat_u16(ulong({a}) * ulong({b}) + ulong({c}))")
            }
        } else {
            format!("ushort(uint({a}) * uint({b}) + uint({c}))")
        }
    };
    format!("(uint({}) | (uint({}) << 16u))", half(false), half(true))
}

fn float_arithmetic(left: &str, symbol: &str, right: &str) -> String {
    format!("as_type<uint>(as_type<float>({left}) {symbol} as_type<float>({right}))")
}

/// Guide 12.7 page 131 V_MUL_LEGACY_F32: the DX9 rule makes zero times any
/// operand zero, so a zero input wins even against NaN or infinity. The guide
/// does not pin the exact zero sign; the lowering keeps the multiplication
/// sign bit, and the independent tests do not treat that sign as specified.
fn legacy_multiply_expression(left: &str, right: &str) -> String {
    format!(
        "(({left} & 0x7fffffffu) == 0u || ({right} & 0x7fffffffu) == 0u) ? (({left} ^ {right}) & 0x80000000u) : {}",
        float_arithmetic(left, "*", right)
    )
}

/// Guide 12.7 V_MIN_F32 (page 132) and V_MAX_F32 (page 133) on the register
/// bits, with no Metal float operation (`fmin` and `fmax` differ on signed
/// zeros): a NaN operand gives the other operand (S1 when both are NaN; the
/// interpreters refuse signalling NaNs), a +0/-0 pair gives -0 for MIN and +0
/// for MAX, and otherwise the sign-magnitude words are compared as ordered
/// keys (S0 < S1 ? S0 : S1, or S0 >= S1 ? S0 : S1).
fn float_select_expression(minimum: bool, left: &str, right: &str) -> String {
    let nan = |value: &str| format!("({value} & 0x7fffffffu) > 0x7f800000u");
    let key = |value: &str| {
        format!("({value} ^ (as_type<uint>(as_type<int>({value}) >> 31) | 0x80000000u))")
    };
    let (zeros, order) = if minimum {
        (format!("{left} | {right}"), "<")
    } else {
        (format!("{left} & {right}"), ">=")
    };
    format!(
        "{} ? {right} : {} ? {left} : (({left} | {right}) & 0x7fffffffu) == 0u ? ({zeros}) : {} {order} {} ? {left} : {right}",
        nan(left),
        nan(right),
        key(left),
        key(right)
    )
}

// Each bit is either known zero, known one or unconstrained.
#[derive(Clone, Copy)]
struct KnownBits {
    zero: u32,
    one: u32,
    values: Option<[u32; 2]>,
}

impl KnownBits {
    const UNKNOWN: Self = Self {
        zero: 0,
        one: 0,
        values: None,
    };

    fn constant(value: u32) -> Self {
        Self {
            zero: !value,
            one: value,
            values: Some([value; 2]),
        }
    }

    fn and(self, other: Self) -> Self {
        Self {
            zero: self.zero | other.zero,
            one: self.one & other.one,
            values: None,
        }
    }

    fn or(self, other: Self) -> Self {
        Self {
            zero: self.zero & other.zero,
            one: self.one | other.one,
            values: None,
        }
    }

    fn xor(self, other: Self) -> Self {
        Self {
            zero: (self.zero & other.zero) | (self.one & other.one),
            one: (self.zero & other.one) | (self.one & other.zero),
            values: None,
        }
    }
}

/// Conservative wave-uniformity proof for values in the lifted operation stream.
/// A value is uniform only when it is a constant, a wave mask, or pure arithmetic
/// of other proven-uniform values. Memory, lane identity and lane merges are
/// intentionally non-uniform even when a particular fixture happens to load the
/// same bits in every lane.
fn wave_uniform_values(operations: &[(usize, Op)]) -> Vec<bool> {
    let mut uniform = Vec::with_capacity(operations.len());
    for operation in operations.iter().map(|(_, operation)| *operation) {
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load(_)
            | Op::LaneIndex
            | Op::BufferLoad { .. }
            | Op::BufferStore { .. }
            | Op::TypedBufferLoad { .. }
            | Op::TypedBufferStore { .. }
            | Op::BufferAtomicAdd { .. }
            | Op::BufferAtomicCmpSwap { .. }
            | Op::FlatLoad { .. }
            | Op::FlatStore { .. }
            | Op::ScratchLoad { .. }
            | Op::ScratchStore { .. }
            | Op::MergeLanes { .. }
            | Op::MergeRuntime { .. }
            | Op::VccArithmetic { .. }
            | Op::DsRead { .. }
            | Op::DsAtomic { returns: true, .. } => false,
            _ => operation.operands().iter().all(|value| uniform[value.0]),
        });
    }
    uniform
}

/// Reject biased samples unless their coordinates are provably wave-uniform.
/// That is the bounded domain in which the derivative-computed LOD is zero, so
/// the leading instruction bias can be lowered as the explicit Metal level.
fn validate_bounded_sample_operations(operations: &[(usize, Op)]) -> Result<(), CompileError> {
    let uniform = wave_uniform_values(operations);
    for (offset, operation) in operations {
        if let Op::Sample {
            u, v, biased: true, ..
        } = operation
            && (!uniform[u.0] || !uniform[v.0])
        {
            return Err(CompileError::Verify {
                offset: *offset,
                reason: "biased image sample coordinates are not statically wave-uniform",
            });
        }
    }
    Ok(())
}

/// Compiles explicitly tagged raw machine code to a synthetic Metal compute kernel.
///
/// Bind disjoint input and output word buffers according to the returned
/// compute output contract, and dispatch one invocation per input word in
/// a one-dimensional grid. Equivalent to
/// [`compile_with`] using [`CompileOptions::default`].
pub fn compile(architecture: Architecture, bytes: &[u8]) -> Result<CompiledShader, CompileError> {
    compile_with(architecture, bytes, CompileOptions::default())
}

/// Compiles like [`compile`], with optional IR passes selected by `options`.
pub fn compile_with(
    architecture: Architecture,
    bytes: &[u8],
    options: CompileOptions,
) -> Result<CompiledShader, CompileError> {
    let decoded = decode_fixture(architecture, bytes)?;
    let mut operations = lift(&decoded, bytes.len())?;
    validate_bounded_sample_operations(&operations)?;
    if options.fold_constants {
        fold_constant_ops(&mut operations);
    }
    // Fold first so a constant expression is `const.u32` before reuse. CSE does
    // not fold, and it does not turn those constants back into arithmetic.
    if options.eliminate_common_subexpressions {
        eliminate_common_subexpressions(&mut operations);
    }

    let output_memory = if operations
        .iter()
        .any(|(_, op)| matches!(op, Op::FlatLoad { .. } | Op::FlatStore { .. }))
    {
        ComputeOutputMemory::FlatAperture
    } else if operations.iter().any(|(_, op)| matches!(op, Op::LaneIndex)) {
        ComputeOutputMemory::SharedIndexed
    } else {
        ComputeOutputMemory::LaneLocal
    };
    let disassembly = decoded.iter().map(|line| format!("{line}\n")).collect();
    let mut ir = String::new();
    let reads_grid = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::LaneMask { .. }
                | Op::CarryMask { .. }
                | Op::DsPermute { .. }
                | Op::ScalarLoad { .. }
                | Op::BufferLoad { .. }
                | Op::BufferStore { .. }
                | Op::TypedBufferLoad { .. }
                | Op::TypedBufferStore { .. }
                | Op::BufferAtomicAdd { .. }
                | Op::BufferAtomicCmpSwap { .. }
                | Op::FlatLoad { .. }
                | Op::FlatStore { .. }
        )
    });
    let grid = if reads_grid {
        ",\n    uint grid [[threads_per_grid]]"
    } else {
        ""
    };
    let samples = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Sample { .. } | Op::SampleD { .. } | Op::Gather4 { .. }
        )
    });
    let image_loads = operations.iter().any(|(_, operation)| {
        matches!(operation, Op::ImageLoad { .. } | Op::ImageGetResInfo { .. })
    });
    let image_stores = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::ImageStore { .. }));
    if samples && (image_loads || image_stores) {
        // One texture object cannot expose both Metal sample and typed-read access.
        // The bounded fixtures keep the operations in separate programs.
        return Err(CompileError::Verify {
            offset: 0,
            reason: "typed image loads cannot be mixed with texture sampling",
        });
    }
    let uses_ds = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::DsWrite { .. }
                | Op::DsWrite2 { .. }
                | Op::DsRead { .. }
                | Op::DsAtomic { .. }
                | Op::DsBarrier
        )
    });
    let last_permute = operations
        .iter()
        .rposition(|(_, op)| matches!(op, Op::DsPermute { .. }));
    let uses_permute = last_permute.is_some();
    let uses_scatter = operations.iter().any(|(_, op)| {
        matches!(
            op,
            Op::DsPermute {
                selection: DsLaneSelection::Indexed { scatter: true, .. },
                ..
            }
        )
    });
    // A texture and sampler pair must precede the grid attribute, so the
    // parameter list is built in one piece instead of rewriting the signature.
    let sampled = if samples {
        "    texture2d<float, access::sample> tex0 [[texture(0)]],\n    sampler samp0 [[sampler(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
    } else if image_stores {
        "    texture2d<float, access::read_write> tex0 [[texture(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
    } else if image_loads {
        "    texture2d<float, access::read> tex0 [[texture(0)]],\n"
    } else {
        ""
    };
    let ternaries = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Ternary(_, _, _, _)));
    let dots = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::PackedDot(..)));
    // Helper blocks are emitted only when the operations need them, so a
    // shader that just widens binary16 does not carry the packed arithmetic and
    // packed templates.
    let packed_f16 = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::PackedF16 { .. } | Op::PackedF16Fma { .. }));
    let half_conversion = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertF16ToF32
                    | VectorUnary::ConvertF32ToF16
                    | VectorUnary::ConvertF16ToU16
                    | VectorUnary::ConvertF16ToI16,
                _
            )
        )
    });
    let integer_to_half = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertU16ToF16 | VectorUnary::ConvertI16ToF16,
                _
            )
        )
    });
    let mut helpers = String::new();
    if operations.iter().any(|(_, op)| {
        matches!(
            op,
            Op::DsAtomic {
                kind: DsAtomicKind::AddF32,
                ..
            }
        )
    }) {
        helpers.push_str(include_str!("lds_f32_add.metal"));
    }
    if ternaries {
        helpers.push_str(MED3_F32_HELPERS);
    }
    if samples || image_stores {
        helpers.push_str(SAMPLE_DOMAIN_HELPERS);
    }
    if image_stores {
        helpers.push_str(IMAGE_STORE_HELPERS);
    }
    if dots {
        helpers.push_str(DOT_HELPERS);
    }
    let med3_f16 = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Ternary(VectorTernary::Med3F16, _, _, _)));
    let ldexp_f16 = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_ldexp_f16()
        )
    });
    let half_binary = operations.iter().any(|(_, operation)| match operation {
        Op::Binary(Binary::Vector(operation), _, _) => operation.is_f16(),
        Op::Ternary(
            VectorTernary::FmaF16 | VectorTernary::Min3F16 | VectorTernary::Max3F16,
            _,
            _,
            _,
        ) => true,
        _ => false,
    });
    let pkrtz = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_pkrtz()
        )
    });
    let half_fract = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::FractF16 | VectorUnary::FrexpMantF16 | VectorUnary::FrexpExpI16F16,
                _
            )
        )
    });
    if packed_f16 || integer_to_half || half_fract || half_binary || med3_f16 {
        helpers.push_str(F16_CLASSIFY_HELPERS);
    }
    if packed_f16 || half_binary || med3_f16 {
        helpers.push_str(F16_ARITHMETIC_HELPERS);
    }
    if packed_f16 {
        helpers.push_str(F16_PACKED_HELPERS);
    }
    if integer_to_half {
        helpers.push_str(F16_INTEGER_HELPERS);
    }
    if half_conversion {
        helpers.push_str(F16_CONVERSION_HELPERS);
    }
    let half_rounding = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::TruncateF16
                    | VectorUnary::FloorF16
                    | VectorUnary::CeilingF16
                    | VectorUnary::RoundNearestEvenF16,
                _
            )
        )
    });
    if half_rounding {
        helpers.push_str(F16_ROUNDING_HELPERS);
    }
    if half_fract {
        helpers.push_str(F16_FRACT_HELPERS);
    }
    if pkrtz {
        helpers.push_str(PKRTZ_HELPERS);
    }
    if ldexp_f16 {
        helpers.push_str(F16_LDEXP_HELPERS);
    }
    if med3_f16 {
        helpers.push_str(F16_MED3_HELPERS);
    }
    let f32_fract = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::FractF32 | VectorUnary::FrexpMantF32 | VectorUnary::FrexpExpI32F32,
                _
            )
        )
    });
    if f32_fract {
        helpers.push_str(F32_FRACT_HELPERS);
    }
    let float_int = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Unary(
                VectorUnary::ConvertF32ToU32
                    | VectorUnary::ConvertF32ToI32
                    | VectorUnary::ConvertRpiF32ToI32
                    | VectorUnary::ConvertFlrF32ToI32
                    | VectorUnary::ConvertI4ToF32,
                _
            )
        )
    });
    if float_int {
        helpers.push_str(FLOAT_INT_HELPERS);
    }
    let saturating = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Packed {
                select: PackedSelect { clamp: true, .. },
                ..
            } | Op::PackedMad {
                select: PackedSelect { clamp: true, .. },
                ..
            }
        )
    });
    if saturating {
        helpers.push_str(PACKED_SAT_HELPERS);
    }
    let atomics = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::BufferAtomicAdd { .. } | Op::BufferAtomicCmpSwap { .. }
        )
    });
    let output_type = if atomics {
        "device atomic_uint* output"
    } else {
        "device uint* output"
    };
    let (thread_index, threadgroup_limit) = if uses_ds || uses_permute {
        (
            ",\n    uint thread_index [[thread_index_in_threadgroup]]",
            "[[max_total_threads_per_threadgroup(512)]]\n",
        )
    } else {
        ("", "")
    };
    let mut msl = format!(
        "#include <metal_stdlib>\nusing namespace metal;\n{helpers}{threadgroup_limit}kernel void {ENTRY_POINT}(\n    device const uint* input [[buffer(0)]],\n    {output_type} [[buffer(1)]],\n{sampled}    uint index [[thread_position_in_grid]]{grid}{thread_index}) {{\n"
    );
    if uses_ds {
        // One synthetic workgroup is one RDNA wave. A Metal threadgroup may
        // contain several such waves, each with a disjoint 256-dword partition.
        // Sixteen partitions bound the static allocation to 4096 dwords.
        // Use atomic objects for every access: addresses come from inputs and
        // colliding lanes must not cause a Metal non-atomic data race.
        msl.push_str("    threadgroup atomic_uint xenora_lds[4096];\n    const uint xenora_ds_wave_base = (thread_index >> 5u) * 256u;\n    if ((thread_index & 31u) == 0u) {\n        for (uint ds_slot = 0u; ds_slot < 256u; ds_slot += 1u) {\n            atomic_store_explicit(&xenora_lds[xenora_ds_wave_base + ds_slot], 0u, memory_order_relaxed);\n        }\n    }\n    threadgroup_barrier(mem_flags::mem_threadgroup);\n");
    }
    if operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::ScratchLoad { .. } | Op::ScratchStore { .. }))
    {
        msl.push_str(
            "    thread uchar xenora_scratch[64];
    for (uint xenora_scratch_index = 0u; xenora_scratch_index < 64u; xenora_scratch_index += 1u) {
        xenora_scratch[xenora_scratch_index] = 0u;
    }
",
        );
    }
    if uses_permute {
        msl.push_str("    threadgroup uint xenora_permute_data[512];\n    const uint xenora_permute_lane = thread_index & 31u;\n    const uint xenora_permute_local_base = thread_index - xenora_permute_lane;\n    const uint xenora_permute_grid_base = index - xenora_permute_lane;\n");
    }
    if uses_scatter {
        msl.push_str("    threadgroup atomic_uint xenora_permute_owner[512];\n");
    }
    if operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Binary(
                Binary::Vector(
                    VectorBinary::AddF32
                        | VectorBinary::SubF32
                        | VectorBinary::MulF32
                        | VectorBinary::MulLegacyF32,
                ),
                _,
                _
            ) | Op::Sample { .. }
                | Op::SampleD { .. }
                | Op::Gather4 { .. }
                | Op::ImageStore { .. }
        )
    }) {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }
    let ds_store = |index: String, value: String| {
        format!("atomic_store_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);")
    };
    let ds_load = |dest: String, index: String| {
        format!("uint {dest} = atomic_load_explicit(&xenora_lds[{index}], memory_order_relaxed);")
    };
    // Wave-uniform values: identical in every lane of an RDNA wave.
    let mut uniform = Vec::with_capacity(operations.len());
    for (index, &(offset, operation)) in operations.iter().enumerate() {
        let dest = Value(index);
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load(_)
            | Op::LaneIndex
            | Op::DsLaneAddress
            | Op::BufferLoad { .. }
            | Op::BufferStore { .. }
            | Op::BufferAtomicAdd { .. }
            | Op::BufferAtomicCmpSwap { .. }
            | Op::FlatLoad { .. }
            | Op::FlatStore { .. }
            | Op::MergeLanes { .. }
            | Op::MergeRuntime { .. }
            | Op::VccArithmetic { .. }
            | Op::DsRead { .. }
            | Op::DsPermute { .. }
            | Op::DsAtomic { returns: true, .. } => false,
            _ => operation.operands().iter().all(|value| uniform[value.0]),
        });
        let thread = |value: Value| value.to_string();
        let (step, statement) = match operation {
            Op::Load(width) => {
                let mnemonic = match width {
                    BufferLoadWidth::U8 => "load.u8",
                    BufferLoadWidth::S8 => "load.s8",
                    BufferLoadWidth::U16 => "load.u16",
                    BufferLoadWidth::S16 => "load.s16",
                    BufferLoadWidth::Dword => "load.u32",
                    BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4 => {
                        unreachable!("multiword loads lower to component operations")
                    }
                };
                (
                    format!("{dest} = {mnemonic} input[index]"),
                    format!(
                        "uint {dest} = {};",
                        operation.expression(&thread, "index", "")
                    ),
                )
            }
            Op::ScalarTest64Eq {
                not_equal,
                left_lo,
                left_hi,
                right_lo,
                right_hi,
            } => (
                format!(
                    "{dest} = test.uniform {}.u64 [{left_lo}, {left_hi}], [{right_lo}, {right_hi}]",
                    if not_equal { "NotEqual" } else { "Equal" }
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ScalarBitTest {
                expected,
                low,
                high,
                bit_index,
            } => (
                match high {
                    Some(high) => format!(
                        "{dest} = bittest.uniform.{} [{low}, {high}], {bit_index}",
                        u32::from(expected)
                    ),
                    None => format!(
                        "{dest} = bittest.uniform.{} {low}, {bit_index}",
                        u32::from(expected)
                    ),
                },
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ScalarLoad { word, old } => (
                format!("{dest} = load.uniform.u32 input[{word}], {old}"),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Constant(value) => (
                format!("{dest} = const.u32 0x{value:08x}"),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Unary(operator, source) => {
                let mnemonic = match operator {
                    VectorUnary::Not => "not.b32",
                    VectorUnary::ReverseBits => "brev.b32",
                    VectorUnary::FindHighUnsigned => "ffbh.u32",
                    VectorUnary::FindLow => "ffbl.b32",
                    VectorUnary::FindHighSigned => "ffbh.i32",
                    VectorUnary::TruncateF32 => "trunc.f32",
                    VectorUnary::CeilingF32 => "ceil.f32",
                    VectorUnary::RoundNearestEvenF32 => "rndne.f32",
                    VectorUnary::FloorF32 => "floor.f32",
                    VectorUnary::ConvertI32ToF32 => "cvt.f32.i32",
                    VectorUnary::ConvertU32ToF32 => "cvt.f32.u32",
                    VectorUnary::ConvertUbyte0ToF32 => "cvt.f32.ubyte0",
                    VectorUnary::ConvertUbyte1ToF32 => "cvt.f32.ubyte1",
                    VectorUnary::ConvertUbyte2ToF32 => "cvt.f32.ubyte2",
                    VectorUnary::ConvertUbyte3ToF32 => "cvt.f32.ubyte3",
                    VectorUnary::ConvertF16ToF32 => "cvt.f32.f16",
                    VectorUnary::ConvertF32ToF16 => "cvt.f16.f32",
                    VectorUnary::ConvertU16ToF16 => "cvt.f16.u16",
                    VectorUnary::ConvertI16ToF16 => "cvt.f16.i16",
                    VectorUnary::ConvertF16ToU16 => "cvt.u16.f16",
                    VectorUnary::ConvertF16ToI16 => "cvt.i16.f16",
                    VectorUnary::ConvertF32ToU32 => "cvt.u32.f32",
                    VectorUnary::ConvertF32ToI32 => "cvt.i32.f32",
                    VectorUnary::ConvertRpiF32ToI32 => "cvt.rpi.i32.f32",
                    VectorUnary::ConvertFlrF32ToI32 => "cvt.flr.i32.f32",
                    VectorUnary::ConvertI4ToF32 => "cvt.f32.i4",
                    VectorUnary::TruncateF16 => "trunc.f16",
                    VectorUnary::FloorF16 => "floor.f16",
                    VectorUnary::CeilingF16 => "ceil.f16",
                    VectorUnary::RoundNearestEvenF16 => "rndne.f16",
                    VectorUnary::SatPackU8I16 => "sat.pk.u8.i16",
                    VectorUnary::FractF16 => "fract.f16",
                    VectorUnary::FrexpMantF16 => "frexp.mant.f16",
                    VectorUnary::FrexpExpI16F16 => "frexp.exp.i16.f16",
                    VectorUnary::FractF32 => "fract.f32",
                    VectorUnary::FrexpMantF32 => "frexp.mant.f32",
                    VectorUnary::FrexpExpI32F32 => "frexp.exp.i32.f32",
                };
                (
                    format!("{dest} = {mnemonic} {source}"),
                    format!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::Binary(operator, left, right) => (
                format!("{dest} = {} {left}, {right}", operator.operator().0),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Ternary(kind, first, second, third) => (
                format!(
                    "{dest} = {} {first}, {second}, {third}",
                    match kind {
                        VectorTernary::Med3F32 => "ternary.Med3F32",
                        VectorTernary::FmaF16 => "fmac.f16",
                        VectorTernary::Min3F16 => "min3.f16",
                        VectorTernary::Max3F16 => "max3.f16",
                        VectorTernary::Med3F16 => "med3.f16",
                        VectorTernary::BfeU32 => "ternary.BitfieldExtractU32",
                        VectorTernary::BfeI32 => "ternary.BitfieldExtractI32",
                        VectorTernary::BfiB32 => "ternary.BitfieldInsertB32",
                        VectorTernary::LshlAddU32 => "ternary.ShiftLeftAddU32",
                        VectorTernary::AddLshlU32 => "ternary.AddShiftLeftU32",
                        VectorTernary::Add3U32 => "ternary.Add3U32",
                        VectorTernary::LshlOrB32 => "ternary.ShiftLeftOrB32",
                        VectorTernary::AndOrB32 => "ternary.AndOrB32",
                        VectorTernary::Or3B32 => "ternary.Or3B32",
                        VectorTernary::AlignBitB32 => "ternary.AlignBitB32",
                        VectorTernary::AlignByteB32 => "ternary.AlignByteB32",
                        VectorTernary::Min3I32 => "ternary.Minimum3I32",
                        VectorTernary::Min3U32 => "ternary.Minimum3U32",
                        VectorTernary::Max3I32 => "ternary.Maximum3I32",
                        VectorTernary::Max3U32 => "ternary.Maximum3U32",
                        VectorTernary::Med3I32 => "ternary.Median3I32",
                        VectorTernary::Med3U32 => "ternary.Median3U32",
                    }
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Packed {
                op,
                first,
                second,
                select,
            } => {
                let suffix = packed_select_ir_suffix(select);
                (
                    format!(
                        "{dest} = packed.{} {first}, {second}{suffix}",
                        packed_ir_name(op)
                    ),
                    format!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedMad {
                op,
                first,
                second,
                third,
                select,
            } => {
                let suffix = packed_select_ir_suffix(select);
                (
                    format!(
                        "{dest} = packed.{} {first}, {second}, {third}{suffix}",
                        packed_ir_name(op)
                    ),
                    format!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedDot(kind, first, second, third) => (
                format!(
                    "{dest} = packed.{} {first}, {second}, {third}",
                    packed_ir_name(kind)
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::PackedF16 {
                op,
                first,
                second,
                low_neg,
                high_neg,
                select,
            } => {
                let suffix =
                    packed_neg_suffix(low_neg, high_neg) + &packed_select_ir_suffix(select);
                (
                    format!(
                        "{dest} = packed.{} {first}, {second}{suffix}",
                        packed_ir_name(op)
                    ),
                    format!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::PackedF16Fma {
                op,
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
            } => {
                let suffix =
                    packed_neg_suffix(low_neg, high_neg) + &packed_select_ir_suffix(select);
                (
                    format!(
                        "{dest} = packed.{} {first}, {second}, {third}{suffix}",
                        packed_ir_name(op)
                    ),
                    format!("uint {dest} = {};", operation.expression(&thread, "", "")),
                )
            }
            Op::ScalarBranch { target, taken } => {
                let _ = writeln!(
                    ir,
                    "{offset:04x}: branch.uniform 0x{target:04x} taken={taken}"
                );
                continue;
            }
            Op::RuntimeBranch { test, mask, target } => {
                let _ = writeln!(ir, "{offset:04x}: branch.{test} {mask} -> 0x{target:04x}");
                continue;
            }
            Op::RuntimeElse { target } => {
                let _ = writeln!(ir, "{offset:04x}: else -> 0x{target:04x}");
                continue;
            }
            Op::ScalarTest {
                relation,
                signed,
                left,
                right,
            } => (
                format!(
                    "{dest} = test.uniform {relation:?}.{} {left}, {right}",
                    if signed { "i32" } else { "u32" }
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::MergeRuntime {
                mask,
                active,
                inactive,
            } => (
                format!("{dest} = merge.runtime {mask}, {active}, {inactive}"),
                format!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::MergeLanes {
                mask,
                active,
                inactive,
            } => (
                format!("{dest} = merge.lanes mask=0x{mask:08x}, {active}, {inactive}"),
                format!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::JoinRuntime {
                test,
                mask,
                fallthrough,
                taken,
            } => (
                format!("{dest} = join.{test} {mask}, {fallthrough}, {taken}"),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::VccArithmetic {
                primitive,
                left,
                right,
                mask,
                flag,
            } => (
                format!(
                    "{dest} = vcc.{primitive:?}{suffix} {left}, {right}, {mask}",
                    suffix = if flag { ".flag" } else { "" }
                ),
                format!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "", "(index & 31u)")
                ),
            ),
            Op::CarryMask {
                flag,
                exec,
                exec_runtime,
            } => {
                let _ = writeln!(
                    ir,
                    "{offset:04x}: {dest} = wave.carry {flag} exec=0x{exec:08x}"
                );
                emit_lane_mask(
                    &mut msl,
                    &operations,
                    &uniform,
                    index,
                    exec,
                    exec_runtime,
                    vec![flag],
                    |name| name(flag),
                )?;
                continue;
            }
            Op::LaneMask {
                op,
                name,
                sdst,
                src0,
                src1,
                high,
                abs,
                neg,
                exec,
                exec_runtime,
            } => {
                let target = match sdst {
                    None => String::new(),
                    Some(VCC_LO) => " -> vcc_lo".to_string(),
                    Some(register) => format!(" -> s{register}"),
                };
                let (left, right) = if let Some((hi0, hi1)) = high {
                    (format!("{src0}:{hi0}"), format!("{src1}:{hi1}"))
                } else {
                    (src0.to_string(), src1.to_string())
                };
                let _ = writeln!(
                    ir,
                    "{offset:04x}: {dest} = wave.mask {name} {left}, {right}{target} exec=0x{exec:08x}"
                );
                let inputs = if matches!(
                    op.relation(),
                    xenora_decoder::CompareRelation::False | xenora_decoder::CompareRelation::True
                ) {
                    Vec::new()
                } else {
                    operation.operands()
                };
                emit_lane_mask(
                    &mut msl,
                    &operations,
                    &uniform,
                    index,
                    exec,
                    exec_runtime,
                    inputs,
                    |name| {
                        let (left, right) = if let Some((hi0, hi1)) = high {
                            let pair = |lo, hi| {
                                format!("((ulong({}) << 32u) | ulong({}))", name(hi), name(lo))
                            };
                            (pair(src0, hi0), pair(src1, hi1))
                        } else {
                            (name(src0), name(src1))
                        };
                        let modify = |value: String, bit: u8| {
                            let abs = abs & (1 << bit) != 0;
                            let neg = neg & (1 << bit) != 0;
                            match (neg, abs) {
                                (false, false) => value,
                                (true, false) => format!("({value} ^ 0x80000000u)"),
                                (false, true) => format!("({value} & 0x7fffffffu)"),
                                (true, true) => {
                                    format!("(({value} & 0x7fffffffu) ^ 0x80000000u)")
                                }
                            }
                        };
                        let (left, right) = (modify(left, 0), modify(right, 1));
                        format!("({}) ? 1u : 0u", compare_expression(op, &left, &right))
                    },
                )?;
                continue;
            }
            Op::FlatLoad { offset, component } => {
                let word = format!("w{dest}");
                (
                    format!("{dest} = flat.load.u32 input[({offset} >> 2) + {component}]"),
                    format!(
                        "uint {word} = (({offset}) >> 2) + {component}u;
    uint {dest} = {word} < grid ? input[{word}] : 0u;"
                    ),
                )
            }
            Op::FlatStore {
                offset,
                value,
                component,
            } => (
                format!("flat.store.u32 output[({offset} >> 2) + {component}], {value}"),
                format!(
                    "{{ uint flatw{dest} = (({offset}) >> 2) + {component}u; if (flatw{dest} < grid * 4u) {{ output[flatw{dest}] = {value}; }} }}"
                ),
            ),
            Op::ScratchLoad { kind, .. } => (
                format!("{dest} = scratch.load.{} private", kind.mnemonic()),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ScratchStore {
                offset,
                value,
                component,
                width_bytes,
                kind,
                imm,
            } => {
                let base = format!("(long({offset}) + long({imm}))");
                let mut stores = String::new();
                for byte in 0..kind.bytes() {
                    let shift = byte * 8;
                    let index = u32::from(component) * 4 + u32::from(byte);
                    stores.push_str(&format!(
                        " xenora_scratch[uint({base} + {index})] = uchar(({value} >> {shift}u) & 0xffu);"
                    ));
                }
                (
                    format!("scratch.store.{} private, {value}", kind.mnemonic()),
                    format!(
                        "if (long(0) <= {base} && {base} + {width_bytes} <= long(64)) {{{stores} }}"
                    ),
                )
            }
            Op::Store { value, width } => {
                let mnemonic = match width {
                    BufferStoreWidth::Byte => "store.u8",
                    BufferStoreWidth::Short => "store.u16",
                    BufferStoreWidth::Dword => "store.u32",
                    BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                        unreachable!("multiword stores lower to component operations")
                    }
                };
                let statement = if atomics {
                    let stored = match width {
                        BufferStoreWidth::Byte => format!(
                            "(atomic_load_explicit(&output[index], memory_order_relaxed) & 0xffffff00u) | ({value} & 0xffu)"
                        ),
                        BufferStoreWidth::Short => format!(
                            "(atomic_load_explicit(&output[index], memory_order_relaxed) & 0xffff0000u) | ({value} & 0xffffu)"
                        ),
                        BufferStoreWidth::Dword => value.to_string(),
                        BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                            unreachable!("multiword stores lower to component operations")
                        }
                    };
                    format!(
                        "atomic_store_explicit(&output[index], {stored}, memory_order_relaxed);"
                    )
                } else {
                    match width {
                        BufferStoreWidth::Byte => format!(
                            "output[index] = (output[index] & 0xffffff00u) | ({value} & 0xffu);"
                        ),
                        BufferStoreWidth::Short => format!(
                            "output[index] = (output[index] & 0xffff0000u) | ({value} & 0xffffu);"
                        ),
                        BufferStoreWidth::Dword => format!("output[index] = {value};"),
                        BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4 => {
                            unreachable!("multiword stores lower to component operations")
                        }
                    }
                };
                (format!("{mnemonic} output[index], {value}"), statement)
            }
            Op::LaneIndex => (
                format!("{dest} = lane.index"),
                format!("uint {dest} = index;"),
            ),
            Op::DsLaneAddress => (
                format!("{dest} = ds.lane_byte_address"),
                format!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "index", "")
                ),
            ),
            Op::BufferLoad { address, component } => (
                format!("{dest} = buffer.load.u32 input[{address} + {component}]"),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::BufferStore {
                address,
                value,
                component,
            } => {
                let word = format!("(ulong({address}) + {component}ul)");
                let store = if atomics {
                    format!(
                        "atomic_store_explicit(&output[{word}], {value}, memory_order_relaxed);"
                    )
                } else {
                    format!("output[{word}] = {value};")
                };
                (
                    format!("buffer.store.u32 output[{address} + {component}], {value}"),
                    format!("if ({word} < grid) {{ {store} }}"),
                )
            }
            Op::TypedBufferLoad {
                address, component, ..
            } => (
                format!("{dest} = tbuffer.load.u32 input[{address} + {component}]"),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::TypedBufferStore {
                address,
                value,
                component,
                components,
            } => {
                let base = format!("ulong({address})");
                let word = format!("({base} + {component}ul)");
                let store = if atomics {
                    format!(
                        "atomic_store_explicit(&output[{word}], {value}, memory_order_relaxed);"
                    )
                } else {
                    format!("output[{word}] = {value};")
                };
                (
                    format!("tbuffer.store.u32 output[{address} + {component}], {value}"),
                    format!("if ({base} + {components}ul <= ulong(grid)) {{ {store} }}"),
                )
            }
            Op::BufferAtomicAdd { address, value } => (
                format!("{dest} = buffer.atomic.add.u32 output[{address}], {value}"),
                format!(
                    "uint {dest} = 0u; if ({address} < grid) {{ {dest} = atomic_fetch_add_explicit(&output[{address}], {value}, memory_order_relaxed); }}"
                ),
            ),
            Op::BufferAtomicCmpSwap {
                address,
                source,
                compare,
            } => (
                format!(
                    "{dest} = buffer.atomic.cmpswap.u32 output[{address}], {source}, {compare}"
                ),
                format!(
                    "uint {dest} = 0u; if ({address} < grid) {{ uint expected = atomic_load_explicit(&output[{address}], memory_order_relaxed); while (expected == {compare}) {{ if (atomic_compare_exchange_weak_explicit(&output[{address}], &expected, {source}, memory_order_relaxed, memory_order_relaxed)) {{ break; }} }} {dest} = expected; }}"
                ),
            ),
            Op::DsWrite {
                address,
                value,
                offset,
                width,
            } => {
                let (ir, ds) = match width {
                    None => (
                        format!("ds.write.b32 {address}, {value} offset={offset}"),
                        ds_store(ds_index(address, u32::from(offset)), value.to_string()),
                    ),
                    Some(DataShareWriteWidth::Byte) => (
                        format!("ds.write.b8 {address}, {value} offset={offset}"),
                        emit_ds_narrow_store(address, value, offset, DataShareWriteWidth::Byte),
                    ),
                    Some(DataShareWriteWidth::Halfword) => (
                        format!("ds.write.b16 {address}, {value} offset={offset}"),
                        emit_ds_narrow_store(address, value, offset, DataShareWriteWidth::Halfword),
                    ),
                };
                (ir, ds)
            }
            Op::DsWrite2 {
                address,
                first,
                second,
                offset0,
                offset1,
                stride,
            } => (
                format!(
                    "ds.write2{}.b32 {address}, {first}, {second} offset0={offset0} offset1={offset1}",
                    if stride == DataSharePairStride::St64 {
                        "st64"
                    } else {
                        ""
                    }
                ),
                format!(
                    "{{ uint ds_a0 = {address} + {}u; uint ds_a1 = {address} + {}u; {}\n    if (ds_a0 != ds_a1) {{ {} }} }}",
                    stride.byte_offset(offset0),
                    stride.byte_offset(offset1),
                    ds_store(ds_index_expression("ds_a0"), first.to_string()),
                    ds_store(ds_index_expression("ds_a1"), second.to_string())
                ),
            ),
            Op::DsRead {
                address,
                offset,
                second,
                width,
            } => {
                if let Some(width) = width {
                    let label = match width {
                        DataShareReadWidth::U8 => "u8",
                        DataShareReadWidth::I8 => "i8",
                        DataShareReadWidth::U16 => "u16",
                        DataShareReadWidth::I16 => "i16",
                    };
                    (
                        format!("{dest} = ds.read.{label} {address} offset={offset}"),
                        emit_ds_narrow_load(dest, address, offset, width),
                    )
                } else {
                    (
                        format!(
                            "{dest} = ds.read{}.b32 {address} offset={offset}",
                            if second { "2.second" } else { "" }
                        ),
                        ds_load(dest.to_string(), ds_index(address, u32::from(offset))),
                    )
                }
            }
            Op::DsAtomic {
                kind,
                address,
                value,
                offset,
                returns,
            } => {
                let index = ds_index(address, u32::from(offset));
                let suffix = if returns { ".rtn" } else { "" };
                match kind {
                    DsAtomicKind::Add => {
                        let ir =
                            format!("ds.atomic_add{suffix}.u32 {address}, {value} offset={offset}");
                        let call = format!(
                            "atomic_fetch_add_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);"
                        );
                        let statement = if returns {
                            format!("uint {dest} = {call}")
                        } else {
                            call
                        };
                        (ir, statement)
                    }
                    DsAtomicKind::AddF32 => {
                        let out = returns.then(|| dest.to_string());
                        (
                            format!("ds.atomic_add{suffix}.f32 {address}, {value} offset={offset}"),
                            emit_ds_cas(
                                &index,
                                &value.to_string(),
                                "xenora_lds_f32_add(expected, operand)",
                                out.as_deref(),
                            ),
                        )
                    }
                    DsAtomicKind::Bitwise(bitwise) => {
                        let name = match bitwise {
                            DataShareBitwiseOp::And => "and",
                            DataShareBitwiseOp::Or => "or",
                            DataShareBitwiseOp::Xor => "xor",
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.b32 {address}, {value} offset={offset}"
                            ),
                            emit_ds_bitwise(bitwise, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::MinMax(op) => {
                        use DataShareMinMaxOp::{MaxI32, MaxU32, MinI32, MinU32};
                        let (name, ty) = match op {
                            MinI32 => ("min", "i32"),
                            MaxI32 => ("max", "i32"),
                            MinU32 => ("min", "u32"),
                            MaxU32 => ("max", "u32"),
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.{ty} {address}, {value} offset={offset}"
                            ),
                            emit_ds_minmax(op, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::Arithmetic(op) => {
                        let name = match op {
                            DataShareArithmeticOp::Sub => "sub",
                            DataShareArithmeticOp::Rsub => "rsub",
                            DataShareArithmeticOp::Inc => "inc",
                            DataShareArithmeticOp::Dec => "dec",
                        };
                        let out = returns.then(|| dest.to_string());
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.u32 {address}, {value} offset={offset}"
                            ),
                            emit_ds_arith(op, &index, &value.to_string(), out.as_deref()),
                        )
                    }
                    DsAtomicKind::Exchange(op, extra) => {
                        let name = match op {
                            DataShareExchangeOp::MaskedOr => "mskor",
                            DataShareExchangeOp::CompareStore => "cmpst",
                            DataShareExchangeOp::CompareStoreF32 => "cmpst.f32",
                            DataShareExchangeOp::Exchange => "wrxchg",
                        };
                        let out = returns.then(|| dest.to_string());
                        let data1 = extra.map(|value| value.to_string());
                        let operands = data1.as_deref().map_or_else(
                            || value.to_string(),
                            |second| format!("{value}, {second}"),
                        );
                        (
                            format!(
                                "ds.atomic_{name}{suffix}.b32 {address}, {operands} offset={offset}"
                            ),
                            emit_ds_exchange(
                                op,
                                &index,
                                &value.to_string(),
                                data1.as_deref(),
                                out.as_deref(),
                            ),
                        )
                    }
                }
            }
            Op::DsPermute {
                selection,
                data,
                previous,
                exec,
            } => {
                let (ir, selected, scatter) = match selection {
                    DsLaneSelection::Indexed {
                        address,
                        byte_offset,
                        scatter,
                    } => {
                        let name = if scatter { "ds.permute" } else { "ds.bpermute" };
                        (
                            format!(
                                "{dest} = {name}.b32 {address}, {data} offset={byte_offset} exec={exec:#x}"
                            ),
                            format!("(({address} + {byte_offset}u) >> 2u) & 31u"),
                            scatter,
                        )
                    }
                    DsLaneSelection::Swizzle(pattern) => (
                        format!(
                            "{dest} = ds.swizzle.b32 {data} pattern={pattern:#06x} exec={exec:#x}"
                        ),
                        swizzle_target_msl(pattern),
                        false,
                    ),
                };
                let previous = previous.map_or_else(|| "0u".to_owned(), |value| value.to_string());
                let mut body = format!(
                    "uint {dest} = {previous}; {{\n\
                     const bool enabled = (({exec}u >> xenora_permute_lane) & 1u) != 0u;\n\
                     const uint target = {selected};\n\
                     const uint slot = xenora_permute_local_base + target;\n\
                     const bool present = xenora_permute_grid_base + target < grid;\n\
                     xenora_permute_data[thread_index] = enabled ? {data} : 0u;\n"
                );
                if scatter {
                    body.push_str("atomic_store_explicit(&xenora_permute_owner[thread_index], 0u, memory_order_relaxed);\n");
                }
                body.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
                if scatter {
                    body.push_str("if (enabled && present) { atomic_fetch_max_explicit(&xenora_permute_owner[slot], xenora_permute_lane + 1u, memory_order_relaxed); }\nthreadgroup_barrier(mem_flags::mem_threadgroup);\nconst uint owner = atomic_load_explicit(&xenora_permute_owner[thread_index], memory_order_relaxed);\n");
                    let _ = writeln!(
                        body,
                        "if (enabled) {{ {dest} = owner == 0u ? 0u : xenora_permute_data[xenora_permute_local_base + owner - 1u]; }}"
                    );
                } else {
                    let _ = writeln!(
                        body,
                        "if (enabled) {{ {dest} = present ? xenora_permute_data[slot] : 0u; }}"
                    );
                }
                // Preserve the staged values until every lane has read them.
                if Some(index) != last_permute {
                    body.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
                }
                body.push('}');
                (ir, body)
            }
            Op::DsBarrier => (
                "barrier.threadgroup".to_string(),
                "threadgroup_barrier(mem_flags::mem_threadgroup);".to_string(),
            ),
            Op::ImageStoreBarrier => (
                "barrier.texture".to_string(),
                "threadgroup_barrier(mem_flags::mem_texture);".to_string(),
            ),
            Op::Reuse(source) => (
                format!("{dest} = reuse.u32 {source}"),
                format!("uint {dest} = {source};"),
            ),
            Op::ImageStore {
                x,
                y,
                mip,
                components,
                dmask,
                explicit_mip,
                exec,
                ..
            } => {
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                let finite = components
                    .iter()
                    .enumerate()
                    .filter(|(component, _)| dmask & (1u8 << component) != 0)
                    .map(|(_, component)| format!("!xenora_finite({component})"))
                    .collect::<Vec<_>>()
                    .join(" || ");
                let channel = |component: usize| {
                    if dmask & (1u8 << component) != 0 {
                        format!("xenora_store_unorm8({})", components[component])
                    } else {
                        "0.0f".to_string()
                    }
                };
                let red = channel(0);
                let green = channel(1);
                let blue = channel(2);
                let alpha = channel(3);
                let form = if explicit_mip {
                    "image_store_mip"
                } else {
                    "image_store"
                };
                (
                    format!("{form}.2d.rgba8 tex0, ({x}, {y}, {mip}) exec=0x{exec:08x}"),
                    format!(
                        "{{ uint bad = 0u; if (!((({mip}) < tex0.get_num_mip_levels()) && (({x}) < tex0.get_width({mip})) && (({y}) < tex0.get_height({mip})))) {{ bad |= {IMAGE_STORE_FAULT_BOUNDS}u; }} if ({finite}) {{ bad |= {IMAGE_STORE_FAULT_DATA}u; }} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} if (bad == 0u{active}) {{ tex0.write(float4({red}, {green}, {blue}, {alpha}), uint2({x}, {y}), {mip}); }} }}"
                    ),
                )
            }
            Op::ImageLoad {
                component,
                explicit_mip,
                ..
            } => (
                format!(
                    "{dest} = image_load{}.2d.f32 tex0[{channel}]",
                    if explicit_mip { "_mip" } else { "" },
                    channel = ["r", "g", "b", "a"][usize::from(component)],
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::ImageGetResInfo { component, .. } => (
                format!(
                    "{dest} = image_get_resinfo.2d.u32 tex0[{name}]",
                    name = ["width", "height", "depth", "mip_count"][usize::from(component)],
                ),
                format!("uint {dest} = {};", operation.expression(&thread, "", "")),
            ),
            Op::Gather4 {
                u,
                v,
                component,
                gather_index,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                (
                    format!(
                        "gather4.2d.f32 tex0, samp0, ({u}, {v})[{channel}][{gather_index}] exec=0x{exec:08x}"
                    ),
                    format!(
                        "{{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} }}
    uint {dest} = {};",
                        operation.expression(&thread, "", "")
                    ),
                )
            }
            Op::SampleD {
                dudx,
                dvdx,
                dudy,
                dvdy,
                u,
                v,
                component,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                (
                    format!(
                        "sample_d.2d.f32 tex0, samp0, ({dudx}, {dvdx}, {dudy}, {dvdy}, {u}, {v})[{channel}] exec=0x{exec:08x}"
                    ),
                    format!(
                        "uint sample_d_safe_mip_{dest} = 0u;\n    {{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }} if (!xenora_finite({dudx}) || !xenora_finite({dvdx}) || !xenora_finite({dudy}) || !xenora_finite({dvdy})) {{ bad |= {SAMPLE_FAULT_LOD}u; }}
    float sample_d_f0 = max(abs(as_type<float>({dudx})) * float(tex0.get_width(0u)), abs(as_type<float>({dvdx})) * float(tex0.get_height(0u)));
    float sample_d_f1 = max(abs(as_type<float>({dudy})) * float(tex0.get_width(0u)), abs(as_type<float>({dvdy})) * float(tex0.get_height(0u)));
    uint sample_d_mip = xenora_power2_mip(as_type<uint>(max(sample_d_f0, sample_d_f1)), tex0.get_num_mip_levels());
    if (sample_d_mip == 0xffffffffu) {{ bad |= {SAMPLE_FAULT_LOD}u; }}
    sample_d_safe_mip_{dest} = sample_d_mip == 0xffffffffu ? 0u : sample_d_mip;
    if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }}
    }}
    uint {dest} = {};",
                        operation
                            .expression(&thread, "", "")
                            .replace("sample_d_safe_mip", &format!("sample_d_safe_mip_{dest}"))
                    ),
                )
            }
            Op::Sample {
                u,
                v,
                lod,
                component,
                explicit_lod,
                biased,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (form, level, lod_check) = if explicit_lod {
                    (
                        if biased {
                            "sample_b.2d.f32"
                        } else {
                            "sample_l.2d.f32"
                        },
                        format!(", lod {lod}"),
                        format!(
                            " if (!xenora_whole_level({lod}, tex0.get_num_mip_levels())) {{ bad |= {SAMPLE_FAULT_LOD}u; }}"
                        ),
                    )
                } else {
                    ("sample_lz.2d.f32", String::new(), String::new())
                };
                let active = if exec == u32::MAX {
                    String::new()
                } else {
                    format!(" && ((0x{exec:08x}u >> (index & 31u)) & 1u) != 0u")
                };
                (
                    format!("{form} tex0, samp0, ({u}, {v}){level}[{channel}] exec=0x{exec:08x}"),
                    format!(
                        "{{ uint bad = 0u; if (!xenora_finite({u}) || !xenora_finite({v})) {{ bad |= {SAMPLE_FAULT_COORDINATES}u; }}{lod_check} if (bad != 0u{active}) {{ atomic_fetch_or_explicit(fault, bad, memory_order_relaxed); }} }}\n    uint {dest} = {};",
                        operation.expression(&thread, "", "")
                    ),
                )
            }
        };
        // Writing to a String is infallible.
        let _ = writeln!(ir, "{offset:04x}: {step}");
        let _ = writeln!(msl, "    {statement}");
    }
    msl.push_str("}\n");
    Ok(CompiledShader {
        disassembly,
        ir,
        msl,
        compute_output: Some(output_memory),
        used_sampler_slots: Vec::new(),
    })
}

/// Wave32 source lane selected by the immediate in AMD guide section 12.13.1.
fn swizzle_target_msl(pattern: u16) -> String {
    let lane = "xenora_permute_lane";
    match pattern {
        0..=0x7fff => {
            let and_mask = pattern & 31;
            let or_mask = (pattern >> 5) & 31;
            let xor_mask = (pattern >> 10) & 31;
            format!("((({lane} & {and_mask}u) | {or_mask}u) ^ {xor_mask}u)")
        }
        0x8000..=0xbfff => {
            let fields = pattern & 255;
            format!("(({lane} & 28u) | (({fields}u >> (2u * ({lane} & 3u))) & 3u))")
        }
        0xc000..=0xdfff => {
            let count = (pattern >> 5) & 31;
            let delta = if pattern & 0x400 == 0 {
                count
            } else {
                (32 - count) & 31
            };
            format!("(({lane} + {delta}u) & 31u)")
        }
        _ => {
            let mask = pattern & 31;
            let shift = mask.count_ones();
            format!("(((reverse_bits({lane}) >> 27u) >> {shift}u) | ({lane} & {mask}u))")
        }
    }
}

/// Threadgroup-memory dword index of an effective byte address in the wave's
/// bounded LDS partition. Verification has already proved alignment and bounds.
fn ds_index(address: Value, offset: u32) -> String {
    if offset == 0 {
        ds_index_expression(&format!("{address}"))
    } else {
        ds_index_expression(&format!("({address} + {offset}u)"))
    }
}

fn ds_index_expression(address: &str) -> String {
    format!("xenora_ds_wave_base + (({address}) >> 2u)")
}

/// Emit a Wave32 predicate mask without any cross-thread operation: the thread
/// recomputes the lane-dependent operands of each lane of its own RDNA wave
/// (dispatch indices `(index & ~31) + n`) from those lanes' input words.
/// Absent lanes of a final partial wave contribute 0.
#[allow(clippy::too_many_arguments)]
fn emit_lane_mask(
    msl: &mut String,
    operations: &[(usize, Op)],
    uniform: &[bool],
    index: usize,
    exec: u32,
    exec_runtime: Option<Value>,
    mut pending: Vec<Value>,
    predicate: impl FnOnce(&dyn Fn(Value) -> String) -> String,
) -> Result<(), CompileError> {
    let mut cone = vec![false; index];
    while let Some(value) = pending.pop() {
        if uniform[value.0] || cone[value.0] {
            continue;
        }
        let operation = operations[value.0].1;
        if matches!(
            operation,
            Op::BufferAtomicAdd { .. }
                | Op::BufferAtomicCmpSwap { .. }
                | Op::BufferStore { .. }
                | Op::FlatStore { .. }
                | Op::DsRead { .. }
                | Op::DsAtomic { .. }
                | Op::DsWrite { .. }
                | Op::DsWrite2 { .. }
                | Op::DsBarrier
                | Op::ImageStoreBarrier
        ) {
            return Err(CompileError::Verify {
                offset: operations[index].0,
                reason: "wave-mask recomputation cannot replay a mutable memory operation",
            });
        }
        cone[value.0] = true;
        pending.extend(operation.operands());
    }
    let name = |value: Value| {
        if cone[value.0] {
            format!("l{}", value.0)
        } else {
            value.to_string()
        }
    };
    let dest = Value(index);
    let _ = writeln!(msl, "    uint {dest} = 0u;");
    let _ = writeln!(
        msl,
        "    for (uint lane = 0u; lane < 32u; ++lane) {{\n        uint lane_index = (index & ~31u) + lane;\n        if (lane_index >= grid) {{ break; }}"
    );
    for (position, &(_, operation)) in operations[..index].iter().enumerate() {
        if cone[position] {
            let _ = writeln!(
                msl,
                "        uint l{position} = {};",
                operation.expression(&name, "lane_index", "lane")
            );
        }
    }
    let gate = match exec_runtime {
        Some(mask) => format!("({mask} >> lane)"),
        None => format!("(0x{exec:08x}u >> lane)"),
    };
    let _ = writeln!(
        msl,
        "        uint pass = {};\n        {dest} |= ({gate} & pass) << lane;\n    }}",
        predicate(&name)
    );
    Ok(())
}

fn decode_fixture(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, CompileError> {
    if bytes.is_empty() || bytes.len() > MAX_CODE_BYTES || !bytes.len().is_multiple_of(4) {
        return Err(CompileError::InvalidLength { bytes: bytes.len() });
    }
    // PHOENIX_NATIVE_BATCH_V9: strip only an unreachable, decoded NOP suffix
    // after the final ENDPGM. Never ignore arbitrary words or branch targets.
    let mut decoded = xenora_decoder::decode(architecture, bytes).map_err(CompileError::Decode)?;
    if let Some(last) = decoded.iter().rposition(|d| !matches!(d.instruction,
        Instruction::ScalarNop { .. } | Instruction::VectorNop)) {
        if matches!(decoded[last].instruction, Instruction::EndProgram) && last + 1 < decoded.len() {
            let tail = decoded[last+1].offset;
            if !decoded[..=last].iter().any(|d| d.branch_target().is_some_and(|t| t >= tail)) {
                decoded.truncate(last+1);
            }
        }
    }
    Ok(decoded)
}

#[derive(Clone, Copy)]
enum ScalarValue {
    Uninitialized,
    Known(u32),
    RuntimeMask(Value),
    /// A wave-uniform value known only at run time.
    Runtime(Value),
    /// The destination of a scalar load without a completed wait.
    Pending(Value),
}

/// SCC during translation.
#[derive(Clone, Copy)]
enum Scc {
    Uninitialized,
    Known(bool),
    /// A wave-uniform 0 or 1 known only at run time.
    Runtime(Value),
}

impl Scc {
    fn known(self, uninitialized: &'static str) -> Result<bool, &'static str> {
        match self {
            Self::Known(value) => Ok(value),
            Self::Runtime(_) => Err("instruction reads a run-time SCC"),
            Self::Uninitialized => Err(uninitialized),
        }
    }
}

/// The code a run-time branch may skip, and its `else` part if there is one.
struct Region {
    /// End of the part being translated, where the paths join after the last.
    end: usize,
    test: &'static str,
    mask: Value,
    /// The VGPRs at the branch.
    before: [Option<Value>; 256],
    /// The VGPRs after the fall-through part, while translating an `else`.
    fallthrough: Option<[Option<Value>; 256]>,
}

fn scalar_load_pending(scalars: &[ScalarValue]) -> bool {
    scalars
        .iter()
        .any(|value| matches!(value, ScalarValue::Pending(_)))
}

/// Bit set in the `[[buffer(2)]]` fault word when an active lane's explicit LOD
/// is not a whole mip level of the bound texture (the reference's `InvalidLod`).
pub const SAMPLE_FAULT_LOD: u32 = 1;
/// Bit set in the fault word when an active lane's coordinate is NaN or
/// infinite (the reference's `NonFiniteCoordinates`).
pub const SAMPLE_FAULT_COORDINATES: u32 = 2;

/// MSL helpers for guide-exact binary32 MED3 selection. All comparisons are
/// integer tests on the raw bits, so they do not depend on Metal floating-point
/// modes or NaN behavior. The zero-canonical key also makes +0 equal -0 in the
/// guide's MAX3 source-position tests.
const MED3_F32_HELPERS: &str = "static inline bool xenora_f32_nan(uint x) {
    return (x & 0x7fffffffu) > 0x7f800000u;
}
static inline uint xenora_f32_key(uint x) {
    if ((x << 1u) == 0u) { return 0x80000000u; }
    return (x & 0x80000000u) != 0u ? ~x : (x | 0x80000000u);
}
static inline uint xenora_f32_min(uint a, uint b) {
    if (xenora_f32_nan(a)) { return b; }
    if (xenora_f32_nan(b)) { return a; }
    if (((a | b) & 0x7fffffffu) == 0u) { return a | b; }
    return xenora_f32_key(a) < xenora_f32_key(b) ? a : b;
}
static inline uint xenora_f32_max(uint a, uint b) {
    if (xenora_f32_nan(a)) { return b; }
    if (xenora_f32_nan(b)) { return a; }
    if (((a | b) & 0x7fffffffu) == 0u) { return a & b; }
    return xenora_f32_key(a) >= xenora_f32_key(b) ? a : b;
}
static inline uint xenora_med3_f32(uint a, uint b, uint c) {
    uint lo = xenora_f32_min(xenora_f32_min(a, b), c);
    uint hi = xenora_f32_max(xenora_f32_max(a, b), c);
    if (xenora_f32_nan(a) || xenora_f32_nan(b) || xenora_f32_nan(c)) { return lo; }
    if (xenora_f32_key(hi) == xenora_f32_key(a)) { return xenora_f32_max(b, c); }
    if (xenora_f32_key(hi) == xenora_f32_key(b)) { return xenora_f32_max(a, c); }
    return xenora_f32_max(a, b);
}
";

/// MSL conversion for Xenora's bounded RGBA8 typed-store contract. The input
/// is clamped, scaled and rounded to nearest-even; the result is nudged into
/// the `[q, q+0.5)` interval so Metal's texture-write conversion produces the
/// same byte whether its native final conversion rounds toward zero or nearest.
const IMAGE_STORE_HELPERS: &str = "static inline float xenora_store_unorm8(uint bits) {\n    float value = clamp(as_type<float>(bits), 0.0f, 1.0f) * 255.0f;\n    float byte = rint(value);\n    return byte >= 255.0f ? 1.0f : (byte + 0.25f) * (1.0f / 255.0f);\n}\n";
const IMAGE_STORE_FAULT_BOUNDS: u32 = 1;
const IMAGE_STORE_FAULT_DATA: u32 = 2;

/// MSL helpers for the sample domain check. Both compare raw bits, so the
/// check does not depend on the compiler's floating-point mode. A whole level
/// is -0.0 or the exact binary32 value of a level below `levels`, the domain
/// `xenora_ref::texture_sampling::lod_to_mip` accepts.
const SAMPLE_DOMAIN_HELPERS: &str = "static inline bool xenora_finite(uint bits) {\n    return (bits & 0x7f800000u) != 0x7f800000u;\n}\nstatic inline bool xenora_whole_level(uint bits, uint levels) {\n    if (bits == 0x80000000u) { return true; }\n    for (uint level = 0u; level < levels; ++level) {\n        if (bits == as_type<uint>(float(level))) { return true; }\n    }\n    return false;\n}\nstatic inline uint xenora_power2_mip(uint bits, uint levels) {\n    if ((bits & 0x80000000u) != 0u) { return 0xffffffffu; }\n    if ((bits & 0x7f800000u) == 0x7f800000u) { return 0xffffffffu; }\n    if ((bits & 0x7fffffffu) == 0u) { return 0xffffffffu; }\n    if ((bits & 0x007fffffu) != 0u) { return 0xffffffffu; }\n    int exponent = int((bits >> 23u) & 0xffu) - 127;\n    if (exponent < 0) { return 0u; }\n    if (uint(exponent) >= levels) { return 0xffffffffu; }\n    return uint(exponent);\n}\n";

/// MSL helpers for the integer CLAMP saturation of the packed forms (guide
/// 6.5, printed page 48): signed and unsigned 16-bit saturation of an exact
/// integer result.
pub(crate) const PACKED_SAT_HELPERS: &str = "static inline uint xenora_sat_i16(int v) {
    int clamped = v < -32768 ? -32768 : (v > 32767 ? 32767 : v);
    return uint(as_type<ushort>(short(clamped)));
}
static inline uint xenora_sat_u16(ulong v) {
    return v > ulong(65535) ? 65535u : uint(v);
}
static inline uint xenora_sat_u16_signed(long v) {
    if (v < 0) { return 0u; }
    return v > 65535 ? 65535u : uint(v);
}
";

/// MSL helpers for the integer dot products (guide 12.10, printed pages
/// 164-165). Every lane is extracted with masks and sign-extended by an
/// unsigned multiply by an all-ones mask, then the products and the 32-bit
/// accumulator are added with wrapping `uint` arithmetic. No floating-point
/// operation is involved, so Metal math modes cannot change the result.
pub(crate) const DOT_HELPERS: &str = "static inline uint xenora_sext16(uint v) {
    return (v & 0xffffu) | (0xffff0000u * ((v >> 15u) & 1u));
}
static inline uint xenora_sext8(uint v) {
    return (v & 0xffu) | (0xffffff00u * ((v >> 7u) & 1u));
}
static inline uint xenora_sext4(uint v) {
    return (v & 0xfu) | (0xfffffff0u * ((v >> 3u) & 1u));
}
static inline uint xenora_dot2_i16(uint a, uint b, uint c) {
    return xenora_sext16(a) * xenora_sext16(b)
        + xenora_sext16(a >> 16u) * xenora_sext16(b >> 16u) + c;
}
static inline uint xenora_dot2_u16(uint a, uint b, uint c) {
    return (a & 0xffffu) * (b & 0xffffu) + (a >> 16u) * (b >> 16u) + c;
}
static inline uint xenora_dot4_i8(uint a, uint b, uint c) {
    return xenora_sext8(a) * xenora_sext8(b)
        + xenora_sext8(a >> 8u) * xenora_sext8(b >> 8u)
        + xenora_sext8(a >> 16u) * xenora_sext8(b >> 16u)
        + xenora_sext8(a >> 24u) * xenora_sext8(b >> 24u) + c;
}
static inline uint xenora_dot4_u8(uint a, uint b, uint c) {
    return (a & 0xffu) * (b & 0xffu)
        + ((a >> 8u) & 0xffu) * ((b >> 8u) & 0xffu)
        + ((a >> 16u) & 0xffu) * ((b >> 16u) & 0xffu)
        + ((a >> 24u) & 0xffu) * ((b >> 24u) & 0xffu) + c;
}
static inline uint xenora_dot8_i4(uint a, uint b, uint c) {
    return xenora_sext4(a) * xenora_sext4(b)
        + xenora_sext4(a >> 4u) * xenora_sext4(b >> 4u)
        + xenora_sext4(a >> 8u) * xenora_sext4(b >> 8u)
        + xenora_sext4(a >> 12u) * xenora_sext4(b >> 12u)
        + xenora_sext4(a >> 16u) * xenora_sext4(b >> 16u)
        + xenora_sext4(a >> 20u) * xenora_sext4(b >> 20u)
        + xenora_sext4(a >> 24u) * xenora_sext4(b >> 24u)
        + xenora_sext4(a >> 28u) * xenora_sext4(b >> 28u) + c;
}
static inline uint xenora_dot8_u4(uint a, uint b, uint c) {
    return (a & 0xfu) * (b & 0xfu)
        + ((a >> 4u) & 0xfu) * ((b >> 4u) & 0xfu)
        + ((a >> 8u) & 0xfu) * ((b >> 8u) & 0xfu)
        + ((a >> 12u) & 0xfu) * ((b >> 12u) & 0xfu)
        + ((a >> 16u) & 0xfu) * ((b >> 16u) & 0xfu)
        + ((a >> 20u) & 0xfu) * ((b >> 20u) & 0xfu)
        + ((a >> 24u) & 0xfu) * ((b >> 24u) & 0xfu)
        + ((a >> 28u) & 0xfu) * ((b >> 28u) & 0xfu) + c;
}
";

/// MSL helpers for the binary16 rounding-to-integral forms (guide 12.8,
/// printed page 148): the printed trunc/floor/ceil/round-to-nearest-even
/// pseudocode evaluated exactly on the binary16 fields.
const F16_ROUNDING_HELPERS: &str =
    "static inline uint xenora_f16_from_integer(uint sign, uint magnitude) {
    if (magnitude == 0u) { return sign; }
    uint top = 31u - clz(magnitude);
    uint fraction = top <= 10u ? ((magnitude << (10u - top)) & 0x3ffu) : 0u;
    return sign | ((top + 15u) << 10u) | fraction;
}
static inline uint xenora_f16_integral(uint h, uint mode) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return f != 0u ? 0x7e00u : bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        if (mode == 0u) { return sign; }
        if (mode == 1u) { return sign != 0u ? 0xbc00u : 0x0000u; }
        if (mode == 2u) { return sign != 0u ? 0x8000u : 0x3c00u; }
        return sign;
    }
    int eu = int(e) - 15;
    if (eu >= 11) { return bits; }
    uint drop = uint(10 - eu);
    uint mag = f | 0x400u;
    uint whole = mag >> drop;
    uint frac = mag & ((1u << drop) - 1u);
    if (frac == 0u) { return bits; }
    uint negative = sign != 0u;
    uint magnitude;
    if (mode == 0u) {
        magnitude = whole;
    } else if (mode == 1u) {
        magnitude = negative ? whole + 1u : whole;
    } else if (mode == 2u) {
        magnitude = negative ? whole : whole + 1u;
    } else {
        uint mid = 1u << (drop - 1u);
        magnitude = whole + ((frac > mid || (frac == mid && (whole & 1u) == 1u)) ? 1u : 0u);
    }
    uint result_sign = negative ? 0x8000u : 0u;
    return xenora_f16_from_integer(result_sign, magnitude);
}
";

/// MSL helper for the packed binary32-to-binary16 conversion with
/// round-toward-zero (guide 12.7, printed page 135).
const PKRTZ_HELPERS: &str = "static inline uint xenora_f32_to_f16_rtz(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) {
        if (f != 0u) { return 0x7e00u; }
        return (sign << 15u) | 0x7c00u;
    }
    if (e == 0u) { return sign << 15u; }
    int eu = int(e) - 127;
    if (eu > 15) { return (sign << 15u) | 0x7c00u; }
    uint sig = f | 0x800000u;
    if (eu >= -14) {
        uint e16 = uint(eu + 15);
        uint mant = (sig >> 13u) & 0x3ffu;
        return (sign << 15u) | (e16 << 10u) | mant;
    }
    int shift = -eu - 1;
    uint value = shift >= 32 ? 0u : (sig >> uint(shift));
    return (sign << 15u) | (value & 0xffffu);
}
static inline uint xenora_pkrtz_f16(uint first, uint second) {
    return xenora_f32_to_f16_rtz(first) | (xenora_f32_to_f16_rtz(second) << 16u);
}
";

/// MSL helpers for the binary16 fractional part and free-exponent forms (guide
/// 12.8, printed pages 148-149): the exact residual rounded once through the
/// shared binary16 round kernel, the normalized binary significant and the
/// two's-complement free exponent.
const F16_FRACT_HELPERS: &str = "static inline uint xenora_f16_fract(uint h) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return 0x7e00u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        if (sign == 0u) { return bits; }
        return xenora_f16_round(0u, ulong((1u << 24u) - f), -24);
    }
    int eu = int(e) - 15;
    if (eu >= 11) { return 0u; }
    uint drop = uint(10 - eu);
    uint mag = f | 0x400u;
    uint rem = mag & ((1u << drop) - 1u);
    if (rem == 0u) { return 0u; }
    if (sign == 0u) { return xenora_f16_round(0u, ulong(rem), eu - 10); }
    return xenora_f16_round(0u, ulong((1u << drop) - rem), eu - 10);
}
static inline uint xenora_f16_frexp_mant(uint h) {
    uint bits = h & 0xffffu;
    uint sign = bits & 0x8000u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        uint sig = f;
        while ((sig & 0x400u) == 0u) { sig <<= 1u; }
        return sign | (14u << 10u) | (sig & 0x3ffu);
    }
    return sign | (14u << 10u) | f;
}
static inline uint xenora_f16_frexp_exp(uint h) {
    uint bits = h & 0xffffu;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 31u) { return 0u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        int shift = 0;
        while ((f & 0x400u) == 0u) { f <<= 1u; shift += 1; }
        int exponent = -13 - shift;
        return uint(exponent) & 0xffffu;
    }
    int exponent = int(e) - 14;
    return uint(exponent) & 0xffffu;
}
";

/// MSL helpers for the binary32 fractional part and free-exponent forms (guide
/// 12.8, printed page 148): the exact residual rounded once through an
/// integer-only binary32 round-to-nearest-even kernel, the normalized binary
/// significant and the two's-complement free exponent.
const F32_FRACT_HELPERS: &str =
    "static inline uint xenora_f32_from_parts(uint sign, ulong mag, int exp) {
    if (mag == 0ul) { return sign; }
    int h = 63 - clz(mag);
    int e = exp + h;
    if (e > 127) { return sign | 0x7f800000u; }
    if (e >= -126) {
        int drop = h - 23;
        ulong mant;
        if (drop > 0) {
            uint d = uint(drop);
            mant = mag >> d;
            ulong rem = mag & ((1ul << d) - 1ul);
            ulong mid = 1ul << (d - 1u);
            if (rem > mid || (rem == mid && (mant & 1ul) == 1ul)) { mant += 1ul; }
        } else {
            mant = mag << uint(-drop);
        }
        if (mant == (1ul << 24)) { mant >>= 1; e += 1; }
        if (e > 127) { return sign | 0x7f800000u; }
        return sign | (uint(e + 127) << 23) | (uint(mant) & 0x7fffffu);
    }
    int shift = exp + 149;
    if (shift < 0 || shift >= 64) { return sign; }
    ulong value = mag >> uint(shift);
    if (shift > 0) {
        ulong rem = mag & ((1ul << uint(shift)) - 1ul);
        ulong mid = 1ul << uint(shift - 1);
        if (rem > mid || (rem == mid && (value & 1ul) == 1ul)) { value += 1ul; }
    }
    return sign | uint(value);
}
static inline uint xenora_f32_fract(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return 0x7fc00000u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        if (sign == 0u) { return bits; }
        return 0x3f800000u;
    }
    int eu = int(e) - 127;
    if (eu >= 23) { return 0u; }
    ulong mag = ulong(f | 0x800000u);
    if (sign == 0u) {
        if (eu < 0) { return bits; }
        uint drop = uint(23 - eu);
        ulong rem = mag & ((1ul << drop) - 1ul);
        if (rem == 0ul) { return 0u; }
        return xenora_f32_from_parts(0u, rem, eu - 23);
    }
    if (eu <= -26) { return 0x3f800000u; }
    uint drop = uint(23 - eu);
    ulong rem = mag & ((1ul << drop) - 1ul);
    if (rem == 0ul) { return 0u; }
    ulong residual = (1ul << drop) - rem;
    return xenora_f32_from_parts(0u, residual, eu - 23);
}
static inline uint xenora_f32_frexp_mant(uint bits) {
    uint sign = bits & 0x80000000u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return bits; }
    if (e == 0u) {
        if (f == 0u) { return bits; }
        uint sig = f;
        while ((sig & 0x800000u) == 0u) { sig <<= 1u; }
        return sign | (126u << 23u) | (sig & 0x7fffffu);
    }
    return sign | (126u << 23u) | f;
}
static inline uint xenora_f32_frexp_exp(uint bits) {
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) { return 0u; }
    if (e == 0u) {
        if (f == 0u) { return 0u; }
        int shift = 0;
        while ((f & 0x800000u) == 0u) { f <<= 1u; shift += 1; }
        return uint(-125 - shift);
    }
    return uint(int(e) - 126);
}
";

/// MSL helpers for the binary32-to-integer and 4-bit offset conversions
/// (guide 12.8, printed pages 138-139): truncation toward zero, saturation of
/// out-of-range values and infinity, NaN to zero, and the exact 4-bit table.
const FLOAT_INT_HELPERS: &str = "static inline uint xenora_f32_to_i32(uint bits) {
    uint sign = bits >> 31u;
    uint raw_exp = (bits >> 23u) & 0xffu;
    uint fraction = bits & 0x7fffffu;
    if (raw_exp == 255u) {
        if (fraction != 0u) { return 0u; }
        return sign != 0u ? 0x80000000u : 0x7fffffffu;
    }
    if (raw_exp == 0u) { return 0u; }
    int exponent = int(raw_exp) - 127;
    if (exponent < 0) { return 0u; }
    // Every value with this weight is at or beyond the signed limit.
    if (exponent >= 31) { return sign != 0u ? 0x80000000u : 0x7fffffffu; }
    ulong magnitude = ulong(fraction | 0x800000u);
    ulong value = exponent >= 23
        ? magnitude << uint(exponent - 23)
        : magnitude >> uint(23 - exponent);
    if (sign != 0u) {
        if (value >= 0x80000000ul) { return 0x80000000u; }
        return uint(0x100000000ul - value);
    }
    if (value > 0x7ffffffful) { return 0x7fffffffu; }
    return uint(value);
}
static inline uint xenora_f32_to_u32(uint bits) {
    uint sign = bits >> 31u;
    uint raw_exp = (bits >> 23u) & 0xffu;
    uint fraction = bits & 0x7fffffu;
    if (raw_exp == 255u) {
        if (fraction != 0u) { return 0u; }
        return sign != 0u ? 0u : 0xffffffffu;
    }
    if (raw_exp == 0u || sign != 0u) { return 0u; }
    int exponent = int(raw_exp) - 127;
    if (exponent < 0) { return 0u; }
    if (exponent >= 32) { return 0xffffffffu; }
    ulong magnitude = ulong(fraction | 0x800000u);
    ulong value = exponent >= 23
        ? magnitude << uint(exponent - 23)
        : magnitude >> uint(23 - exponent);
    return value > 0xfffffffful ? 0xffffffffu : uint(value);
}
static inline uint xenora_i4_to_f32(uint v) {
    uint nibble = v & 0xfu;
    if (nibble == 0u) { return 0u; }
    uint sign = (nibble & 0x8u) << 28u;
    uint magnitude = (nibble & 0x8u) != 0u ? (0x10u - nibble) : nibble;
    uint top = 31u - clz(magnitude);
    uint exponent = uint(123 + int(top));
    uint fraction = (magnitude << (23u - top)) & 0x7fffffu;
    return sign | (exponent << 23u) | fraction;
}
";

/// MSL helpers for the packed binary16 forms (guide 12.10, printed page 164).
///
/// Every operation is implemented with integer code on the binary16 bits: the
/// significand and exponent are unpacked, the exact result is formed in 64-bit
/// integers, and one round-to-nearest-even step produces the binary16 bits. The
/// pinned modes are the guide's half-precision round-to-nearest-even and
/// allow-denormals settings (guide 6.4, printed page 47), so no Metal
/// floating-point operation or math mode can change the result. NaN operands
/// and NaN results are outside the verified domain (the CPU references refuse
/// them); the kernels still return a canonical quiet NaN for them.
/// MSL classification and round-to-nearest-even helpers for binary16 values: sign, magnitude, exponent, NaN/infinity/zero tests and the shared rounding kernel.
const F16_CLASSIFY_HELPERS: &str = "static inline bool xenora_f16_nan(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) != 0u;
}
static inline bool xenora_f16_inf(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) == 0u;
}
static inline bool xenora_f16_zero(uint h) {
    return (h & 0x7fffu) == 0u;
}
static inline uint xenora_f16_sign(uint h) {
    return h & 0x8000u;
}
static inline ulong xenora_f16_mag(uint h) {
    uint e = (h >> 10u) & 0x1fu;
    uint f = h & 0x3ffu;
    return e == 0u ? ulong(f) : ulong(1024u + f);
}
static inline int xenora_f16_expval(uint h) {
    uint e = (h >> 10u) & 0x1fu;
    return e == 0u ? -24 : int(e) - 25;
}
static inline uint xenora_f16_msb(ulong v) {
    ulong hi = v >> 32;
    if (hi != ulong(0)) { return 32u + 31u - clz(uint(hi)); }
    return 31u - clz(uint(v));
}
static inline uint xenora_f16_round(uint sign, ulong mag, int exp) {
    uint s = sign != 0u ? 0x8000u : 0u;
    if (mag == ulong(0)) { return s; }
    uint h = xenora_f16_msb(mag);
    int e = exp + int(h);
    if (e > 15) { return s | 0x7c00u; }
    if (e >= -14) {
        int drop = int(h) - 10;
        ulong mant;
        if (drop > 0) {
            uint d = uint(drop);
            mant = mag >> d;
            ulong rem = mag & ((ulong(1) << d) - ulong(1));
            ulong mid = ulong(1) << (d - 1u);
            if (rem > mid || (rem == mid && (mant & ulong(1)) == ulong(1))) { mant += ulong(1); }
        } else {
            mant = mag << uint(-drop);
        }
        if (mant == ulong(0x800)) { mant = ulong(0x400); e += 1; }
        if (e > 15) { return s | 0x7c00u; }
        return s | (uint(e + 15) << 10u) | uint(mant & ulong(0x3ff));
    }
    int shift = exp + 24;
    ulong value = ulong(0);
    if (shift >= 0) {
        value = mag << uint(shift);
    } else {
        uint d = uint(-shift);
        if (d < 64u) {
            ulong v = mag >> d;
            ulong rem = mag & ((ulong(1) << d) - ulong(1));
            ulong mid = ulong(1) << (d - 1u);
            if (rem > mid || (rem == mid && (v & ulong(1)) == ulong(1))) { v += ulong(1); }
            value = v;
        }
    }
    if (value > ulong(1023)) { return s | 0x0400u; }
    return s | uint(value);
}";

/// MSL exact binary16 arithmetic helpers (add, multiply, fused multiply-add, ordered compare, minimum and maximum) built on the classification/rounding block.
const F16_LDEXP_HELPERS: &str =
    "static inline uint xenora_f16_ldexp(uint bits, uint exponent_bits) {
    uint sign = bits & 0x8000u;
    uint raw = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    if (raw == 31u) { return bits; }
    if (raw == 0u && fraction == 0u) { return sign; }
    uint mag = raw == 0u ? fraction : 1024u + fraction;
    int exp = (raw == 0u ? -24 : int(raw) - 25)
        + ((exponent_bits & 0x8000u) != 0u ? int(exponent_bits | 0xffff0000u)
                                          : int(exponent_bits));
    if (exp > 5) { return sign | 0x7c00u; }
    while (mag < 1024u && exp > -24) { mag <<= 1u; exp -= 1; }
    if (mag >= 1024u && exp >= -24) {
        return sign | (uint(exp + 25) << 10u) | (mag - 1024u);
    }
    int shift = -(exp + 24);
    uint q = 0u;
    if (shift == 0) {
        q = mag;
    } else if (shift < 32) {
        q = mag >> uint(shift);
        uint mask = (1u << uint(shift)) - 1u;
        uint remainder = mag & mask;
        uint halfway = 1u << uint(shift - 1);
        if (remainder > halfway || (remainder == halfway && (q & 1u) != 0u)) {
            q += 1u;
        }
    }
    if (q >= 1024u) { return sign | 0x0400u; }
    return sign | q;
}
";

/// MSL helpers for the packed binary16 forms: per-half negate and selection, the [0.0, 1.0] clamp and the two- and three-source packed templates.
const F16_ARITHMETIC_HELPERS: &str = "static inline uint xenora_f16_add(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_inf(a) && xenora_f16_inf(b) && xenora_f16_sign(a) != xenora_f16_sign(b)) { return 0x7e00u; }
        return xenora_f16_inf(a) ? a : b;
    }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) {
        return (xenora_f16_sign(a) != 0u && xenora_f16_sign(b) != 0u) ? 0x8000u : 0u;
    }
    if (xenora_f16_zero(a)) { return b; }
    if (xenora_f16_zero(b)) { return a; }
    int ea = xenora_f16_expval(a);
    int eb = xenora_f16_expval(b);
    int e = ea < eb ? ea : eb;
    ulong ma = xenora_f16_mag(a) << uint(ea - e);
    ulong mb = xenora_f16_mag(b) << uint(eb - e);
    bool sa = xenora_f16_sign(a) != 0u;
    bool sb = xenora_f16_sign(b) != 0u;
    if (sa == sb) { return xenora_f16_round(sa ? 1u : 0u, ma + mb, e); }
    if (ma == mb) { return 0u; }
    if (ma > mb) { return xenora_f16_round(sa ? 1u : 0u, ma - mb, e); }
    return xenora_f16_round(sb ? 1u : 0u, mb - ma, e);
}
static inline uint xenora_f16_mul(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    bool sign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return 0x7e00u; }
        return sign ? 0xfc00u : 0x7c00u;
    }
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return sign ? 0x8000u : 0u; }
    return xenora_f16_round(sign ? 1u : 0u, xenora_f16_mag(a) * xenora_f16_mag(b),
                            xenora_f16_expval(a) + xenora_f16_expval(b));
}
static inline uint xenora_f16_fma(uint a, uint b, uint c) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b) || xenora_f16_nan(c)) { return 0x7e00u; }
    bool psign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return 0x7e00u; }
        if (xenora_f16_inf(c) && (xenora_f16_sign(c) != 0u) != psign) { return 0x7e00u; }
        return psign ? 0xfc00u : 0x7c00u;
    }
    if (xenora_f16_inf(c)) { return c; }
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) {
        return xenora_f16_add(psign ? 0x8000u : 0u, c);
    }
    ulong pm = xenora_f16_mag(a) * xenora_f16_mag(b);
    int pe = xenora_f16_expval(a) + xenora_f16_expval(b);
    if (xenora_f16_zero(c)) { return xenora_f16_round(psign ? 1u : 0u, pm, pe); }
    int ce = xenora_f16_expval(c);
    int e = pe < ce ? pe : ce;
    ulong pv = pm << uint(pe - e);
    ulong cv = xenora_f16_mag(c) << uint(ce - e);
    bool csign = xenora_f16_sign(c) != 0u;
    if (psign == csign) { return xenora_f16_round(psign ? 1u : 0u, pv + cv, e); }
    if (pv == cv) { return 0u; }
    if (pv > cv) { return xenora_f16_round(psign ? 1u : 0u, pv - cv, e); }
    return xenora_f16_round(csign ? 1u : 0u, cv - pv, e);
}
static inline bool xenora_f16_mag_less(uint a, uint b) {
    if (xenora_f16_inf(a)) { return false; }
    if (xenora_f16_inf(b)) { return true; }
    ulong ma = xenora_f16_mag(a);
    ulong mb = xenora_f16_mag(b);
    if (ma == ulong(0) || mb == ulong(0)) { return ma < mb; }
    int ea = xenora_f16_expval(a);
    int eb = xenora_f16_expval(b);
    if (ea == eb) { return ma < mb; }
    if (ea > eb) { return (ma << uint(ea - eb)) < mb; }
    return ma < (mb << uint(eb - ea));
}
static inline bool xenora_f16_less(uint a, uint b) {
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return false; }
    bool sa = xenora_f16_sign(a) != 0u;
    bool sb = xenora_f16_sign(b) != 0u;
    if (sa != sb) { return sa; }
    if (sa) { return xenora_f16_mag_less(b, a); }
    return xenora_f16_mag_less(a, b);
}
static inline uint xenora_f16_min(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a | b; }
    return xenora_f16_less(a, b) ? a : b;
}
static inline uint xenora_f16_max(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a & b; }
    return xenora_f16_less(a, b) ? b : a;
}";

const F16_MED3_HELPERS: &str = "static inline uint xenora_f16_med3(uint a, uint b, uint c) {
    uint high = xenora_f16_max(xenora_f16_max(a, b), c);
    if (high == a) { return xenora_f16_max(b, c); }
    if (high == b) { return xenora_f16_max(a, c); }
    return xenora_f16_max(a, b);
}
";

const F16_PACKED_HELPERS: &str = "static inline uint xenora_f16_neg(uint v, uint neg) {
    return neg != 0u ? (v ^ 0x8000u) : v;
}
static inline uint xenora_f16_pick(uint v, uint high) {
    return high != 0u ? (v >> 16u) : (v & 0xffffu);
}
static inline uint xenora_f16_clamp01(uint v) {
    uint raised = xenora_f16_max(0x0000u, v);
    return xenora_f16_min(0x3c00u, raised);
}
static inline uint xenora_pk_f16_add(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_add(al, bl);
    uint high = xenora_f16_add(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_mul(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_mul(al, bl);
    uint high = xenora_f16_mul(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_min(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_min(al, bl);
    uint high = xenora_f16_min(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_max(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_max(al, bl);
    uint high = xenora_f16_max(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}
static inline uint xenora_pk_f16_fma(uint a, uint b, uint c, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint cl = xenora_f16_neg(xenora_f16_pick(c, (sel_lo >> 2u) & 1u), (lo >> 2u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint ch = xenora_f16_neg(xenora_f16_pick(c, (sel_hi >> 2u) & 1u), (hi >> 2u) & 1u);
    uint low = xenora_f16_fma(al, bl, cl);
    uint high = xenora_f16_fma(ah, bh, ch);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
}";

/// MSL integer-only binary16/binary32 and binary16/integer conversion helpers (guide 12.8).
const F16_CONVERSION_HELPERS: &str = "static inline uint xenora_f16_to_f32(uint h) {
    uint bits = h & 0xffffu;
    uint sign = (bits & 0x8000u) << 16u;
    uint e = (bits >> 10u) & 0x1fu;
    uint f = bits & 0x3ffu;
    if (e == 0u) {
        if (f == 0u) { return sign; }
        int exp = -14;
        while ((f & 0x400u) == 0u) { f <<= 1u; exp -= 1; }
        return sign | (uint(exp + 127) << 23u) | ((f & 0x3ffu) << 13u);
    }
    if (e == 31u) { return sign | 0x7f800000u | (f << 13u); }
    return sign | ((e + 127u - 15u) << 23u) | (f << 13u);
}
static inline uint xenora_f32_to_f16(uint bits) {
    uint sign = (bits >> 16u) & 0x8000u;
    uint e = (bits >> 23u) & 0xffu;
    uint m = bits & 0x7fffffu;
    if (e == 255u) { return m != 0u ? 0x7e00u : (sign | 0x7c00u); }
    if (e == 0u) { return sign; }
    int exp = int(e) - 127;
    uint significand = m | 0x800000u;
    if (exp > 15) { return sign | 0x7c00u; }
    if (exp >= -14) {
        uint e16 = uint(exp + 15);
        uint mant = (significand >> 13u) & 0x3ffu;
        uint round = significand & 0x1fffu;
        if (round > 0x1000u || (round == 0x1000u && (mant & 1u) == 1u)) { mant += 1u; }
        if (mant == 0x400u) { mant = 0u; e16 += 1u; }
        if (e16 >= 31u) { return sign | 0x7c00u; }
        return sign | (e16 << 10u) | mant;
    }
    int shift = -exp - 1;
    uint value = 0u;
    bool guard = false;
    bool sticky = false;
    if (shift >= 32) {
        sticky = significand != 0u;
    } else {
        uint sh = uint(shift);
        value = significand >> sh;
        if (sh > 0u) {
            guard = ((significand >> (sh - 1u)) & 1u) == 1u;
            sticky = (significand & ((1u << (sh - 1u)) - 1u)) != 0u;
        }
    }
    if (guard && (sticky || (value & 1u) == 1u)) { value += 1u; }
    return sign | (value & 0xffffu);
}
static inline uint xenora_f16_to_u16(uint h) {
    uint bits = h & 0xffffu;
    uint raw_exp = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    if (raw_exp == 31u) {
        if (fraction != 0u) { return 0u; }
        return (bits & 0x8000u) != 0u ? 0u : 65535u;
    }
    if ((bits & 0x8000u) != 0u) { return 0u; }
    if (raw_exp == 0u) { return 0u; }
    int exp = int(raw_exp) - 15;
    ulong magnitude = ulong(fraction | 0x400u);
    int shift = 10 - exp;
    ulong value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
    return value > 65535ul ? 65535u : uint(value);
}
static inline uint xenora_f16_to_i16(uint h) {
    uint bits = h & 0xffffu;
    uint raw_exp = (bits >> 10u) & 0x1fu;
    uint fraction = bits & 0x3ffu;
    bool negative = (bits & 0x8000u) != 0u;
    if (raw_exp == 31u) {
        if (fraction != 0u) { return 0u; }
        return negative ? 0x8000u : 0x7fffu;
    }
    long value = 0;
    if (raw_exp != 0u) {
        int exp = int(raw_exp) - 15;
        long magnitude = long(fraction | 0x400u);
        int shift = 10 - exp;
        value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
        if (negative) { value = -value; }
    }
    if (value > 32767) { value = 32767; }
    if (value < -32768) { value = -32768; }
    return uint(value) & 0xffffu;
}";

/// MSL 16-bit integer to binary16 helpers; they use the shared rounding kernel from the classification block.
const F16_INTEGER_HELPERS: &str = "static inline uint xenora_u16_to_f16(uint v) {
    return xenora_f16_round(0u, ulong(v & 0xffffu), 0);
}
static inline uint xenora_i16_to_f16(uint v) {
    uint bits = v & 0xffffu;
    uint sign = bits & 0x8000u;
    ulong mag = sign != 0u ? ulong((~bits + 1u) & 0xffffu) : ulong(bits);
    return xenora_f16_round(sign, mag, 0);
}";

/// The synthetic binding ABI load that may provide descriptor register `slot`.
fn descriptor_load(slot: usize) -> Option<(usize, u32, &'static str)> {
    match slot {
        8..=11 => Some((8, 0x0, "s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0")),
        12..=15 => Some((12, 0x10, "s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10")),
        16..=19 => Some((16, 0x20, "s_buffer_load_dwordx4 s[16:19], s[0:3], 0x20")),
        _ => None,
    }
}

/// Forget the provenance of a descriptor register after any other write.
fn clear_descriptor_origin(origins: &mut [Option<u32>; 128], register: usize) {
    if (8..20).contains(&register) {
        origins[register] = None;
    }
}

/// Every image sample reads the three synthetic descriptor loads in order.
fn verify_descriptor_provenance(
    origins: &[Option<u32>; 128],
    offset: usize,
) -> Result<(), CompileError> {
    for (slot, origin) in origins.iter().enumerate().take(20).skip(8) {
        let (base, expected_offset, expected) =
            descriptor_load(slot).expect("descriptor registers are contiguous");
        debug_assert_eq!(base, 8 + ((slot - 8) / 4) * 4);
        if *origin != Some(expected_offset) {
            return Err(CompileError::DescriptorProvenance {
                offset,
                register: slot as u8,
                expected,
            });
        }
    }
    Ok(())
}

/// Every typed image load reads only the two synthetic resource-descriptor loads;
/// no sampler descriptor exists in the instruction encoding.
fn verify_load_descriptor_provenance(
    origins: &[Option<u32>; 128],
    offset: usize,
) -> Result<(), CompileError> {
    for (slot, origin) in origins.iter().enumerate().take(16).skip(8) {
        let (_, expected_offset, expected) =
            descriptor_load(slot).expect("resource descriptor registers are contiguous");
        if *origin != Some(expected_offset) {
            return Err(CompileError::DescriptorProvenance {
                offset,
                register: slot as u8,
                expected,
            });
        }
    }
    Ok(())
}

type PendingDsReturn = Option<(usize, [Option<Value>; 4])>;

/// Prove the flat access contract for one lane-affine byte offset:
/// natural alignment, proportional in-range footprint
/// `lane * coefficient + constant .. + width` inside `16 * grid` bytes for
/// every `grid >= 1`, and lane-disjoint store footprints. The worst case is
/// the highest lane `grid - 1`; the inequality reduces to
/// `coefficient <= 16` and `constant + width <= 16`.
fn prove_flat_offset(affine: AffineIndex, width_bytes: u64, store: bool) -> bool {
    affine.coefficient.is_multiple_of(width_bytes)
        && affine.constant.is_multiple_of(width_bytes)
        && affine.coefficient <= 16
        && affine.constant + width_bytes <= 16
        && (!store || affine.coefficient >= width_bytes)
}

fn lift(decoded: &[DecodedInstruction], code_len: usize) -> Result<Vec<(usize, Op)>, CompileError> {
    let mut operations = Vec::new();
    let mut registers = [None::<Value>; 256];
    let mut facts = Vec::<KnownBits>::new();
    let mut affine = HashMap::new();
    let mut pending_load: Option<Vec<(usize, Value)>> = None;
    let mut pending_ds_return: PendingDsReturn = None;
    let mut ds_seen = false;
    let mut addtid_address = None;
    let mut stored = false;
    let mut store_pending = false;
    let mut image_store_pending = false;
    let mut normal_footprints = Vec::<MemoryFootprint>::new();
    let mut atomic_footprints = Vec::<MemoryFootprint>::new();
    let mut scalars = [ScalarValue::Uninitialized; 128];
    // For s8..s19, the byte offset of the `s_buffer_load_dwordx4` that last
    // wrote the register, or `None` after any other write. The image sample
    // requires the synthetic binding ABI's three descriptor loads.
    let mut descriptor_origin = [None::<u32>; 128];
    let mut exec = u32::MAX; // The fixture starts with full Wave32 EXEC.
    // `Some` once an EXEC-writing form combined a lane-derived mask: the value
    // is the wave-uniform recomputed EXEC_LO, and the compile-time `exec`
    // above no longer describes the mask.
    let mut exec_runtime: Option<Value> = None;
    scalars[126] = ScalarValue::Known(exec);
    let mut scc = Scc::Uninitialized;
    // VCC_LO can forward a lane-derived mask to its supported runtime consumers.
    let mut lane_vcc: Option<Value> = None;
    let mut region: Option<Region> = None;
    let mut runtime_branches = Vec::new();

    let flat_mode = decoded.iter().any(|instruction| {
        matches!(
            instruction.instruction,
            Instruction::FlatLoadDword { .. }
                | Instruction::FlatLoadDwordx4 { .. }
                | Instruction::FlatStoreDword { .. }
                | Instruction::FlatStoreDwordx4 { .. }
                | Instruction::GlobalLoadDword { .. }
                | Instruction::GlobalLoadDwordx4 { .. }
                | Instruction::GlobalStoreDword { .. }
                | Instruction::GlobalStoreDwordx4 { .. }
        )
    });
    let mubuf_mode = decoded.iter().any(|instruction| {
        matches!(
            instruction.instruction,
            Instruction::BufferLoad { .. }
                | Instruction::BufferStore { .. }
                | Instruction::TypedBufferLoad { .. }
                | Instruction::TypedBufferStore { .. }
                | Instruction::BufferAtomicAdd { .. }
                | Instruction::BufferAtomicCmpSwap { .. }
        )
    });
    if flat_mode
        && decoded.iter().any(|instruction| {
            matches!(
                instruction.instruction,
                Instruction::ImageSampleLz { .. }
                    | Instruction::ImageSampleL { .. }
                    | Instruction::ImageSampleB { .. }
                    | Instruction::ImageGather4 { .. }
                    | Instruction::ImageLoad { .. }
                    | Instruction::ImageLoadMip { .. }
                    | Instruction::ImageGetResInfo { .. }
                    | Instruction::ImageStore { .. }
                    | Instruction::ImageStoreMip { .. }
            )
        })
    {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "flat and image memory cannot be mixed",
        });
    }
    if flat_mode && mubuf_mode {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "flat and buffer vector memory cannot be mixed",
        });
    }
    if decoded
        .iter()
        .filter(|instruction| {
            matches!(
                instruction.instruction,
                Instruction::FlatStoreDword { .. }
                    | Instruction::FlatStoreDwordx4 { .. }
                    | Instruction::GlobalStoreDword { .. }
                    | Instruction::GlobalStoreDwordx4 { .. }
            )
        })
        .count()
        > 1
    {
        return Err(CompileError::Verify {
            offset: 0,
            reason: "multiple flat store instructions",
        });
    }
    // Multi-word and atomic buffer forms use dynamic indexed addressing. Expose
    // the immutable initial value of v0 explicitly; single-word fixtures keep
    // their historical IR shape unless they use these forms.
    if flat_mode
        || decoded
            .iter()
            .any(|instruction| match instruction.instruction {
                Instruction::BufferLoad { index, width, .. } => {
                    index != 0
                        || matches!(width, BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4)
                }
                Instruction::BufferStore { index, width, .. } => {
                    index != 0
                        || matches!(width, BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4)
                }
                Instruction::BufferAtomicAdd { .. } | Instruction::BufferAtomicCmpSwap { .. } => {
                    true
                }
                Instruction::TypedBufferLoad { .. } | Instruction::TypedBufferStore { .. } => true,
                _ => false,
            })
    {
        operations.push((0, Op::LaneIndex));
        facts.push(KnownBits::UNKNOWN);
        affine.insert(0, AffineIndex::lane());
        registers[0] = Some(Value(0));
    }

    // Every decoded instruction must satisfy the fixture layout and binding
    // contract, even when a known branch skips it.
    for (index, instruction) in decoded.iter().enumerate() {
        let offset = instruction.offset;
        if let Some(target) = instruction.branch_target()
            && decoded
                .binary_search_by_key(&target, |instruction| instruction.offset)
                .is_err()
        {
            return Err(CompileError::Verify {
                offset,
                reason: "branch target must be an instruction boundary",
            });
        }
        let reason = match instruction.instruction {
            Instruction::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            }
            | Instruction::VectorUnary {
                src: VectorSource::Dpp(_),
                ..
            }
            | Instruction::VectorAlu {
                src0: VectorSource::Dpp(_),
                ..
            } => "DPP-modified source is unsupported in MSL",
            Instruction::BufferLoad {
                index,
                resource,
                width,
                ..
            } if {
                let narrowed = matches!(
                    width,
                    BufferLoadWidth::U8
                        | BufferLoadWidth::S8
                        | BufferLoadWidth::U16
                        | BufferLoadWidth::S16
                );
                resource != 0 || (narrowed && index != 0)
            } =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::BufferStore {
                index,
                resource,
                width,
                ..
            } if {
                let narrowed = matches!(width, BufferStoreWidth::Byte | BufferStoreWidth::Short);
                resource != 4 || (narrowed && index != 0)
            } =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::TypedBufferLoad { resource, .. } if resource != 0 => {
                "unsupported typed-buffer resource"
            }
            Instruction::TypedBufferStore { resource, .. } if resource != 4 => {
                "unsupported typed-buffer resource"
            }
            Instruction::BufferAtomicAdd { resource, .. }
            | Instruction::BufferAtomicCmpSwap { resource, .. }
                if resource != 4 =>
            {
                "unsupported resource or buffer index"
            }
            Instruction::ScalarBufferLoad { resource, .. } if resource != 0 => {
                "unsupported resource or buffer index"
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                "graphics instruction is unsupported in a compute fixture"
            }
            Instruction::ImageLoad { resource, .. }
            | Instruction::ImageLoadMip { resource, .. }
            | Instruction::ImageGetResInfo { resource, .. }
            | Instruction::ImageStore { resource, .. }
            | Instruction::ImageStoreMip { resource, .. }
                if resource != 8 =>
            {
                "typed image load outside synthetic resource binding ABI s[8:15]"
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            }
            | Instruction::ImageSampleL {
                resource, sampler, ..
            }
            | Instruction::ImageSampleB {
                resource, sampler, ..
            }
            | Instruction::ImageSampleD {
                resource, sampler, ..
            }
            | Instruction::ImageGather4 {
                resource, sampler, ..
            } if (resource, sampler) != (8, 16) => {
                "sampling outside synthetic resource binding ABI s[8:15] and s[16:19]"
            }
            Instruction::EndProgram if index + 1 != decoded.len() => {
                return Err(CompileError::Verify {
                    offset: decoded[index + 1].offset,
                    reason: "instruction follows program termination",
                });
            }
            _ => continue,
        };
        return Err(CompileError::Verify { offset, reason });
    }

    // Index-based control flow: compile-time backward branches rewind `pc`
    // for bounded loop unrolling, and `fuel` bounds the total lifted
    // instructions so a non-terminating static loop is a compile error.
    let mut pc = 0;
    let mut fuel = 65536usize;
    while pc < decoded.len() {
        fuel = fuel.checked_sub(1).ok_or_else(|| CompileError::Verify {
            offset: decoded[pc].offset,
            reason: "compile-time loop does not terminate within the lifting budget",
        })?;
        let instruction = &decoded[pc];
        pc += 1;
        let offset = instruction.offset;
        let error = |reason| CompileError::Verify { offset, reason };
        if let Some(region) = region.take_if(|region| offset >= region.end) {
            let Region {
                end,
                test,
                mask,
                before,
                fallthrough,
            } = region;
            // Without an `else`, the taken path leaves the VGPRs as they were.
            let (fallthrough, taken) = match fallthrough {
                Some(fallthrough) => (fallthrough, registers),
                None => (registers, before),
            };
            for slot in 0..registers.len() {
                if let (Some(fallthrough), Some(taken)) = (fallthrough[slot], taken[slot])
                    && fallthrough.0 != taken.0
                {
                    let next = Value(operations.len());
                    operations.push((
                        end,
                        Op::JoinRuntime {
                            test,
                            mask,
                            fallthrough,
                            taken,
                        },
                    ));
                    let (left, right) = (facts[fallthrough.0], facts[taken.0]);
                    // Keep up to two candidate values when both edges have them.
                    let values = match (left.values, right.values) {
                        (Some([a, b]), Some([c, d])) => {
                            let mut union = vec![a, b, c, d];
                            union.sort_unstable();
                            union.dedup();
                            match union.as_slice() {
                                [only] => Some([*only; 2]),
                                [first, second] => Some([*first, *second]),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    facts.push(KnownBits {
                        zero: left.zero & right.zero,
                        one: left.one & right.one,
                        values,
                    });
                    registers[slot] = Some(next);
                }
            }
        }
        // PHOENIX_NATIVE_BATCH_V10: prefetch has no observable shader-state effect.
        if matches!(instruction.instruction, Instruction::ScalarNop { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. }) { continue; }
        // docs/shaders/vector-compare.md section 6: checked whatever EXEC is.
        if let Some(region) = &mut region {
            // An `s_branch` that ends the fall-through part skips an `else`. The
            // `s_cbranch_vccz` contract has none.
            if let Instruction::Branch { target } = instruction.instruction
                && region.test == "scc0"
                && region.fallthrough.is_none()
                && offset + usize::from(instruction.byte_len) == region.end
            {
                if target < region.end {
                    return Err(error("runtime else requires a forward target"));
                }
                region.fallthrough = Some(registers);
                registers = region.before;
                region.end = target;
                operations.push((offset, Op::RuntimeElse { target }));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            let before = &region.before;
            let dst = match instruction.instruction {
                Instruction::MoveB32 { dst, .. }
                // Of the VOP3 variants, the contract admits only v_add_nc_u32_e64.
                | Instruction::VectorAluVop3 {
                    op: VectorAluVop3Op::AddNcU32,
                    dst,
                    ..
                }
                // Of the registry VOP2 forms, the contract admits only the six
                // logical and shift forms that were hand-written before (#215 M27).
                | Instruction::VectorAlu {
                    op:
                        VectorAluOp::LshlrevB32
                        | VectorAluOp::LshrrevB32
                        | VectorAluOp::AshrrevI32
                        | VectorAluOp::AndB32
                        | VectorAluOp::OrB32
                        | VectorAluOp::XorB32,
                    dst,
                    ..
                } => dst,
                _ => {
                    return Err(error(
                        "code skipped by a runtime branch may contain only v_mov_b32, v_add_nc_u32_e64 and the VOP2 logical and shift forms",
                    ));
                }
            };
            if before[usize::from(dst)].is_none() {
                return Err(error(
                    "a VGPR written under a runtime branch must be initialized before the branch",
                ));
            }
        }
        let read = |register: u8| {
            registers[usize::from(register)].ok_or_else(|| {
                error("source register is uninitialized, pending a load wait, or reserved for indexing")
            })
        };
        let read_scalar = |source| match source {
            ScalarSource::Immediate(value) => Ok(value),
            ScalarSource::Register(register) => match scalars.get(usize::from(register)) {
                Some(ScalarValue::Known(value)) => Ok(*value),
                Some(ScalarValue::RuntimeMask(_)) => Err(error(
                    "scalar source reads a runtime-only SGPR compare mask",
                )),
                Some(ScalarValue::Runtime(_)) => {
                    Err(error("scalar source reads a run-time loaded SGPR"))
                }
                Some(ScalarValue::Pending(_)) => Err(error(
                    "scalar source reads an SGPR pending a scalar load wait",
                )),
                Some(ScalarValue::Uninitialized) | None => {
                    Err(error("scalar source has no known value"))
                }
            },
        };
        let is_runtime = |source| {
            matches!(source, ScalarSource::Register(register) if matches!(
                scalars.get(usize::from(register)),
                Some(ScalarValue::Runtime(_))
            ))
        };
        // A wave-uniform operand of a vector instruction or a scalar compare.
        let read_uniform = |register: u8, operations: &mut Vec<_>, facts: &mut Vec<_>| {
            if let Some(ScalarValue::Runtime(value)) = scalars.get(usize::from(register)) {
                return Ok(*value);
            }
            let bits = read_scalar(ScalarSource::Register(register))?;
            Ok(constant(operations, facts, offset, bits))
        };
        let read_vector = |source, operations: &mut Vec<_>, facts: &mut Vec<_>| {
            Ok(match source {
                VectorSource::Register(register) => read(register)?,
                VectorSource::Scalar(register) if usize::from(register) == VCC_LO => {
                    match (lane_vcc, scalars[VCC_LO]) {
                        (Some(mask), _) => mask,
                        (None, ScalarValue::Known(bits)) => {
                            constant(operations, facts, offset, bits)
                        }
                        (None, _) => {
                            return Err(error("vector ALU reads uninitialized VCC_LO"));
                        }
                    }
                }
                VectorSource::Scalar(register) => read_uniform(register, operations, facts)?,
                VectorSource::Immediate(bits) => constant(operations, facts, offset, bits),
                VectorSource::Dpp(_) => {
                    return Err(error("DPP-modified source is unsupported in MSL"));
                }
            })
        };
        // Scalar instructions and waits still execute when all lanes are inactive.
        if exec == 0 {
            match instruction.instruction {
                Instruction::VectorAlu { op, .. } if op.writes_vcc() => {
                    // Guide 3.9: inactive lanes contribute zero to carry-out.
                    lane_vcc = None;
                    scalars[VCC_LO] = ScalarValue::Known(0);
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    continue;
                }
                Instruction::VectorCarryVop3 { .. } => {
                    // The explicit carry destination is constrained to vcc_lo.
                    // Inactive lanes contribute zero, and the mask is still written.
                    lane_vcc = None;
                    scalars[VCC_LO] = ScalarValue::Known(0);
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    continue;
                }
                Instruction::MoveB32 { .. }
                | Instruction::VectorCndmaskVop3 { .. }
                | Instruction::VectorAluVop3 { .. }
                | Instruction::VectorBinaryVop3 { .. }
                | Instruction::VectorBinaryMixedVop3 { .. }
                | Instruction::VectorUnaryVop3 { .. }
                | Instruction::VectorIntegerTernaryVop3 { .. }
                | Instruction::VectorIntegerMixedVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorAlu { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. }
                | Instruction::DataSharePermute { .. }
                | Instruction::DataShareSwizzle { .. } => continue,
                _ => {}
            }
        }
        if (exec != u32::MAX || exec_runtime.is_some())
            && matches!(
                instruction.instruction,
                Instruction::BufferLoad { .. }
                    | Instruction::BufferStore { .. }
                    | Instruction::TypedBufferLoad { .. }
                    | Instruction::TypedBufferStore { .. }
                    | Instruction::BufferAtomicAdd { .. }
                    | Instruction::BufferAtomicCmpSwap { .. }
                    | Instruction::DataShareWrite { .. }
                    | Instruction::DataShareWriteAddTid { .. }
                    | Instruction::DataShareReadAddTid { .. }
                    | Instruction::DataShareWriteNarrow { .. }
                    | Instruction::DataShareWriteD16High { .. }
                    | Instruction::DataShareWriteWide { .. }
                    | Instruction::DataShareWrite2Wide { .. }
                    | Instruction::DataShareWrite2 { .. }
                    | Instruction::DataShareRead { .. }
                    | Instruction::DataShareReadNarrow { .. }
                    | Instruction::DataShareReadD16 { .. }
                    | Instruction::DataShareReadWide { .. }
                    | Instruction::DataShareRead2Wide { .. }
                    | Instruction::DataShareRead2 { .. }
                    | Instruction::DataShareAtomicAdd { .. }
                    | Instruction::DataShareAtomicAddReturn { .. }
                    | Instruction::DataShareAtomicAddF32 { .. }
                    | Instruction::DataShareAtomicBitwise { .. }
                    | Instruction::DataShareAtomicMinMax { .. }
                    | Instruction::DataShareAtomicArithmetic { .. }
                    | Instruction::DataShareAtomicExchange { .. }
                    | Instruction::DataShareAtomicExchange2 { .. }
                    | Instruction::Barrier
                    | Instruction::FlatLoadDword { .. }
                    | Instruction::FlatLoadDwordx4 { .. }
                    | Instruction::FlatStoreDword { .. }
                    | Instruction::FlatStoreDwordx4 { .. }
                    | Instruction::GlobalLoadDword { .. }
                    | Instruction::GlobalLoadDwordx4 { .. }
                    | Instruction::GlobalStoreDword { .. }
                    | Instruction::GlobalStoreDwordx4 { .. }
                    | Instruction::ScratchLoadUbyte { .. }
                    | Instruction::ScratchLoadSbyte { .. }
                    | Instruction::ScratchLoadUshort { .. }
                    | Instruction::ScratchLoadSshort { .. }
                    | Instruction::ScratchLoadDword { .. }
                    | Instruction::ScratchLoadDwordx2 { .. }
                    | Instruction::ScratchLoadDwordx3 { .. }
                    | Instruction::ScratchLoadDwordx4 { .. }
                    | Instruction::ScratchStoreByte { .. }
                    | Instruction::ScratchStoreShort { .. }
                    | Instruction::ScratchStoreDword { .. }
                    | Instruction::ScratchStoreDwordx2 { .. }
                    | Instruction::ScratchStoreDwordx3 { .. }
                    | Instruction::ScratchStoreDwordx4 { .. }
            )
        {
            return Err(error(
                "vector or data-share memory requires full Wave32 EXEC",
            ));
        }
        if exec_runtime.is_some() {
            let unsupported = match instruction.instruction {
                Instruction::ScalarBufferLoad { .. }
                | Instruction::WaitScalarLoad
                | Instruction::WaitLoad
                | Instruction::WaitStore
                | Instruction::ImageSampleLz { .. }
                | Instruction::ImageSampleL { .. }
                | Instruction::ImageSampleB { .. }
                | Instruction::ImageSampleD { .. }
                | Instruction::ImageLoad { .. }
                | Instruction::ImageLoadMip { .. }
                | Instruction::ImageGetResInfo { .. }
                | Instruction::ImageStore { .. }
                | Instruction::ImageStoreMip { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. }
                | Instruction::VectorUnaryVop3 { .. }
                | Instruction::VectorIntegerTernaryVop3 { .. }
                | Instruction::VectorIntegerMixedVop3 { .. }
                | Instruction::VectorBinaryVop3 { .. }
                | Instruction::VectorBinaryMixedVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorF16AluVop3 { .. }
                | Instruction::VectorLdexpF16Vop3 { .. }
                | Instruction::VectorPackF16Vop3 { .. }
                | Instruction::VectorF16TernaryVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorPackedVop3 { .. }
                | Instruction::VectorPackedMadVop3 { .. }
                | Instruction::VectorPackedDotVop3 { .. }
                | Instruction::VectorPackedFloatVop3 { .. }
                | Instruction::VectorPackedFloatTernaryVop3 { .. } => true,
                Instruction::VectorAluVop3 { op, .. } => op != VectorAluVop3Op::AddNcU32,
                Instruction::VectorAlu { op, .. } => {
                    !matches!(
                        op,
                        VectorAluOp::AddNcU32
                            | VectorAluOp::LshlrevB32
                            | VectorAluOp::LshrrevB32
                            | VectorAluOp::AshrrevI32
                            | VectorAluOp::AndB32
                            | VectorAluOp::OrB32
                            | VectorAluOp::XorB32
                            | VectorAluOp::CndmaskB32
                    ) && !op.writes_vcc()
                }
                _ => false,
            };
            if unsupported {
                return Err(error(
                    "instruction is outside the bounded run-time EXEC subset",
                ));
            }
        }
        if let Instruction::BufferLoad { resource, .. }
        | Instruction::BufferStore { resource, .. }
        | Instruction::TypedBufferLoad { resource, .. }
        | Instruction::TypedBufferStore { resource, .. }
        | Instruction::BufferAtomicAdd { resource, .. }
        | Instruction::BufferAtomicCmpSwap { resource, .. } = instruction.instruction
        {
            let start = usize::from(resource);
            if scalars[start..start + 4]
                .iter()
                .any(|value| matches!(value, ScalarValue::RuntimeMask(_)))
            {
                return Err(error(
                    "resource descriptor reads a runtime-only SGPR compare mask",
                ));
            }
        }
        if let Instruction::ScalarUnary { dst, .. }
        | Instruction::ScalarAlu { dst, .. }
        | Instruction::ScalarImmediate { dst, .. }
        | Instruction::VectorCompareVop3 { sdst: dst, .. } = instruction.instruction
            && matches!(scalars.get(usize::from(dst)), Some(ScalarValue::Pending(_)))
        {
            return Err(error(
                "instruction writes an SGPR pending a scalar load wait",
            ));
        }
        let next = Value(operations.len());
        let (dest, operation) = match instruction.instruction {
            Instruction::ScalarCselectB64 { .. } => {
                return Err(error("s_cselect_b64 is not modeled in the wave compiler"));
            }
            Instruction::NativeCmpxF32 { .. } => {
                return Err(error("v_cmpx_f32 is not modeled in the wave compiler"));
            }
            Instruction::NativeImageSample2dArray { .. } => {
                return Err(error("NSA2 array samples are not modeled in the wave compiler"));
            }
            Instruction::ScalarNop { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. } => continue,
            Instruction::FlatLoadDword { data, addr, .. }
            | Instruction::FlatLoadDwordx4 { data, addr, .. }
            | Instruction::GlobalLoadDword { data, addr, .. }
            | Instruction::GlobalLoadDwordx4 { data, addr, .. } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::FlatLoadDwordx4 { .. } | Instruction::GlobalLoadDwordx4 { .. }
                ) {
                    4_u8
                } else {
                    1
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                let low = read(addr)?;
                let high = read(addr + 1)?;
                let aperture = affine
                    .get(&high.0)
                    .and_then(|high| (high.coefficient == 0).then_some(high.constant))
                    .ok_or_else(|| error("flat aperture selector is not a constant"))?;
                if aperture != 0 {
                    return Err(error("flat load outside the input aperture"));
                }
                let offset_affine = affine.get(&low.0).copied().ok_or_else(|| {
                    error("flat address is not a provably affine lane expression")
                })?;
                if !prove_flat_offset(offset_affine, u64::from(dwords) * 4, false) {
                    return Err(error(
                        "flat load offset is not provably aligned and in range",
                    ));
                }
                let mut writes = Vec::new();
                for component in 0..dwords {
                    let slot = usize::from(data) + usize::from(component);
                    if pending_ds_contains(pending_ds_return, slot) {
                        return Err(error("VGPR writes pending a data-share wait"));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::FlatLoad {
                            offset: low,
                            component,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::FlatStoreDword { data, addr, .. }
            | Instruction::FlatStoreDwordx4 { data, addr, .. }
            | Instruction::GlobalStoreDword { data, addr, .. }
            | Instruction::GlobalStoreDwordx4 { data, addr, .. } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::FlatStoreDwordx4 { .. } | Instruction::GlobalStoreDwordx4 { .. }
                ) {
                    4_u8
                } else {
                    1
                };
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let low = read(addr)?;
                let high = read(addr + 1)?;
                let aperture = affine
                    .get(&high.0)
                    .and_then(|high| (high.coefficient == 0).then_some(high.constant))
                    .ok_or_else(|| error("flat aperture selector is not a constant"))?;
                if aperture != 1 {
                    return Err(error("flat store outside the output aperture"));
                }
                let offset_affine = affine.get(&low.0).copied().ok_or_else(|| {
                    error("flat address is not a provably affine lane expression")
                })?;
                if !prove_flat_offset(offset_affine, u64::from(dwords) * 4, true) {
                    return Err(error(
                        "flat store offset is not provably aligned, in range and disjoint",
                    ));
                }
                let mut values = Vec::new();
                for component in 0..dwords {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::FlatStore {
                            offset: low,
                            value,
                            component: component as u8,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::ScratchLoadUbyte { data, addr, imm }
            | Instruction::ScratchLoadSbyte { data, addr, imm }
            | Instruction::ScratchLoadUshort { data, addr, imm }
            | Instruction::ScratchLoadSshort { data, addr, imm }
            | Instruction::ScratchLoadDword { data, addr, imm }
            | Instruction::ScratchLoadDwordx2 { data, addr, imm }
            | Instruction::ScratchLoadDwordx3 { data, addr, imm }
            | Instruction::ScratchLoadDwordx4 { data, addr, imm } => {
                let (components, kind) = match instruction.instruction {
                    Instruction::ScratchLoadUbyte { .. } => (1_u8, ScratchLoadKind::U8),
                    Instruction::ScratchLoadSbyte { .. } => (1, ScratchLoadKind::S8),
                    Instruction::ScratchLoadUshort { .. } => (1, ScratchLoadKind::U16),
                    Instruction::ScratchLoadSshort { .. } => (1, ScratchLoadKind::S16),
                    Instruction::ScratchLoadDword { .. } => (1, ScratchLoadKind::Dword),
                    Instruction::ScratchLoadDwordx2 { .. } => (2, ScratchLoadKind::Dword),
                    Instruction::ScratchLoadDwordx3 { .. } => (3, ScratchLoadKind::Dword),
                    _ => (4, ScratchLoadKind::Dword),
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "scratch load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                if store_pending {
                    return Err(error(
                        "scratch load requires a completed vector-memory store",
                    ));
                }
                let address = read(addr)?;
                let width_bytes = components * kind.bytes();
                let mut writes = Vec::new();
                for component in 0..components {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0 || pending_ds_contains(pending_ds_return, slot) {
                        return Err(error(
                            "scratch load writes the index register or a pending data-share result",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::ScratchLoad {
                            offset: address,
                            component,
                            width_bytes,
                            kind,
                            imm,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::ScratchStoreByte { data, addr, imm }
            | Instruction::ScratchStoreShort { data, addr, imm }
            | Instruction::ScratchStoreDword { data, addr, imm }
            | Instruction::ScratchStoreDwordx2 { data, addr, imm }
            | Instruction::ScratchStoreDwordx3 { data, addr, imm }
            | Instruction::ScratchStoreDwordx4 { data, addr, imm } => {
                let (components, kind) = match instruction.instruction {
                    Instruction::ScratchStoreByte { .. } => (1_u8, ScratchStoreKind::Byte),
                    Instruction::ScratchStoreShort { .. } => (1, ScratchStoreKind::Short),
                    Instruction::ScratchStoreDword { .. } => (1, ScratchStoreKind::Dword),
                    Instruction::ScratchStoreDwordx2 { .. } => (2, ScratchStoreKind::Dword),
                    Instruction::ScratchStoreDwordx3 { .. } => (3, ScratchStoreKind::Dword),
                    _ => (4, ScratchStoreKind::Dword),
                };
                if pending_load.is_some() {
                    return Err(error(
                        "scratch store requires a completed vector-memory load",
                    ));
                }
                let address = read(addr)?;
                let width_bytes = components * kind.bytes();
                let mut values = Vec::new();
                for component in 0..components {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::ScratchStore {
                            offset: address,
                            value,
                            component: component as u8,
                            width_bytes,
                            kind,
                            imm,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                store_pending = true;
                continue;
            }
            Instruction::TypedBufferLoad {
                data, index, width, ..
            } => {
                let components = width.components();
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let raw_index = read(index)?;
                let mut address = raw_index;
                if components != 1 {
                    let factor = Value(operations.len());
                    operations.push((offset, Op::Constant(u32::from(components))));
                    facts.push(KnownBits::constant(u32::from(components)));
                    address = Value(operations.len());
                    operations.push((
                        offset,
                        Op::Binary(Binary::Vector(VectorBinary::MulUnsigned), raw_index, factor),
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                let mut writes = Vec::new();
                for component in 0..components {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0
                        || pending_ds_contains(pending_ds_return, slot)
                        || pending_load
                            .as_ref()
                            .is_some_and(|pending: &Vec<(usize, Value)>| {
                                pending.iter().any(|(register, _)| *register == slot)
                            })
                    {
                        return Err(error(
                            "load writes the index register or replaces a pending load",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((
                        offset,
                        Op::TypedBufferLoad {
                            address,
                            component,
                            components,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::TypedBufferStore {
                data, index, width, ..
            } => {
                let components = width.components();
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let raw_index = read(index)?;
                let raw_affine = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(&raw_index.0).copied().ok_or_else(|| {
                        error("output store index is not a provably affine lane expression")
                    })?
                };
                let shift = components.trailing_zeros();
                let base = raw_affine
                    .scale(shift)
                    .ok_or_else(|| error("typed output store index overflows affine proof"))?;
                if !self_disjoint(base, components) {
                    return Err(error(
                        "typed output store lanes are not statically disjoint",
                    ));
                }
                let footprint = MemoryFootprint {
                    base,
                    width: components,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                let mut address = raw_index;
                if components != 1 {
                    let factor = Value(operations.len());
                    operations.push((offset, Op::Constant(u32::from(components))));
                    facts.push(KnownBits::constant(u32::from(components)));
                    address = Value(operations.len());
                    operations.push((
                        offset,
                        Op::Binary(Binary::Vector(VectorBinary::MulUnsigned), raw_index, factor),
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                let mut values = Vec::new();
                for component in 0..components {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::TypedBufferStore {
                            address,
                            value,
                            component: component as u8,
                            components,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferLoad {
                data,
                index,
                width: BufferLoadWidth::Dwordx2 | BufferLoadWidth::Dwordx4,
                ..
            } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::BufferLoad {
                        width: BufferLoadWidth::Dwordx2,
                        ..
                    }
                ) {
                    2_u8
                } else {
                    4
                };
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let address = read(index)?;
                let mut writes = Vec::new();
                for component in 0..dwords {
                    let slot = usize::from(data) + usize::from(component);
                    if slot == 0
                        || pending_ds_contains(pending_ds_return, slot)
                        || pending_load
                            .as_ref()
                            .is_some_and(|pending: &Vec<(usize, Value)>| {
                                pending.iter().any(|(register, _)| *register == slot)
                            })
                    {
                        return Err(error(
                            "load writes the index register or replaces a pending load",
                        ));
                    }
                    let value = Value(operations.len());
                    operations.push((offset, Op::BufferLoad { address, component }));
                    facts.push(KnownBits::UNKNOWN);
                    writes.push((slot, value));
                }
                for (slot, _) in &writes {
                    registers[*slot] = None;
                }
                pending_load = Some(writes);
                continue;
            }
            Instruction::BufferStore {
                data,
                index,
                width: BufferStoreWidth::Dwordx2 | BufferStoreWidth::Dwordx4,
                ..
            } => {
                let dwords = if matches!(
                    instruction.instruction,
                    Instruction::BufferStore {
                        width: BufferStoreWidth::Dwordx2,
                        ..
                    }
                ) {
                    2_u8
                } else {
                    4
                };
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let address = read(index)?;
                let base = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(&address.0).copied().ok_or_else(|| {
                        error("output store index is not a provably affine lane expression")
                    })?
                };
                if !self_disjoint(base, dwords) {
                    return Err(error("output store lanes are not statically disjoint"));
                }
                let footprint = MemoryFootprint {
                    base,
                    width: dwords,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                let mut values = Vec::new();
                for component in 0..dwords {
                    values.push(read(data + component)?);
                }
                for (component, value) in values.into_iter().enumerate() {
                    operations.push((
                        offset,
                        Op::BufferStore {
                            address,
                            value,
                            component: component as u8,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferAtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Instruction::BufferAtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                let cmpswap = matches!(
                    instruction.instruction,
                    Instruction::BufferAtomicCmpSwap { .. }
                );
                let address = read(index)?;
                let base = if index == 0 {
                    AffineIndex::lane()
                } else {
                    affine.get(&address.0).copied().ok_or_else(|| {
                        error("atomic index is not a provably affine lane expression")
                    })?
                };
                if !self_disjoint(base, 1) {
                    return Err(error(
                        "atomic output-memory access lanes are not statically disjoint",
                    ));
                }
                let footprint = MemoryFootprint { base, width: 1 };
                if normal_footprints
                    .iter()
                    .any(|normal| footprints_overlap(*normal, footprint))
                {
                    return Err(error(
                        "atomic output-memory access overlaps a normal output store",
                    ));
                }
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "atomic output-memory accesses are not statically disjoint",
                    ));
                }
                atomic_footprints.push(footprint);
                let source = read(data)?;
                if returning && data == 0 {
                    return Err(error("returning atomic writes immutable index VGPR"));
                }
                if returning && pending_load.is_some() {
                    return Err(error(
                        "returning atomic overlaps another vector-memory read",
                    ));
                }
                let operation = if cmpswap {
                    Op::BufferAtomicCmpSwap {
                        address,
                        source,
                        compare: read(data + 1)?,
                    }
                } else {
                    Op::BufferAtomicAdd {
                        address,
                        value: source,
                    }
                };
                let value = Value(operations.len());
                operations.push((offset, operation));
                facts.push(KnownBits::UNKNOWN);
                if returning {
                    let slot = usize::from(data);
                    registers[slot] = None;
                    pending_load = Some(vec![(slot, value)]);
                } else {
                    store_pending = true;
                }
                continue;
            }
            Instruction::BufferLoad {
                data,
                index,
                width: BufferLoadWidth::Dword,
                ..
            } if index != 0 => {
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another vector-memory read is outstanding",
                    ));
                }
                let slot = usize::from(data);
                if pending_ds_contains(pending_ds_return, slot) {
                    return Err(error("load overlaps an outstanding data-share return"));
                }
                let address = read(index)?;
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::BufferLoad {
                        address,
                        component: 0,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                registers[slot] = None;
                pending_load = Some(vec![(slot, value)]);
                continue;
            }
            Instruction::BufferLoad { data, width, .. } => {
                let slot = usize::from(data);
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                if pending_ds_contains(pending_ds_return, slot) {
                    return Err(error("load overlaps an outstanding data-share return"));
                }
                registers[slot] = None;
                pending_load = Some(vec![(slot, next)]);
                (None, Op::Load(width))
            }
            Instruction::BufferStore {
                data,
                width,
                index: 0,
                ..
            } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let footprint = MemoryFootprint {
                    base: AffineIndex::lane(),
                    width: 1,
                };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                stored = true;
                store_pending = true;
                (
                    None,
                    Op::Store {
                        value: read(data)?,
                        width,
                    },
                )
            }
            Instruction::BufferStore {
                data,
                index,
                width: BufferStoreWidth::Dword,
                ..
            } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
                let address = read(index)?;
                let base = affine.get(&address.0).copied().ok_or_else(|| {
                    error("output store index is not a provably affine lane expression")
                })?;
                if !self_disjoint(base, 1) {
                    return Err(error("output store lanes are not statically disjoint"));
                }
                let footprint = MemoryFootprint { base, width: 1 };
                if atomic_footprints
                    .iter()
                    .any(|atomic| footprints_overlap(footprint, *atomic))
                {
                    return Err(error(
                        "output store overlaps an atomic output-memory access",
                    ));
                }
                normal_footprints.push(footprint);
                operations.push((
                    offset,
                    Op::BufferStore {
                        address,
                        value: read(data)?,
                        component: 0,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                stored = true;
                store_pending = true;
                continue;
            }
            Instruction::BufferStore {
                width: BufferStoreWidth::Byte | BufferStoreWidth::Short,
                ..
            } => {
                return Err(error(
                    "narrowed stores require the lane-index binding of the synthetic ABI",
                ));
            }
            Instruction::WaitStore => {
                store_pending = false;
                if image_store_pending {
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((offset, Op::ImageStoreBarrier));
                    image_store_pending = false;
                }
                continue;
            }
            // docs/shaders/scalar-memory.md.
            Instruction::ScalarBufferLoad {
                dst,
                offset: immediate,
                soffset,
                dwords,
                ..
            } => {
                // Supported subset (docs/shaders/scalar-memory.md): only
                // dword, dwordx2 and dwordx4 are admitted here; other widths
                // (x8/x16) decode at ISA level but are refused at this offset.
                if !matches!(dwords, 1 | 2 | 4) {
                    return Err(error(
                        "scalar buffer load width is outside the supported subset",
                    ));
                }
                if dst < 8 {
                    return Err(error("scalar load would modify a resource descriptor"));
                }
                let extra = match soffset {
                    Some(register) => read_scalar(ScalarSource::Register(register))?,
                    None => 0,
                };
                let first = (u64::from(immediate) + u64::from(extra)) / 4;
                let mut loaded = Vec::new();
                for index in 0..dwords {
                    let old = read_uniform(dst + index, &mut operations, &mut facts)?;
                    let word = first + u64::from(index);
                    loaded.push(match u32::try_from(word) {
                        Ok(word) if word < u32::MAX => {
                            let value = Value(operations.len());
                            operations.push((offset, Op::ScalarLoad { word, old }));
                            facts.push(KnownBits::UNKNOWN);
                            value
                        }
                        // Beyond any dispatch: the word is not loaded.
                        _ => old,
                    });
                }
                for (slot, value) in (usize::from(dst)..).zip(loaded) {
                    scalars[slot] = ScalarValue::Pending(value);
                }
                // A scalar load writes every destination register. Record the
                // synthetic descriptor loads so an image sample cannot consume
                // arbitrary SGPR content.
                for slot in usize::from(dst)..usize::from(dst) + usize::from(dwords) {
                    clear_descriptor_origin(&mut descriptor_origin, slot);
                }
                let expected = if soffset.is_none() && dwords == 4 {
                    match (dst, immediate) {
                        (8, 0x0) => Some(0x0),
                        (12, 0x10) => Some(0x10),
                        (16, 0x20) => Some(0x20),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(expected) = expected {
                    for slot in &mut descriptor_origin[usize::from(dst)..usize::from(dst) + 4] {
                        *slot = Some(expected);
                    }
                }
                continue;
            }
            Instruction::WaitScalarLoad => {
                for slot in &mut scalars {
                    if let ScalarValue::Pending(value) = *slot {
                        *slot = ScalarValue::Runtime(value);
                    }
                }
                // The same LGKM counter returns data-share read and atomic
                // values (guide 4.4). The bounded model allows one outstanding
                // returning DS instruction and completes it here.
                if let Some((first, values)) = pending_ds_return.take() {
                    for (component, value) in values.into_iter().enumerate() {
                        if let Some(value) = value {
                            registers[first + component] = Some(value);
                        }
                    }
                }
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Register(src),
            } => {
                let value = read(src)?;
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Immediate(value),
            } => (Some(dst), Op::Constant(value)),
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if usize::from(register) == VCC_LO
                && let Some(mask) = lane_vcc =>
            {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    mask,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if let ScalarValue::RuntimeMask(value) = scalars[usize::from(register)] => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } if let ScalarValue::Runtime(value) = scalars[usize::from(register)] => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_contains(pending_ds_return, slot)
                {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
                    exec_runtime,
                    value,
                    registers[slot],
                )?);
                continue;
            }
            // Other SGPR values are wave-uniform and known during translation.
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Scalar(register),
            } => (
                Some(dst),
                Op::Constant(read_scalar(ScalarSource::Register(register))?),
            ),
            // Guide 6.9 permits DPP on a VOP1 move, but MSL lowering has no
            // lane-permute for it; refuse rather than read `src` as if it were
            // the destination lane's own value.
            Instruction::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            } => return Err(error("DPP-modified source is unsupported in MSL")),
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let op = op.base();
                let (left, right) = if op.swaps_sources() {
                    (read(src1)?, read(src0)?)
                } else {
                    (read(src0)?, read(src1)?)
                };
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 with a lane condition is unsupported"));
                };
                (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
            }
            // PHOENIX_FIRST_LIGHT_V12
            Instruction::VectorBinaryMixedVop3 {op,dst,src0,src1} => {
                let VectorLowering::Binary(binary)=op.lowering() else {return Err(error("mixed VOP3 condition unsupported"));};
                let left=read_vector(src0,&mut operations,&mut facts)?;
                let right=read_vector(src1,&mut operations,&mut facts)?;
                (Some(dst),Op::Binary(Binary::Vector(binary),left,right))
            }
            Instruction::NativeScalarAddF32{..} | Instruction::NativeCndmaskImmediate{..} => return Err(error("V17 requires explicit native scalar/VCC state")),
            Instruction::NativeReadLane{..} | Instruction::NativeReadFirstLane{..} | Instruction::NativeCmpVop3Mixed{..} | Instruction::NativeCmpxEqU32{..} | Instruction::NativeNullMove | Instruction::NativeCmpxEqU32Mixed{..} | Instruction::NativeImageSample2d{..} | Instruction::NativeScalarPointerLoadReg{..} => return Err(error("V16 needs native Wave64 semantics")),
            Instruction::NativeBinaryF32Vop3{..} | Instruction::NativeFmaF32{..} | Instruction::NativeFmacF32{..} | Instruction::NativeMaskLogic{..} | Instruction::NativeMaskPair{..} | Instruction::NativeFloatTripleMixed{..} | Instruction::NativeFloatTriple{..} | Instruction::NativeExpF32{..} | Instruction::NativeBufferLoad4Offset{..} | Instruction::NativeImageStore{..} => return Err(error("V15 requires explicit native execution ABI")),
            Instruction::NativeWaitCounts{..} | Instruction::NativeSampleArrayL{..} | Instruction::NativeGather4Lz{..} | Instruction::NativeBufferLoad3{..} | Instruction::NativeCompressedExport{..} | Instruction::NativeSqrtF32{..} | Instruction::NativeRcpF32{..} | Instruction::NativeCosF32{..} | Instruction::NativeSinF32{..} | Instruction::NativeLogF32{..} => return Err(error("native V14 instruction requires native resource/execution ABI")),
            Instruction::ScalarPointerLoad {..} => return Err(error("raw scalar pointer requires native resource ABI")),
            Instruction::InterpolateMove {..} => return Err(error("interpolation move requires primitive parameter ABI")),
            Instruction::VectorBinaryVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 with a lane condition is unsupported"));
                };
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(binary), read(src0)?, read(src1)?),
                )
            }
            Instruction::VectorUnaryVop3 { op, dst, src } => {
                let source = read(src)?;
                (Some(dst), Op::Unary(op.base().lowering(), source))
            }
            Instruction::VectorIntegerMixedVop3 {op,dst,src0,src1,src2} => {
                let x=read_vector(src0,&mut operations,&mut facts)?;
                let y=read_vector(src1,&mut operations,&mut facts)?;
                let z=read_vector(src2,&mut operations,&mut facts)?;
                (Some(dst),Op::Ternary(op.lowering(),x,y,z))
            }
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (Some(dst), Op::Ternary(op.lowering(), first, second, third))
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let left = read_vector(src0, &mut operations, &mut facts)?;
                let right = read_vector(src1, &mut operations, &mut facts)?;
                let VectorLowering::Binary(binary) = op.base().lowering() else {
                    return Err(error(
                        "VOP3 binary16 form with a lane condition is unsupported",
                    ));
                };
                if binary.is_accumulator() {
                    let accumulator = read(dst)?;
                    (
                        Some(dst),
                        Op::Ternary(VectorTernary::FmaF16, left, right, accumulator),
                    )
                } else {
                    (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
                }
            }
            Instruction::VectorLdexpF16Vop3 {
                op: _,
                dst,
                src0,
                src1,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(VectorBinary::LdexpF16), first, second),
                )
            }
            Instruction::VectorPackF16Vop3 {
                op: _,
                dst,
                src0,
                src1,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                (
                    Some(dst),
                    Op::Binary(Binary::Vector(VectorBinary::PackB32F16), first, second),
                )
            }
            Instruction::VectorF16TernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                let third = read_vector(src2, &mut operations, &mut facts)?;
                let operation = match op {
                    VectorF16TernaryVop3Op::FmaF16 => VectorTernary::FmaF16,
                    VectorF16TernaryVop3Op::Min3F16 => VectorTernary::Min3F16,
                    VectorF16TernaryVop3Op::Max3F16 => VectorTernary::Max3F16,
                    VectorF16TernaryVop3Op::Med3F16 => VectorTernary::Med3F16,
                };
                (Some(dst), Op::Ternary(operation, first, second, third))
            }
            Instruction::VectorFloatAluVop3 {
                op,
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            } => {
                // PHOENIX_V71_OMOD: output modifiers are lowered by the
                // graphics lifter; the wave lifter stays bounded.
                if omod != 0 || clamp {
                    return Err(error("VOP3 output modifiers are outside the wave lifter subset"));
                }
                let left = read_vector(src0, &mut operations, &mut facts)?;
                let right = read_vector(src1, &mut operations, &mut facts)?;
                let left = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    left,
                    abs & 1 != 0,
                    neg & 1 != 0,
                );
                let right = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    right,
                    abs & 2 != 0,
                    neg & 2 != 0,
                );
                let op = op.base();
                let (left, right) = if op.swaps_sources() {
                    (right, left)
                } else {
                    (left, right)
                };
                let VectorLowering::Binary(binary) = op.lowering() else {
                    return Err(error("VOP3 float ALU with a lane condition is unsupported"));
                };
                (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
            }
            Instruction::VectorTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                abs,
                neg,
            } => {
                let first = read_vector(src0, &mut operations, &mut facts)?;
                let second = read_vector(src1, &mut operations, &mut facts)?;
                let third = read_vector(src2, &mut operations, &mut facts)?;
                let first = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    first,
                    abs & 1 != 0,
                    neg & 1 != 0,
                );
                let second = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    second,
                    abs & 2 != 0,
                    neg & 2 != 0,
                );
                let third = float_source_modifier(
                    &mut operations,
                    &mut facts,
                    offset,
                    third,
                    abs & 4 != 0,
                    neg & 4 != 0,
                );
                (Some(dst), Op::Ternary(op.lowering(), first, second, third))
            }
            Instruction::VectorPackedVop3 {
                op,
                dst,
                src0,
                src1,
                select,
            } => {
                let left = read(src0)?;
                let right = read(src1)?;
                (
                    Some(dst),
                    Op::Packed {
                        op: op.lowering(),
                        first: left,
                        second: right,
                        select,
                    },
                )
            }
            Instruction::VectorPackedMadVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedMad {
                        op: op.lowering(),
                        first,
                        second,
                        third,
                        select,
                    },
                )
            }
            Instruction::VectorPackedDotVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                ..
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedDot(op.lowering(), first, second, third),
                )
            }
            Instruction::VectorPackedFloatVop3 {
                op,
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                (
                    Some(dst),
                    Op::PackedF16 {
                        op: op.lowering(),
                        first,
                        second,
                        low_neg,
                        high_neg,
                        select,
                    },
                )
            }
            Instruction::VectorPackedFloatTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
            } => {
                let first = read(src0)?;
                let second = read(src1)?;
                let third = read(src2)?;
                (
                    Some(dst),
                    Op::PackedF16Fma {
                        op: op.lowering(),
                        first,
                        second,
                        third,
                        low_neg,
                        high_neg,
                        select,
                    },
                )
            }
            Instruction::ScalarUnary {
                op: op @ ScalarUnaryOp::MovB32,
                dst,
                src,
            } => {
                // Restoring a saved run-time mask into EXEC_LO re-enters the
                // run-time subset; a compile-time source resolves statically.
                if dst == 126
                    && let ScalarSource::Register(register) = src
                    && let ScalarValue::RuntimeMask(saved) = scalars[usize::from(register)]
                {
                    exec = u32::MAX;
                    exec_runtime = Some(saved);
                    scalars[EXEC_LO] = ScalarValue::RuntimeMask(saved);
                    continue;
                }
                let (value, _, _) = op.evaluate(read_scalar(src)?, exec);
                if dst < 8 {
                    return Err(error("scalar move would modify a resource descriptor"));
                }
                if dst == 126 {
                    exec = value;
                    exec_runtime = None;
                }
                if usize::from(dst) == VCC_LO {
                    lane_vcc = None;
                }
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                continue;
            }
            Instruction::ScalarUnary { op, dst, src } => {
                if op.writes_exec() {
                    // Run-time EXEC subset (docs/shaders/exec-divergence.md): the
                    // source mask or the current EXEC may be lane-derived. Only
                    // the plain AND/OR/XOR combinations enter this subset.
                    let runtime_src = match src {
                        ScalarSource::Register(register) if usize::from(register) == VCC_LO => {
                            lane_vcc
                        }
                        ScalarSource::Register(register) => match scalars[usize::from(register)] {
                            ScalarValue::RuntimeMask(value) => Some(value),
                            _ => None,
                        },
                        _ => None,
                    };
                    if runtime_src.is_some() || exec_runtime.is_some() {
                        let combine = match op {
                            ScalarUnaryOp::AndSaveExecB32 => VectorBinary::And,
                            ScalarUnaryOp::OrSaveExecB32 => VectorBinary::Or,
                            ScalarUnaryOp::XorSaveExecB32 => VectorBinary::Xor,
                            _ => {
                                return Err(error(
                                    "only s_and/or/xor_saveexec_b32 accept a run-time EXEC or source mask",
                                ));
                            }
                        };
                        if dst < 8 {
                            return Err(error("scalar unary would modify a resource descriptor"));
                        }
                        let src_value = match runtime_src {
                            Some(value) => value,
                            None => {
                                constant(&mut operations, &mut facts, offset, read_scalar(src)?)
                            }
                        };
                        let exec_value = match exec_runtime {
                            Some(value) => value,
                            None => constant(&mut operations, &mut facts, offset, exec),
                        };
                        let combined = Value(operations.len());
                        operations.push((
                            offset,
                            Op::Binary(Binary::Vector(combine), src_value, exec_value),
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        let slot = scalars.get_mut(usize::from(dst)).ok_or_else(|| {
                            error("scalar destination exceeds the fixture register file")
                        })?;
                        *slot = match exec_runtime {
                            Some(value) => ScalarValue::RuntimeMask(value),
                            None => ScalarValue::Known(exec),
                        };
                        clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                        scalars[EXEC_LO] = ScalarValue::RuntimeMask(combined);
                        exec = u32::MAX;
                        exec_runtime = Some(combined);
                        scc = Scc::Runtime(combined);
                        continue;
                    }
                }
                let src = read_scalar(src)?;
                if dst < 8 {
                    return Err(error("scalar unary would modify a resource descriptor"));
                }
                let (value, mask, flag) = op.evaluate(src, exec);
                if op.writes_exec() {
                    // The EXEC-writing forms combine the source with the mask and
                    // write the result back to EXEC_LO. The mask is a compile-time
                    // value here, so the destination and the mask agree.
                    exec = mask;
                    scalars[EXEC_LO] = ScalarValue::Known(mask);
                }
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let (src0, src1) = (read_scalar(src0)?, read_scalar(src1)?);
                let scc_in = if op.reads_scc() {
                    scc.known("SOP2 SCC input reads uninitialized SCC")
                        .map_err(error)?
                } else {
                    false
                };
                if dst < 8 {
                    return Err(error("scalar ALU would modify a resource descriptor"));
                }
                let (value, flag) = op.evaluate(src0, src1, scc_in);
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                *slot = ScalarValue::Known(value);
                clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarCompare { op, src0, src1 } if op.width() == 64 => {
                let (ScalarSource::Register(r0), ScalarSource::Register(r1)) = (src0, src1) else {
                    return Err(error("64-bit SOPC compare requires SGPR pair operands"));
                };
                if is_runtime(ScalarSource::Register(r0))
                    || is_runtime(ScalarSource::Register(r0 + 1))
                    || is_runtime(ScalarSource::Register(r1))
                    || is_runtime(ScalarSource::Register(r1 + 1))
                {
                    let left_lo = read_uniform(r0, &mut operations, &mut facts)?;
                    let left_hi = read_uniform(r0 + 1, &mut operations, &mut facts)?;
                    let right_lo = read_uniform(r1, &mut operations, &mut facts)?;
                    let right_hi = read_uniform(r1 + 1, &mut operations, &mut facts)?;
                    scc = Scc::Runtime(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::ScalarTest64Eq {
                            not_equal: op.relation() == CompareRelation::NotEqual,
                            left_lo,
                            left_hi,
                            right_lo,
                            right_hi,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    continue;
                }
                let left = u64::from(read_scalar(ScalarSource::Register(r0))?)
                    | (u64::from(read_scalar(ScalarSource::Register(r0 + 1))?) << 32);
                let right = u64::from(read_scalar(ScalarSource::Register(r1))?)
                    | (u64::from(read_scalar(ScalarSource::Register(r1 + 1))?) << 32);
                scc = Scc::Known(op.test_bits(left, right));
                continue;
            }
            Instruction::ScalarCompare { op, src0, src1 } => {
                let operand = |source, operations: &mut Vec<_>, facts: &mut Vec<_>| {
                    Ok(match source {
                        ScalarSource::Register(register) => {
                            read_uniform(register, operations, facts)?
                        }
                        ScalarSource::Immediate(bits) => constant(operations, facts, offset, bits),
                    })
                };
                if !(is_runtime(src0) || is_runtime(src1)) {
                    scc = Scc::Known(op.test(read_scalar(src0)?, read_scalar(src1)?));
                    continue;
                }
                let left = operand(src0, &mut operations, &mut facts)?;
                let right = operand(src1, &mut operations, &mut facts)?;
                let Some(relation) = op.semantics().relation else {
                    return Err(error("scalar compare without a relation"));
                };
                scc = Scc::Runtime(Value(operations.len()));
                operations.push((
                    offset,
                    Op::ScalarTest {
                        relation,
                        signed: op.semantics().signedness == Signedness::Signed,
                        left,
                        right,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            Instruction::ScalarBitTest { op, src0, src1 } => {
                let wide = op.width() == 64;
                if is_runtime(ScalarSource::Register(src0))
                    || (wide && is_runtime(ScalarSource::Register(src0 + 1)))
                    || is_runtime(ScalarSource::Register(src1))
                {
                    let low = read_uniform(src0, &mut operations, &mut facts)?;
                    let high = if wide {
                        Some(read_uniform(src0 + 1, &mut operations, &mut facts)?)
                    } else {
                        None
                    };
                    let bit_index = read_uniform(src1, &mut operations, &mut facts)?;
                    scc = Scc::Runtime(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::ScalarBitTest {
                            expected: op.expected_bit(),
                            low,
                            high,
                            bit_index,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    continue;
                }
                let lo = read_scalar(ScalarSource::Register(src0))?;
                let hi = if wide {
                    read_scalar(ScalarSource::Register(src0 + 1))?
                } else {
                    0
                };
                let index = read_scalar(ScalarSource::Register(src1))?;
                let value = u64::from(lo) | (u64::from(hi) << 32);
                scc = Scc::Known(op.test_bits(value, index));
                continue;
            }
            // docs/shaders/scalar-immediate.md.
            Instruction::ScalarImmediate { op, dst, simm16 } => {
                if dst < 8 {
                    return Err(error("scalar immediate would modify a resource descriptor"));
                }
                let scc_in = if op.reads_scc() {
                    scc.known("SOPK SCC input reads uninitialized SCC")
                        .map_err(error)?
                } else {
                    false
                };
                let slot = scalars
                    .get_mut(usize::from(dst))
                    .ok_or_else(|| error("scalar destination exceeds the fixture register file"))?;
                let old = if op.reads_dst() {
                    match *slot {
                        ScalarValue::Known(value) => value,
                        ScalarValue::RuntimeMask(_) => {
                            return Err(error("SOPK reads a runtime-only SGPR compare mask"));
                        }
                        ScalarValue::Runtime(_) | ScalarValue::Pending(_) => {
                            return Err(error("SOPK reads a run-time loaded SGPR"));
                        }
                        ScalarValue::Uninitialized => {
                            return Err(error("SOPK reads an uninitialized SGPR"));
                        }
                    }
                } else {
                    0
                };
                let (value, flag) = op.evaluate(old, simm16, scc_in);
                if let Some(value) = value {
                    *slot = ScalarValue::Known(value);
                    clear_descriptor_origin(&mut descriptor_origin, usize::from(dst));
                }
                if let Some(flag) = flag {
                    scc = Scc::Known(flag);
                }
                continue;
            }
            Instruction::ScalarImmediateCompare { op, src, simm16 } => {
                if !is_runtime(ScalarSource::Register(src)) {
                    scc = Scc::Known(op.test(read_scalar(ScalarSource::Register(src))?, simm16));
                    continue;
                }
                let signed = op.semantics().signedness == Signedness::Signed;
                // Guide 12.2: the unsigned compares zero-extend SIMM16.
                let extended = if signed {
                    i32::from(simm16 as i16) as u32
                } else {
                    u32::from(simm16)
                };
                let left = read_uniform(src, &mut operations, &mut facts)?;
                let right = constant(&mut operations, &mut facts, offset, extended);
                scc = Scc::Runtime(Value(operations.len()));
                operations.push((
                    offset,
                    Op::ScalarTest {
                        relation: op.relation(),
                        signed,
                        left,
                        right,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                continue;
            }
            // docs/shaders/vector-compare.md sections 3 and 5.
            // Both encodings share the Wave32 lane mask implementation.
            compare @ (Instruction::VectorCompare { .. }
            | Instruction::VectorCompareVop3 { .. }
            | Instruction::VectorCompareVop3Pair { .. }) => {
                // Lane masks are emitted by recomputing per-lane pure inputs.
                // Re-evaluating a data-share read would sample the wrong point
                // in the memory timeline, and re-evaluating an atomic would
                // mutate memory again, so this bounded subset keeps compares
                // before all DS instructions.
                if ds_seen {
                    return Err(error(
                        "vector compare after data-share memory is outside the bounded subset",
                    ));
                }
                let (op, name, explicit, sdst, src0, src1, abs, neg) = match compare {
                    Instruction::VectorCompare { op, src0, src1 } => {
                        (op, op.assembly_name(), false, VCC_LO, src0, src1, 0, 0)
                    }
                    Instruction::VectorCompareVop3 {
                        op,
                        sdst,
                        src0,
                        src1,
                        abs,
                        neg,
                    } => (
                        op.base(),
                        op.assembly_name(),
                        true,
                        usize::from(sdst),
                        VectorSource::Register(src0),
                        src1,
                        abs,
                        neg,
                    ),
                    Instruction::VectorCompareVop3Pair {
                        op,
                        sdst,
                        src0,
                        src1,
                    } => (
                        op.base(),
                        op.assembly_name(),
                        true,
                        usize::from(sdst),
                        VectorSource::Register(src0),
                        src1,
                        0,
                        0,
                    ),
                    _ => unreachable!("only vector compares reach this arm"),
                };
                let constant =
                    |operations: &mut Vec<(usize, Op)>, facts: &mut Vec<KnownBits>, bits: u32| {
                        let value = Value(operations.len());
                        operations.push((offset, Op::Constant(bits)));
                        facts.push(KnownBits::constant(bits));
                        value
                    };
                if exec == 0 {
                    if sdst == VCC_LO {
                        scalars[VCC_HI] = ScalarValue::Uninitialized;
                        scalars[VCC_LO] = ScalarValue::Known(0);
                        lane_vcc = None;
                    } else {
                        // The mask is fully written as zero even when EXEC is
                        // empty. Keep the conservative runtime-mask boundary:
                        // vector moves may read it, scalar operations may not.
                        let zero = constant(&mut operations, &mut facts, 0);
                        scalars[sdst] = ScalarValue::RuntimeMask(zero);
                        clear_descriptor_origin(&mut descriptor_origin, sdst);
                    }
                    continue;
                }
                let high = if op.semantics().width == 64 {
                    // Guide §3.6.3 and contract §2a put the high word at base + 1.
                    let left = match src0 {
                        VectorSource::Register(base) => read(base + 1)?,
                        VectorSource::Scalar(base) => {
                            read_uniform(base + 1, &mut operations, &mut facts)?
                        }
                        VectorSource::Immediate(bits) => {
                            let high = ((bits as i32) >> 31) as u32;
                            constant(&mut operations, &mut facts, high)
                        }
                        // The gfx1030 decoder conservatively refuses VOPC DPP.
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP-modified source is unsupported in MSL"));
                        }
                    };
                    Some((left, read(src1 + 1)?))
                } else {
                    None
                };
                let src0 = match src0 {
                    VectorSource::Register(register) => read(register)?,
                    VectorSource::Scalar(register) if usize::from(register) == VCC_LO => {
                        match (lane_vcc, scalars[VCC_LO]) {
                            (Some(mask), _) => mask,
                            (None, ScalarValue::Known(bits)) => {
                                constant(&mut operations, &mut facts, bits)
                            }
                            (None, _) => {
                                return Err(error("compare reads uninitialized VCC_LO"));
                            }
                        }
                    }
                    VectorSource::Scalar(register) => {
                        read_uniform(register, &mut operations, &mut facts)?
                    }
                    VectorSource::Immediate(bits) => constant(&mut operations, &mut facts, bits),
                    // The gfx1030 decoder conservatively refuses VOPC DPP.
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP-modified source is unsupported in MSL"));
                    }
                };
                let src1 = read(src1)?;
                let mask = Value(operations.len());
                operations.push((
                    offset,
                    Op::LaneMask {
                        op,
                        name,
                        sdst: explicit.then_some(sdst),
                        src0,
                        src1,
                        high,
                        abs,
                        neg,
                        exec,
                        exec_runtime,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                if sdst == VCC_LO {
                    scalars[VCC_LO] = ScalarValue::Uninitialized;
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                    lane_vcc = Some(mask);
                } else {
                    scalars[sdst] = ScalarValue::RuntimeMask(mask);
                    clear_descriptor_origin(&mut descriptor_origin, sdst);
                }
                continue;
            }
            Instruction::Branch { .. }
            | Instruction::BranchSccZero { .. }
            | Instruction::BranchSccNonzero { .. }
            | Instruction::BranchExecZero { .. }
            | Instruction::BranchExecNonzero { .. }
            | Instruction::BranchVccZero { .. }
            | Instruction::BranchVccNonzero { .. }
            | Instruction::WaitLoad
            | Instruction::EndProgram => {
                let scc1=matches!(instruction.instruction,Instruction::BranchSccNonzero{..});
                let vccnz=matches!(instruction.instruction,Instruction::BranchVccNonzero{..});
                let control=if scc1 {SoppControlOp::BranchSccZero}else if vccnz {SoppControlOp::BranchVccZero}else{instruction.instruction.sopp_control().expect("decoded SOPP control")};
                match control {
                    SoppControlOp::WaitLoad => {
                        if let Some(writes) = pending_load.take() {
                            for (register, value) in writes {
                                registers[register] = Some(value);
                            }
                        }
                        continue;
                    }
                    SoppControlOp::EndProgram => {
                        if (!stored && !flat_mode)
                            || store_pending
                            || image_store_pending
                            || pending_load.is_some()
                            || pending_ds_return.is_some()
                            || scalar_load_pending(&scalars)
                        {
                            return Err(error(
                                "termination requires one completed store and no pending loads",
                            ));
                        }
                        return Ok(operations);
                    }
                    op => {
                        let target = instruction.branch_target().expect("decoded SOPP branch");
                        let runtime = match (op, lane_vcc, scc) {
                            (SoppControlOp::BranchVccZero, Some(mask), _) => Some((if vccnz {"vccnz"}else{"vccz"}, mask)),
                            (SoppControlOp::BranchSccZero, _, Scc::Runtime(value)) => {
                                Some((if scc1 {"scc1"}else{"scc0"}, value))
                            }
                            // EXEC-testing branches are wave-uniform even when
                            // the mask is run-time: they test EXEC_LO as a whole.
                            (SoppControlOp::BranchExecZero, _, _) => {
                                exec_runtime.map(|mask| ("execz", mask))
                            }
                            (SoppControlOp::BranchExecNonzero, _, _) => {
                                exec_runtime.map(|mask| ("execnz", mask))
                            }
                            _ => None,
                        };
                        if let Some((test, mask)) = runtime {
                            if target <= offset {
                                return Err(error("a run-time branch requires a forward target"));
                            }
                            runtime_branches.push(offset);
                            if pending_load.is_some() || pending_ds_return.is_some() {
                                return Err(error(
                                    "a runtime branch requires no outstanding memory-load return",
                                ));
                            }
                            if scalar_load_pending(&scalars) {
                                return Err(error(
                                    "a runtime branch requires no outstanding scalar load",
                                ));
                            }
                            region = Some(Region {
                                end: target,
                                test,
                                mask,
                                before: registers,
                                fallthrough: None,
                            });
                            (None, Op::RuntimeBranch { test, mask, target })
                        } else {
                            let taken = match op {
                                SoppControlOp::Branch => true,
                                SoppControlOp::BranchSccZero => scc.known("conditional branch reads uninitialized SCC").map_err(error)? == scc1,
                                SoppControlOp::BranchVccZero => {
                                    let ScalarValue::Known(bits) = scalars[VCC_LO] else {
                                        return Err(error(
                                            "conditional branch reads uninitialized VCC_LO",
                                        ));
                                    };
                                    if vccnz { bits != 0 } else { bits == 0 }
                                }
                                SoppControlOp::BranchExecZero => exec == 0,
                                SoppControlOp::BranchExecNonzero => exec != 0,
                                SoppControlOp::WaitLoad | SoppControlOp::EndProgram => {
                                    unreachable!()
                                }
                                SoppControlOp::Barrier => {
                                    return Err(error("misclassified threadgroup barrier"));
                                }
                            };
                            if taken {
                                // A compile-time branch jumps to a decoded boundary.
                                // Backward loop edges cannot enclose a run-time region.
                                if target <= offset
                                    && (region.is_some()
                                        || runtime_branches
                                            .iter()
                                            .any(|branch| (target..=offset).contains(branch)))
                                {
                                    return Err(error(
                                        "a loop body may not contain a run-time branch region",
                                    ));
                                }
                                pc = decoded
                                    .binary_search_by_key(&target, |instruction| instruction.offset)
                                    .map_err(|_| {
                                        error("branch target must be an instruction boundary")
                                    })?;
                            }
                            (None, Op::ScalarBranch { target, taken })
                        }
                    }
                }
            }
            vcc_vop3 @ (Instruction::VectorCndmaskVop3 { .. }
            | Instruction::VectorCarryVop3 { .. }) => {
                let (op, dst, src0, src1) = match vcc_vop3 {
                    Instruction::VectorCndmaskVop3 {
                        op,
                        dst,
                        src0,
                        src1,
                        cond,
                    } => {
                        // Wave path: only VGPR cndmask sources with a vcc_lo
                        // condition are modeled here; scalar/immediate
                        // sources and scalar-pair conditions are refused
                        // rather than miscompiled (the graphics lifter
                        // handles them).
                        if cond != xenora_decoder::CndmaskCondition::VccLo {
                            return Err(error("wave cndmask scalar-pair condition not modeled"));
                        }
                        let reg = |s: VectorSource| match s {
                            VectorSource::Register(r) => Ok(r),
                            _ => Err(error("wave cndmask requires VGPR sources")),
                        };
                        (op.base(), dst, reg(src0)?, reg(src1)?)
                    }
                    Instruction::VectorCarryVop3 {
                        op,
                        dst,
                        src0,
                        src1,
                        ..
                    } => (op.base(), dst, src0, src1),
                    _ => unreachable!("only explicit-mask VOP3 forms reach this arm"),
                };
                let src0 = read(src0)?;
                let src1 = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (src1, src0)
                } else {
                    (src0, src1)
                };
                let VectorLowering::Vcc(primitive) = op.lowering() else {
                    unreachable!("explicit-mask VOP3 forms reuse VCC lowering")
                };
                let mask = match (lane_vcc, scalars[VCC_LO]) {
                    (Some(mask), _) => mask,
                    (None, ScalarValue::Known(bits)) => {
                        constant(&mut operations, &mut facts, offset, bits)
                    }
                    (None, _) => {
                        return Err(error("explicit-mask vector ALU reads uninitialized VCC_LO"));
                    }
                };
                if op.writes_vcc() {
                    if ds_seen {
                        return Err(error(
                            "vector carry after data-share memory is outside the bounded subset",
                        ));
                    }
                    let flag = Value(operations.len());
                    operations.push((
                        offset,
                        Op::VccArithmetic {
                            primitive,
                            left,
                            right,
                            mask,
                            flag: true,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    lane_vcc = Some(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::CarryMask {
                            flag,
                            exec,
                            exec_runtime,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                    scalars[VCC_LO] = ScalarValue::Uninitialized;
                    scalars[VCC_HI] = ScalarValue::Uninitialized;
                }
                (
                    Some(dst),
                    Op::VccArithmetic {
                        primitive,
                        left,
                        right,
                        mask,
                        flag: false,
                    },
                )
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let src0 = read_vector(src0, &mut operations, &mut facts)?;
                let src1 = read(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (src1, src0)
                } else {
                    (src0, src1)
                };
                match op.lowering() {
                    VectorLowering::Binary(binary) if binary.is_accumulator() => {
                        let accumulator = read(dst)?;
                        (
                            Some(dst),
                            Op::Ternary(VectorTernary::FmaF16, left, right, accumulator),
                        )
                    }
                    VectorLowering::Binary(binary) => {
                        (Some(dst), Op::Binary(Binary::Vector(binary), left, right))
                    }
                    VectorLowering::Vcc(primitive) => {
                        let mask = match (lane_vcc, scalars[VCC_LO]) {
                            (Some(mask), _) => mask,
                            (None, ScalarValue::Known(bits)) => {
                                constant(&mut operations, &mut facts, offset, bits)
                            }
                            (None, _) => {
                                return Err(error("vector ALU reads uninitialized VCC_LO"));
                            }
                        };
                        if op.writes_vcc() {
                            if ds_seen {
                                return Err(error(
                                    "vector carry after data-share memory is outside the bounded subset",
                                ));
                            }
                            let flag = Value(operations.len());
                            operations.push((
                                offset,
                                Op::VccArithmetic {
                                    primitive,
                                    left,
                                    right,
                                    mask,
                                    flag: true,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            lane_vcc = Some(Value(operations.len()));
                            operations.push((
                                offset,
                                Op::CarryMask {
                                    flag,
                                    exec,
                                    exec_runtime,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            scalars[VCC_LO] = ScalarValue::Uninitialized;
                            scalars[VCC_HI] = ScalarValue::Uninitialized;
                        }
                        (
                            Some(dst),
                            Op::VccArithmetic {
                                primitive,
                                left,
                                right,
                                mask,
                                flag: false,
                            },
                        )
                    }
                }
            }
            Instruction::VectorUnary { op, dst, src } => {
                let source = read_vector(src, &mut operations, &mut facts)?;
                (Some(dst), Op::Unary(op.lowering(), source))
            }
            Instruction::VectorSwap { dst, src, .. } => {
                // Guide 12.8: capture both old values before updating either VGPR.
                // read() also rejects v0 and registers with outstanding loads.
                let old_dst = read(dst)?;
                let old_src = read(src)?;
                if dst != src {
                    registers[usize::from(dst)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        old_src,
                        Some(old_dst),
                    )?);
                    registers[usize::from(src)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        old_dst,
                        Some(old_src),
                    )?);
                }
                continue;
            }
            Instruction::ImageGetResInfo {
                dst, coord, dmask, ..
            } => {
                if dmask != 0xf {
                    return Err(error(
                        "resource-information queries require dmask:0xf in the bounded contract",
                    ));
                }
                let first_slot = usize::from(dst);
                if first_slot + 4 > registers.len() {
                    return Err(error(
                        "resource-information destination span exceeds the register file",
                    ));
                }
                if scalar_load_pending(&scalars) {
                    return Err(error(
                        "resource-information query before the scalar descriptor load wait",
                    ));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let mip = read(coord)?;
                for component in 0..4u8 {
                    let slot = first_slot + usize::from(component);
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let query = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((offset, Op::ImageGetResInfo { mip, component }));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        query,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::ImageStore {
                data, coord, dmask, ..
            }
            | Instruction::ImageStoreMip {
                data, coord, dmask, ..
            } => {
                if scalar_load_pending(&scalars) {
                    return Err(error("image store before the scalar descriptor load wait"));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_mip =
                    matches!(instruction.instruction, Instruction::ImageStoreMip { .. });
                let x = read(coord)?;
                let y = read(coord + 1)?;
                let mip = if explicit_mip {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0));
                    operations.push((offset, Op::Constant(0)));
                    zero
                };
                let mut components = [x; 4];
                let mut slot = data;
                for (component, output) in components.iter_mut().enumerate() {
                    if dmask & (1u8 << component) == 0 {
                        continue;
                    }
                    *output = read(slot)?;
                    slot += 1;
                }
                facts.push(KnownBits::UNKNOWN);
                operations.push((
                    offset,
                    Op::ImageStore {
                        x,
                        y,
                        mip,
                        components,
                        dmask,
                        explicit_mip,
                        exec,
                    },
                ));
                image_store_pending = true;
                continue;
            }
            Instruction::ImageLoad {
                dst, coord, dmask, ..
            }
            | Instruction::ImageLoadMip {
                dst, coord, dmask, ..
            } => {
                // PHOENIX_V70_DIM5_ARRAY: the wave/lib lifter has no
                // texture-array form yet; the graphics lifter executes
                // DIM5 loads. Reject precisely instead of misreading the
                // array index as a mip level.
                if matches!(instruction.instruction, Instruction::ImageLoad { array_coord: Some(_), .. }) {
                    return Err(error("DIM5 2D-array image_load is outside the wave lifter subset"));
                }
                if image_store_pending {
                    return Err(error("image load before the typed-store wait"));
                }
                let first_slot = usize::from(dst);
                let end_slot = first_slot + dmask.count_ones() as usize;
                if end_slot > registers.len() {
                    return Err(error(
                        "image load destination span exceeds the register file",
                    ));
                }
                if scalar_load_pending(&scalars) {
                    return Err(error("image load before the scalar descriptor load wait"));
                }
                verify_load_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_mip =
                    matches!(instruction.instruction, Instruction::ImageLoadMip { .. });
                let x = read(coord)?;
                let y = read(coord + 1)?;
                let mip = if explicit_mip {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0));
                    operations.push((offset, Op::Constant(0)));
                    zero
                };
                let components = (0..4u8).filter(|&component| dmask & (1 << component) != 0);
                for (slot, component) in (first_slot..end_slot).zip(components) {
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let load = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        Op::ImageLoad {
                            x,
                            y,
                            mip,
                            component,
                            explicit_mip,
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        load,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::ImageSampleLz {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleL {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleB {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleD {
                dst, coord, dmask, ..
            }
            | Instruction::ImageGather4 {
                dst, coord, dmask, ..
            } => {
                let first_slot = usize::from(dst);
                let gather4 = matches!(instruction.instruction, Instruction::ImageGather4 { .. });
                let end_slot = first_slot
                    + if gather4 {
                        4
                    } else {
                        dmask.count_ones() as usize
                    };
                if end_slot > registers.len() {
                    return Err(error(
                        "image sample destination span exceeds the register file",
                    ));
                }
                // The synthetic binding (resource s[8:15] -> texture(0), sampler
                // s[16:19] -> sampler(0)) was already checked in the verify loop.
                // The descriptors must be the three s_buffer_load_dwordx4 words
                // of the synthetic input, with no later writes before the sample.
                if scalar_load_pending(&scalars) {
                    return Err(error("image sample before the scalar descriptor load wait"));
                }
                verify_descriptor_provenance(&descriptor_origin, offset)?;
                let explicit_lod = matches!(
                    instruction.instruction,
                    Instruction::ImageSampleL { .. } | Instruction::ImageSampleB { .. }
                );
                let biased = matches!(instruction.instruction, Instruction::ImageSampleB { .. });
                let derivative =
                    matches!(instruction.instruction, Instruction::ImageSampleD { .. });
                let (u, v) = if biased {
                    (read(coord + 1)?, read(coord + 2)?)
                } else if derivative {
                    (read(coord + 4)?, read(coord + 5)?)
                } else {
                    (read(coord)?, read(coord + 1)?)
                };
                let derivatives = if derivative {
                    Some((
                        read(coord)?,
                        read(coord + 1)?,
                        read(coord + 2)?,
                        read(coord + 3)?,
                    ))
                } else {
                    None
                };
                let lod = if explicit_lod {
                    if biased {
                        read(coord)?
                    } else {
                        read(coord + 2)?
                    }
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0.0f32.to_bits()));
                    operations.push((offset, Op::Constant(0.0f32.to_bits())));
                    zero
                };
                // Guide Table 41, printed page 69: DMASK bit 0 = red, bit 1 =
                // green, bit 2 = blue, bit 3 = alpha; selected components are
                // written to consecutive destination VGPRs in that order. A
                // gather has exactly one selected texture channel but always
                // writes its four footprint texels.
                let components: Vec<u8> = if gather4 {
                    vec![dmask.trailing_zeros() as u8]
                } else {
                    (0..4u8)
                        .filter(|&component| dmask & (1 << component) != 0)
                        .collect()
                };
                for (result_index, slot) in (first_slot..end_slot).enumerate() {
                    let component = if gather4 {
                        components[0]
                    } else {
                        components[result_index]
                    };
                    if slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_contains(pending_ds_return, slot)
                    {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let sample = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        if gather4 {
                            Op::Gather4 {
                                u,
                                v,
                                component,
                                gather_index: result_index as u8,
                                exec,
                            }
                        } else if let Some((dudx, dvdx, dudy, dvdy)) = derivatives {
                            Op::SampleD {
                                dudx,
                                dvdx,
                                dudy,
                                dvdy,
                                u,
                                v,
                                component,
                                exec,
                            }
                        } else {
                            Op::Sample {
                                u,
                                v,
                                lod,
                                component,
                                explicit_lod,
                                biased,
                                exec,
                            }
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        exec_runtime,
                        sample,
                        registers[slot],
                    )?);
                }
                continue;
            }
            Instruction::DataShareWrite {
                addr,
                data0,
                offset: immediate,
            }
            | Instruction::DataShareWriteNarrow {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareWriteD16High {
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                let address = read(addr)?;
                let mut value = read(data0)?;
                let width = match instruction.instruction {
                    Instruction::DataShareWriteNarrow { width, .. } => Some(width),
                    Instruction::DataShareWriteD16High { width, .. } => {
                        let shift = constant(&mut operations, &mut facts, offset, 16);
                        let shifted = Value(operations.len());
                        operations.push((
                            offset,
                            Op::Binary(Binary::Vector(VectorBinary::ShiftRight), value, shift),
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        value = shifted;
                        Some(width)
                    }
                    _ => None,
                };
                match width {
                    None => {
                        verify_ds_address(&facts, address, &[u32::from(immediate)])
                            .map_err(error)?;
                    }
                    Some(w) => {
                        let bytes = match w {
                            DataShareWriteWidth::Byte => 1u64,
                            DataShareWriteWidth::Halfword => 2u64,
                        };
                        verify_ds_subword_address(facts[address.0], immediate, bytes)
                            .map_err(error)?;
                    }
                }
                ds_seen = true;
                (
                    None,
                    Op::DsWrite {
                        address,
                        value,
                        offset: immediate,
                        width,
                    },
                )
            }
            Instruction::DataShareWriteAddTid {
                data0,
                offset: immediate,
            } => {
                let base = ds_addtid_offset(scalars[M0], immediate).map_err(error)?;
                let value = read(data0)?;
                let address = *addtid_address.get_or_insert_with(|| {
                    ds_addtid_lane_address(&mut operations, &mut facts, offset)
                });
                ds_seen = true;
                (
                    None,
                    Op::DsWrite {
                        address,
                        value,
                        offset: base,
                        width: None,
                    },
                )
            }
            Instruction::DataShareWriteWide { addr, data0, .. }
            | Instruction::DataShareWrite2Wide { addr, data0, .. } => {
                let address = read(addr)?;
                let (first, count, second) = match instruction.instruction {
                    Instruction::DataShareWriteWide { offset, width, .. } => {
                        (u32::from(offset), width.dwords(), None)
                    }
                    Instruction::DataShareWrite2Wide {
                        data1,
                        offset0,
                        offset1,
                        stride,
                        ..
                    } => (
                        stride.qword_byte_offset(offset0),
                        2,
                        (offset0 != offset1).then_some((data1, stride.qword_byte_offset(offset1))),
                    ),
                    _ => unreachable!("only wide LDS writes reach this branch"),
                };
                for (data, base) in std::iter::once((data0, first)).chain(second) {
                    // Each preceding component has the last component's alignment and
                    // a smaller offset. The proof also makes the u16 conversion safe.
                    verify_ds_address(&facts, address, &[base + 4 * (u32::from(count) - 1)])
                        .map_err(error)?;
                    for component in 0..count {
                        let value = read(data + component)?;
                        operations.push((
                            offset,
                            Op::DsWrite {
                                address,
                                value,
                                offset: base as u16 + 4 * u16::from(component),
                                width: None,
                            },
                        ));
                        facts.push(KnownBits::UNKNOWN);
                    }
                }
                ds_seen = true;
                continue;
            }
            Instruction::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                stride,
            } => {
                let byte_offsets =
                    [offset0, offset1].map(|offset| u32::from(stride.byte_offset(offset)));
                let address = read(addr)?;
                let first = read(data0)?;
                let second = if offset0 == offset1 {
                    first
                } else {
                    read(data1)?
                };
                verify_ds_address(&facts, address, &byte_offsets).map_err(error)?;
                ds_seen = true;
                (
                    None,
                    Op::DsWrite2 {
                        address,
                        first,
                        second,
                        offset0,
                        offset1,
                        stride,
                    },
                )
            }
            Instruction::DataShareAtomicAdd {
                addr,
                data0,
                offset: immediate,
            }
            | Instruction::DataShareAtomicAddReturn {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicAddF32 {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicBitwise {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicMinMax {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicArithmetic {
                addr,
                data0,
                offset: immediate,
                ..
            }
            | Instruction::DataShareAtomicExchange {
                addr,
                data0,
                offset: immediate,
                ..
            } => {
                let (kind, destination) = match instruction.instruction {
                    Instruction::DataShareAtomicAddReturn { dst, .. } => {
                        (DsAtomicKind::Add, Some(dst))
                    }
                    Instruction::DataShareAtomicAddF32 { dst, .. } => (DsAtomicKind::AddF32, dst),
                    Instruction::DataShareAtomicBitwise { op, dst, .. } => {
                        (DsAtomicKind::Bitwise(op), dst)
                    }
                    Instruction::DataShareAtomicMinMax { op, dst, .. } => {
                        (DsAtomicKind::MinMax(op), dst)
                    }
                    Instruction::DataShareAtomicArithmetic { op, dst, .. } => {
                        (DsAtomicKind::Arithmetic(op), dst)
                    }
                    Instruction::DataShareAtomicExchange { op, dst, data1, .. } => (
                        DsAtomicKind::Exchange(op, data1.map(&read).transpose()?),
                        dst,
                    ),
                    _ => (DsAtomicKind::Add, None),
                };
                let slot = destination.map(usize::from);
                if let Some(slot) = slot
                    && (slot == 0
                        || pending_load.as_ref().is_some_and(|writes| {
                            writes.iter().any(|(register, _)| *register == slot)
                        })
                        || pending_ds_return.is_some())
                {
                    return Err(error(
                        "data-share atomic writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let value = read(data0)?;
                verify_ds_address(&facts, address, &[u32::from(immediate)]).map_err(error)?;
                ds_seen = true;
                let atomic = Op::DsAtomic {
                    kind,
                    address,
                    value,
                    offset: immediate,
                    returns: slot.is_some(),
                };
                if let Some(slot) = slot {
                    let old = Value(operations.len());
                    operations.push((offset, atomic));
                    facts.push(KnownBits::UNKNOWN);
                    registers[slot] = None;
                    pending_ds_return = Some((slot, [Some(old), None, None, None]));
                    continue;
                }
                (None, atomic)
            }
            Instruction::Barrier => {
                ds_seen = true;
                (None, Op::DsBarrier)
            }
            Instruction::DataSharePermute { dst, .. }
            | Instruction::DataShareSwizzle { dst, .. } => {
                if exec_runtime.is_some() {
                    return Err(error(
                        "DS lane permutation requires a static Wave32 EXEC mask",
                    ));
                }
                let slot = usize::from(dst);
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                {
                    return Err(error(
                        "data-share permutation writes the index register or overlaps an outstanding return",
                    ));
                }
                let (selection, source) = match instruction.instruction {
                    Instruction::DataSharePermute {
                        addr,
                        data0,
                        offset: byte_offset,
                        scatter,
                        ..
                    } => (
                        DsLaneSelection::Indexed {
                            address: read(addr)?,
                            byte_offset,
                            scatter,
                        },
                        data0,
                    ),
                    Instruction::DataShareSwizzle { data, pattern, .. } => {
                        (DsLaneSelection::Swizzle(pattern), data)
                    }
                    _ => unreachable!(),
                };
                let data = read(source)?;
                let previous = (exec != u32::MAX).then(|| read(dst)).transpose()?;
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::DsPermute {
                        selection,
                        data,
                        previous,
                        exec,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                registers[slot] = None;
                pending_ds_return = Some((slot, [Some(value), None, None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareRead {
                dst,
                offset: immediate,
                ..
            }
            | Instruction::DataShareReadNarrow {
                dst,
                offset: immediate,
                ..
            }
            | Instruction::DataShareReadAddTid {
                dst,
                offset: immediate,
            }
            | Instruction::DataShareReadD16 {
                dst,
                offset: immediate,
                ..
            } => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_load
                        .as_ref()
                        .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                    || pending_ds_return.is_some()
                {
                    return Err(error(
                        "data-share read writes the index register or overlaps an outstanding return",
                    ));
                }
                let (address, immediate, read_width) = match instruction.instruction {
                    Instruction::DataShareReadAddTid { .. } => {
                        let base = ds_addtid_offset(scalars[M0], immediate).map_err(error)?;
                        let address = *addtid_address.get_or_insert_with(|| {
                            ds_addtid_lane_address(&mut operations, &mut facts, offset)
                        });
                        (address, base, None)
                    }
                    Instruction::DataShareReadNarrow { addr, width, .. } => {
                        let address = read(addr)?;
                        verify_ds_narrow_address(facts[address.0], immediate, width)
                            .map_err(error)?;
                        (address, immediate, Some(width))
                    }
                    Instruction::DataShareReadD16 { addr, width, .. } => {
                        let address = read(addr)?;
                        let width = width.into();
                        verify_ds_narrow_address(facts[address.0], immediate, width)
                            .map_err(error)?;
                        (address, immediate, Some(width))
                    }
                    Instruction::DataShareRead { addr, .. } => {
                        let address = read(addr)?;
                        verify_ds_address(&facts, address, &[u32::from(immediate)])
                            .map_err(error)?;
                        (address, immediate, None)
                    }
                    _ => unreachable!(),
                };
                let value = Value(operations.len());
                operations.push((
                    offset,
                    Op::DsRead {
                        address,
                        offset: immediate,
                        second: false,
                        width: read_width,
                    },
                ));
                facts.push(KnownBits::UNKNOWN);
                let value = if let Instruction::DataShareReadD16 { high, .. } =
                    instruction.instruction
                {
                    // Read the previous VDST before retiring it, also when VDST aliases ADDR.
                    let previous = read(dst)?;
                    merge_ds_halfword(&mut operations, &mut facts, offset, previous, value, high)
                } else {
                    value
                };
                registers[slot] = None;
                pending_ds_return = Some((slot, [Some(value), None, None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareReadWide { dst, addr, .. }
            | Instruction::DataShareRead2Wide { dst, addr, .. } => {
                let (offsets, read_count, duplicate_pair) = match instruction.instruction {
                    Instruction::DataShareReadWide { offset, width, .. } => (
                        [0, 4, 8, 12].map(|component| u32::from(offset) + component),
                        usize::from(width.dwords()),
                        false,
                    ),
                    Instruction::DataShareRead2Wide {
                        offset0,
                        offset1,
                        stride,
                        ..
                    } => {
                        let first = stride.qword_byte_offset(offset0);
                        let second = stride.qword_byte_offset(offset1);
                        let duplicate = offset0 == offset1;
                        (
                            [first, first + 4, second, second + 4],
                            if duplicate { 2 } else { 4 },
                            duplicate,
                        )
                    }
                    _ => unreachable!("only wide LDS reads reach this branch"),
                };
                let slot = usize::from(dst);
                let slots = slot..slot + if duplicate_pair { 4 } else { read_count };
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load.as_ref().is_some_and(|writes| {
                        writes.iter().any(|(register, _)| slots.contains(register))
                    })
                {
                    return Err(error(
                        "wide data-share read writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let offsets = &offsets[..read_count];
                verify_ds_address(&facts, address, offsets).map_err(error)?;
                let mut values = [None; 4];
                for (result, &byte_offset) in values.iter_mut().zip(offsets) {
                    *result = Some(Value(operations.len()));
                    operations.push((
                        offset,
                        Op::DsRead {
                            address,
                            offset: byte_offset as u16,
                            second: false,
                            width: None,
                        },
                    ));
                    facts.push(KnownBits::UNKNOWN);
                }
                if duplicate_pair {
                    // One qword snapshot supplies both destination pairs for equal offsets.
                    let [low, high, _, _] = values;
                    values = [low, high, low, high];
                }
                registers[slots].fill(None);
                pending_ds_return = Some((slot, values));
                ds_seen = true;
                continue;
            }
            Instruction::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                stride,
            }
            | Instruction::DataShareAtomicExchange2 {
                dst,
                addr,
                offset0,
                offset1,
                stride,
                ..
            } => {
                let slot = usize::from(dst);
                if dst == 0
                    || pending_ds_return.is_some()
                    || pending_load.as_ref().is_some_and(|writes| {
                        writes
                            .iter()
                            .any(|(register, _)| *register == slot || *register == slot + 1)
                    })
                {
                    return Err(error(
                        "data-share pair writes the index register or overlaps an outstanding return",
                    ));
                }
                let address = read(addr)?;
                let [first_offset, second_offset] =
                    [offset0, offset1].map(|offset| stride.byte_offset(offset));
                verify_ds_address(
                    &facts,
                    address,
                    &[u32::from(first_offset), u32::from(second_offset)],
                )
                .map_err(error)?;
                let first = Value(operations.len());
                let second = match instruction.instruction {
                    Instruction::DataShareAtomicExchange2 { data0, data1, .. } => {
                        if first_offset == second_offset {
                            return Err(error("data-share exchange requires distinct addresses"));
                        }
                        // Both inputs are read before clearing either destination, including when
                        // VDST aliases an input. Both old words become available at the same wait.
                        let [data0, data1] = [read(data0)?, read(data1)?];
                        for (value, immediate) in [(data0, first_offset), (data1, second_offset)] {
                            operations.push((
                                offset,
                                Op::DsAtomic {
                                    kind: DsAtomicKind::Exchange(
                                        DataShareExchangeOp::Exchange,
                                        None,
                                    ),
                                    address,
                                    value,
                                    offset: immediate,
                                    returns: true,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                        }
                        Value(first.0 + 1)
                    }
                    _ => {
                        operations.push((
                            offset,
                            Op::DsRead {
                                address,
                                offset: first_offset,
                                second: false,
                                width: None,
                            },
                        ));
                        facts.push(KnownBits::UNKNOWN);
                        // Equal offsets issue one access (guide §10.4.3).
                        if first_offset == second_offset {
                            first
                        } else {
                            let second = Value(operations.len());
                            operations.push((
                                offset,
                                Op::DsRead {
                                    address,
                                    offset: second_offset,
                                    second: true,
                                    width: None,
                                },
                            ));
                            facts.push(KnownBits::UNKNOWN);
                            second
                        }
                    }
                };
                registers[slot] = None;
                registers[slot + 1] = None;
                pending_ds_return = Some((slot, [Some(first), Some(second), None, None]));
                ds_seen = true;
                continue;
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                return Err(error(
                    "graphics instruction is unsupported in a compute fixture",
                ));
            }
        };
        let value_bits = match operation {
            Op::Constant(bits) => KnownBits::constant(bits),
            Op::Binary(Binary::Vector(VectorBinary::And), left, right) => {
                facts[left.0].and(facts[right.0])
            }
            Op::Binary(Binary::Vector(VectorBinary::Or), left, right) => {
                facts[left.0].or(facts[right.0])
            }
            Op::Binary(Binary::Vector(VectorBinary::Xor), left, right) => {
                facts[left.0].xor(facts[right.0])
            }
            _ => KnownBits::UNKNOWN,
        };
        // Arms may push operand constants first, so the result is the next slot
        // now rather than `next`.
        let produced = Value(operations.len());
        let constant_affine = |value: Value| {
            facts[value.0].values.and_then(|values| {
                (values[0] == values[1]).then_some(AffineIndex::constant(values[0]))
            })
        };
        let operand_affine = |value: Value| {
            affine
                .get(&value.0)
                .copied()
                .or_else(|| constant_affine(value))
        };
        let produced_affine = match operation {
            Op::LaneIndex => Some(AffineIndex::lane()),
            Op::Constant(bits) => Some(AffineIndex::constant(bits)),
            Op::Binary(Binary::Vector(VectorBinary::Add), left, right) => operand_affine(left)
                .and_then(|left| operand_affine(right).and_then(|right| left.add(right))),
            Op::Binary(Binary::Vector(VectorBinary::ShiftLeft), left, right) => {
                let shift = constant_affine(right).map(|affine| affine.constant as u32);
                operand_affine(left).and_then(|left| shift.and_then(|shift| left.scale(shift)))
            }
            _ => None,
        };
        if let Some(value) = produced_affine {
            affine.insert(produced.0, value);
        }
        facts.push(value_bits);
        operations.push((offset, operation));
        if let Some(dest) = dest {
            let slot = usize::from(dest);
            if dest == 0
                || pending_load
                    .as_ref()
                    .is_some_and(|writes| writes.iter().any(|(register, _)| *register == slot))
                || pending_ds_contains(pending_ds_return, slot)
            {
                return Err(error(
                    "instruction writes the index register or replaces a pending load",
                ));
            }
            registers[slot] = Some(merge_lanes(
                &mut operations,
                &mut facts,
                offset,
                exec,
                exec_runtime,
                produced,
                registers[slot],
            )?);
        }
    }
    Err(CompileError::Verify {
        offset: code_len,
        reason: "missing program termination",
    })
}

/// Reuse the first equivalent pure vector unary or binary.
///
/// Equivalence is the operation plus its operand values in order. Constant
/// operands match by bit pattern, so two temps folded to the same `const.u32`
/// compare equal. That match only selects reuse: an op that is kept keeps
/// its own constant operands, so a shader with no repeat compiles unchanged.
/// Loads, stores, the constant definitions themselves, lane masks, merges,
/// branches and other mask-dependent or side-effecting ops are never
/// candidates. A reused definition stays at its index as `reuse.u32`.
fn eliminate_common_subexpressions(operations: &mut [(usize, Op)]) {
    let mut expr_alias = vec![None; operations.len()];
    let mut const_bits: HashMap<u32, usize> = HashMap::new();
    let mut seen: Vec<(PureExpr, usize)> = Vec::new();

    for index in 0..operations.len() {
        let current = operations[index].1;
        if let Op::Constant(bits) = current {
            const_bits.entry(bits).or_insert(index);
            continue;
        }
        let canonical = match current {
            Op::Unary(operator, source) => Op::Unary(
                operator,
                equivalent_value(&expr_alias, &const_bits, operations, source),
            ),
            Op::Binary(operator, left, right) => Op::Binary(
                operator,
                equivalent_value(&expr_alias, &const_bits, operations, left),
                equivalent_value(&expr_alias, &const_bits, operations, right),
            ),
            other => other,
        };
        let rewritten = map_uses(current, |value| reused_value(&expr_alias, value));
        if let Some(key) = pure_expr(canonical) {
            if let Some(&(_, first)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
                expr_alias[index] = Some(first);
                operations[index].1 = Op::Reuse(Value(first));
                continue;
            }
            seen.push((key, index));
        }
        operations[index].1 = rewritten;
    }
}

fn reused_value(expr_alias: &[Option<usize>], value: Value) -> Value {
    match expr_alias.get(value.0).and_then(|slot| *slot) {
        Some(index) => Value(index),
        None => value,
    }
}

/// SSA value to use when matching a pure expression. Follows a reuse edge, then
/// the earliest constant with the same bits.
fn equivalent_value(
    expr_alias: &[Option<usize>],
    const_bits: &HashMap<u32, usize>,
    operations: &[(usize, Op)],
    value: Value,
) -> Value {
    let root = reused_value(expr_alias, value);
    match operations.get(root.0).map(|(_, operation)| *operation) {
        Some(Op::Constant(bits)) => const_bits.get(&bits).copied().map(Value).unwrap_or(root),
        _ => root,
    }
}

fn map_uses(operation: Op, map: impl Fn(Value) -> Value) -> Op {
    match operation {
        Op::Load(_)
        | Op::LaneIndex
        | Op::DsLaneAddress
        | Op::Constant(_)
        | Op::ScalarBranch { .. } => operation,
        Op::BufferLoad { address, component } => Op::BufferLoad {
            address: map(address),
            component,
        },
        Op::BufferStore {
            address,
            value,
            component,
        } => Op::BufferStore {
            address: map(address),
            value: map(value),
            component,
        },
        Op::TypedBufferLoad {
            address,
            component,
            components,
        } => Op::TypedBufferLoad {
            address: map(address),
            component,
            components,
        },
        Op::TypedBufferStore {
            address,
            value,
            component,
            components,
        } => Op::TypedBufferStore {
            address: map(address),
            value: map(value),
            component,
            components,
        },
        Op::BufferAtomicAdd { address, value } => Op::BufferAtomicAdd {
            address: map(address),
            value: map(value),
        },
        Op::BufferAtomicCmpSwap {
            address,
            source,
            compare,
        } => Op::BufferAtomicCmpSwap {
            address: map(address),
            source: map(source),
            compare: map(compare),
        },
        Op::FlatLoad { offset, component } => Op::FlatLoad {
            offset: map(offset),
            component,
        },
        Op::FlatStore {
            offset,
            value,
            component,
        } => Op::FlatStore {
            offset: map(offset),
            value: map(value),
            component,
        },
        Op::ScratchLoad {
            offset,
            component,
            width_bytes,
            kind,
            imm,
        } => Op::ScratchLoad {
            offset: map(offset),
            component,
            width_bytes,
            kind,
            imm,
        },
        Op::ScratchStore {
            offset,
            value,
            component,
            width_bytes,
            kind,
            imm,
        } => Op::ScratchStore {
            offset: map(offset),
            value: map(value),
            component,
            width_bytes,
            kind,
            imm,
        },
        Op::ScalarLoad { word, old } => Op::ScalarLoad {
            word,
            old: map(old),
        },
        Op::Binary(operator, left, right) => Op::Binary(operator, map(left), map(right)),
        Op::Ternary(operator, first, second, third) => {
            Op::Ternary(operator, map(first), map(second), map(third))
        }
        Op::Unary(operator, source) => Op::Unary(operator, map(source)),
        Op::Packed {
            op,
            first,
            second,
            select,
        } => Op::Packed {
            op,
            first: map(first),
            second: map(second),
            select,
        },
        Op::PackedMad {
            op,
            first,
            second,
            third,
            select,
        } => Op::PackedMad {
            op,
            first: map(first),
            second: map(second),
            third: map(third),
            select,
        },
        Op::PackedDot(operator, first, second, third) => {
            Op::PackedDot(operator, map(first), map(second), map(third))
        }
        Op::PackedF16 {
            op,
            first,
            second,
            low_neg,
            high_neg,
            select,
        } => Op::PackedF16 {
            op,
            first: map(first),
            second: map(second),
            low_neg,
            high_neg,
            select,
        },
        Op::PackedF16Fma {
            op,
            first,
            second,
            third,
            low_neg,
            high_neg,
            select,
        } => Op::PackedF16Fma {
            op,
            first: map(first),
            second: map(second),
            third: map(third),
            low_neg,
            high_neg,
            select,
        },
        Op::MergeLanes {
            mask,
            active,
            inactive,
        } => Op::MergeLanes {
            mask,
            active: map(active),
            inactive: map(inactive),
        },
        Op::MergeRuntime {
            mask,
            active,
            inactive,
        } => Op::MergeRuntime {
            mask: map(mask),
            active: map(active),
            inactive: map(inactive),
        },
        Op::Store { value, width } => Op::Store {
            value: map(value),
            width,
        },
        Op::VccArithmetic {
            primitive,
            left,
            right,
            mask,
            flag,
        } => Op::VccArithmetic {
            primitive,
            left: map(left),
            right: map(right),
            mask: map(mask),
            flag,
        },
        Op::CarryMask {
            flag,
            exec,
            exec_runtime,
        } => Op::CarryMask {
            flag: map(flag),
            exec,
            exec_runtime: exec_runtime.map(&map),
        },
        Op::LaneMask {
            op,
            name,
            sdst,
            src0,
            src1,
            high,
            abs,
            neg,
            exec,
            exec_runtime,
        } => Op::LaneMask {
            op,
            name,
            sdst,
            src0: map(src0),
            src1: map(src1),
            high: high.map(|(left, right)| (map(left), map(right))),
            abs,
            neg,
            exec,
            exec_runtime: exec_runtime.map(&map),
        },
        Op::RuntimeBranch { test, mask, target } => Op::RuntimeBranch {
            test,
            mask: map(mask),
            target,
        },
        Op::RuntimeElse { .. } => operation,
        Op::ScalarTest {
            relation,
            signed,
            left,
            right,
        } => Op::ScalarTest {
            relation,
            signed,
            left: map(left),
            right: map(right),
        },
        Op::ScalarTest64Eq {
            not_equal,
            left_lo,
            left_hi,
            right_lo,
            right_hi,
        } => Op::ScalarTest64Eq {
            not_equal,
            left_lo: map(left_lo),
            left_hi: map(left_hi),
            right_lo: map(right_lo),
            right_hi: map(right_hi),
        },
        Op::ScalarBitTest {
            expected,
            low,
            high,
            bit_index,
        } => Op::ScalarBitTest {
            expected,
            low: map(low),
            high: high.map(&map),
            bit_index: map(bit_index),
        },
        Op::JoinRuntime {
            test,
            mask,
            fallthrough,
            taken,
        } => Op::JoinRuntime {
            test,
            mask: map(mask),
            fallthrough: map(fallthrough),
            taken: map(taken),
        },
        Op::Reuse(source) => Op::Reuse(map(source)),
        Op::DsPermute {
            selection,
            data,
            previous,
            exec,
        } => Op::DsPermute {
            selection: match selection {
                DsLaneSelection::Indexed {
                    address,
                    byte_offset,
                    scatter,
                } => DsLaneSelection::Indexed {
                    address: map(address),
                    byte_offset,
                    scatter,
                },
                DsLaneSelection::Swizzle(_) => selection,
            },
            data: map(data),
            previous: previous.map(map),
            exec,
        },
        Op::DsWrite {
            address,
            value,
            offset,
            width,
        } => Op::DsWrite {
            address: map(address),
            value: map(value),
            offset,
            width,
        },
        Op::DsWrite2 {
            address,
            first,
            second,
            offset0,
            offset1,
            stride,
        } => Op::DsWrite2 {
            address: map(address),
            first: map(first),
            second: map(second),
            offset0,
            offset1,
            stride,
        },
        Op::DsRead {
            address,
            offset,
            second,
            width,
        } => Op::DsRead {
            address: map(address),
            offset,
            second,
            width,
        },
        Op::DsAtomic {
            kind,
            address,
            value,
            offset,
            returns,
        } => Op::DsAtomic {
            kind: match kind {
                DsAtomicKind::Exchange(op, second) => DsAtomicKind::Exchange(op, second.map(&map)),
                other => other,
            },
            address: map(address),
            value: map(value),
            offset,
            returns,
        },
        Op::DsBarrier => operation,
        Op::ImageLoad {
            x,
            y,
            mip,
            component,
            explicit_mip,
        } => Op::ImageLoad {
            x: map(x),
            y: map(y),
            mip: map(mip),
            component,
            explicit_mip,
        },
        Op::ImageGetResInfo { mip, component } => Op::ImageGetResInfo {
            mip: map(mip),
            component,
        },
        Op::ImageStoreBarrier => Op::ImageStoreBarrier,
        Op::ImageStore {
            x,
            y,
            mip,
            components,
            dmask,
            explicit_mip,
            exec,
        } => Op::ImageStore {
            x: map(x),
            y: map(y),
            mip: map(mip),
            components: components.map(&map),
            dmask,
            explicit_mip,
            exec,
        },
        Op::Sample {
            u,
            v,
            lod,
            component,
            explicit_lod,
            biased,
            exec,
        } => Op::Sample {
            u: map(u),
            v: map(v),
            lod: map(lod),
            component,
            explicit_lod,
            biased,
            exec,
        },
        Op::SampleD {
            dudx,
            dvdx,
            dudy,
            dvdy,
            u,
            v,
            component,
            exec,
        } => Op::SampleD {
            dudx: map(dudx),
            dvdx: map(dvdx),
            dudy: map(dudy),
            dvdy: map(dvdy),
            u: map(u),
            v: map(v),
            component,
            exec,
        },
        Op::Gather4 {
            u,
            v,
            component,
            gather_index,
            exec,
        } => Op::Gather4 {
            u: map(u),
            v: map(v),
            component,
            gather_index,
            exec,
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PureExpr {
    Unary(VectorUnary, usize),
    Binary(Binary, usize, usize),
}

fn pure_expr(operation: Op) -> Option<PureExpr> {
    match operation {
        Op::Unary(operator, source) => Some(PureExpr::Unary(operator, source.0)),
        Op::Binary(operator, left, right) => Some(PureExpr::Binary(operator, left.0, right.0)),
        _ => None,
    }
}

/// Replace pure constant expressions with `Op::Constant` in place.
///
/// Operands stay addressable by their original `Value` indices so later uses
/// need no rewrite. Side-effecting and mask-dependent ops are left unchanged.
fn fold_constant_ops(operations: &mut [(usize, Op)]) {
    for index in 0..operations.len() {
        let folded = match operations[index].1 {
            Op::Unary(operator, source) => {
                const_value(operations, source).and_then(|bits| eval_unary(operator, bits))
            }
            Op::Binary(operator, left, right) => {
                match (
                    const_value(operations, left),
                    const_value(operations, right),
                ) {
                    (Some(left), Some(right)) => eval_binary(operator, left, right),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(bits) = folded {
            operations[index].1 = Op::Constant(bits);
        }
    }
}

fn const_value(operations: &[(usize, Op)], value: Value) -> Option<u32> {
    match operations.get(value.0).map(|(_, operation)| *operation)? {
        Op::Constant(bits) => Some(bits),
        _ => None,
    }
}

/// MSL for a binary32 rounding form, on the register bits only: no Metal
/// float operation runs, so fast math, subnormal flushing and NaN
/// canonicalization cannot change the result. A magnitude of at least 2^23
/// (including infinities and NaNs) is already integral and passes through;
/// below 1.0 the result is a signed zero or one; otherwise the `m` fraction
/// bits are cleared and, when rounding away from zero, one unit is added to the
/// magnitude (a carry into the exponent is the next binade).
fn float_rounding_expression(op: VectorUnary, src: &str) -> String {
    let magnitude = format!("({src} & 0x7fffffffu)");
    let sign = format!("({src} & 0x80000000u)");
    let fraction = format!("(0x007fffffu >> (((({src} >> 23u) & 0xffu) - 127u) & 31u))");
    let below_one = match op {
        VectorUnary::TruncateF32 => sign.clone(),
        VectorUnary::FloorF32 => format!("({src} > 0x80000000u ? 0xbf800000u : {sign})"),
        VectorUnary::CeilingF32 => {
            format!("(({src} != 0u && {src} < 0x80000000u) ? 0x3f800000u : {sign})")
        }
        VectorUnary::RoundNearestEvenF32 => {
            format!("({magnitude} > 0x3f000000u ? ({sign} | 0x3f800000u) : {sign})")
        }
        VectorUnary::ConvertRpiF32ToI32 => format!(
            "(({magnitude} > 0x3f000000u || ({magnitude} == 0x3f000000u && {sign} == 0u)) ? ({sign} | 0x3f800000u) : {sign})"
        ),
        _ => unreachable!("not a binary32 rounding form"),
    };
    let whole = format!("({src} & ~{fraction})");
    if op == VectorUnary::TruncateF32 {
        return format!(
            "{magnitude} >= 0x4b000000u ? {src} : {magnitude} < 0x3f800000u ? {below_one} : {whole}"
        );
    }
    let frac = format!("({src} & {fraction})");
    let unit = format!("({fraction} + 1u)");
    let away = match op {
        VectorUnary::FloorF32 => format!("({frac} != 0u && {sign} != 0u)"),
        VectorUnary::CeilingF32 => format!("({frac} != 0u && {sign} == 0u)"),
        VectorUnary::RoundNearestEvenF32 => format!(
            "({frac} > ({unit} >> 1u) || ({frac} == ({unit} >> 1u) && ({src} & {unit}) != 0u))"
        ),
        VectorUnary::ConvertRpiF32ToI32 => {
            format!("({frac} > ({unit} >> 1u) || ({frac} == ({unit} >> 1u) && {sign} == 0u))")
        }
        _ => unreachable!("not a binary32 rounding form"),
    };
    format!(
        "{magnitude} >= 0x4b000000u ? {src} : {magnitude} < 0x3f800000u ? {below_one} : ({whole} + ({away} ? {unit} : 0u))"
    )
}

/// MSL for an integer to binary32 conversion, on the register bits only, as
/// for the rounding forms: no Metal float conversion runs, so its rounding
/// mode and fast math cannot change a result. For a nonzero magnitude `m`
/// with its highest set bit `e`, below 2^24 the value is exact: the exponent
/// field `e + 126` plus `m` shifted so bit `e` lands on bit 23 (the implicit
/// one carries the exponent to `e + 127`). From 2^24 the `s = e - 23` low bits
/// are dropped and the kept part rounds to nearest, ties to even
/// (MODE.FP_ROUND[1:0] = 0, the pinned mode); a carry out of 24 bits moves
/// into the next binade. A signed source converts its magnitude (`0 - S0`
/// for a negative S0, which is also right for INT_MIN) and keeps the sign.
fn int_to_f32_expression(op: VectorUnary, src: &str) -> String {
    let (sign, magnitude) = match op {
        VectorUnary::ConvertI32ToF32 => (
            Some(format!("({src} & 0x80000000u)")),
            format!("(({src} & 0x80000000u) != 0u ? 0u - {src} : {src})"),
        ),
        VectorUnary::ConvertU32ToF32 => (None, src.to_owned()),
        VectorUnary::ConvertUbyte0ToF32 => (None, format!("({src} & 0xffu)")),
        VectorUnary::ConvertUbyte1ToF32 => (None, format!("(({src} >> 8u) & 0xffu)")),
        VectorUnary::ConvertUbyte2ToF32 => (None, format!("(({src} >> 16u) & 0xffu)")),
        VectorUnary::ConvertUbyte3ToF32 => (None, format!("({src} >> 24u)")),
        _ => unreachable!("not an integer to binary32 conversion"),
    };
    let m = magnitude;
    let e = format!("(31u - clz({m}))");
    let exponent = format!("(({e} + 126u) << 23u)");
    let exact = format!("({exponent} + ({m} << ((23u - {e}) & 31u)))");
    let converted = if matches!(
        op,
        VectorUnary::ConvertI32ToF32 | VectorUnary::ConvertU32ToF32
    ) {
        let s = format!("(({e} - 23u) & 31u)");
        let kept = format!("({m} >> {s})");
        let dropped = format!("({m} & ((1u << {s}) - 1u))");
        let half = format!("(1u << (({s} - 1u) & 31u))");
        let rounded = format!(
            "({exponent} + {kept} + (({dropped} > {half} || ({dropped} == {half} && ({kept} & 1u) != 0u)) ? 1u : 0u))"
        );
        format!("({m} == 0u ? 0u : {m} < 0x01000000u ? {exact} : {rounded})")
    } else {
        // A byte is below 2^8, so every result is exact.
        format!("({m} == 0u ? 0u : {exact})")
    };
    match sign {
        Some(sign) => format!("{sign} | {converted}"),
        None => converted,
    }
}

fn eval_unary(operator: VectorUnary, source: u32) -> Option<u32> {
    Some(match operator {
        // Not folded: constant sources still run the MSL above, so the
        // translator has one implementation of these forms.
        VectorUnary::TruncateF32
        | VectorUnary::CeilingF32
        | VectorUnary::RoundNearestEvenF32
        | VectorUnary::FloorF32
        | VectorUnary::ConvertI32ToF32
        | VectorUnary::ConvertU32ToF32
        | VectorUnary::ConvertUbyte0ToF32
        | VectorUnary::ConvertUbyte1ToF32
        | VectorUnary::ConvertUbyte2ToF32
        | VectorUnary::ConvertUbyte3ToF32
        | VectorUnary::ConvertF16ToF32
        | VectorUnary::ConvertF32ToF16
        | VectorUnary::ConvertU16ToF16
        | VectorUnary::ConvertI16ToF16
        | VectorUnary::ConvertF16ToU16
        | VectorUnary::ConvertF16ToI16
        | VectorUnary::ConvertF32ToU32
        | VectorUnary::ConvertF32ToI32
        | VectorUnary::ConvertRpiF32ToI32
        | VectorUnary::ConvertFlrF32ToI32
        | VectorUnary::ConvertI4ToF32
        | VectorUnary::TruncateF16
        | VectorUnary::FloorF16
        | VectorUnary::CeilingF16
        | VectorUnary::RoundNearestEvenF16
        | VectorUnary::SatPackU8I16
        | VectorUnary::FractF16
        | VectorUnary::FrexpMantF16
        | VectorUnary::FrexpExpI16F16
        | VectorUnary::FractF32
        | VectorUnary::FrexpMantF32
        | VectorUnary::FrexpExpI32F32 => return None,
        VectorUnary::Not => !source,
        VectorUnary::ReverseBits => source.reverse_bits(),
        VectorUnary::FindHighUnsigned => {
            if source == 0 {
                0xffff_ffff
            } else {
                source.leading_zeros()
            }
        }
        VectorUnary::FindLow => {
            if source == 0 {
                0xffff_ffff
            } else {
                source.trailing_zeros()
            }
        }
        VectorUnary::FindHighSigned => {
            if source == 0 || source == 0xffff_ffff {
                0xffff_ffff
            } else {
                (source ^ (0u32.wrapping_sub(source >> 31))).leading_zeros()
            }
        }
    })
}

fn eval_binary(operator: Binary, left: u32, right: u32) -> Option<u32> {
    match operator {
        // Binary32 results are not folded on the CPU: the MSL is the only
        // translator path for them.
        Binary::Vector(operation) if operation.is_float() || operation.is_f16() => None,
        Binary::Vector(operation) => Some(eval_vector_binary(operation, left, right)),
    }
}

fn eval_vector_binary(operation: VectorBinary, left: u32, right: u32) -> u32 {
    let i24 = |value: u32| ((value as i32) << 8) >> 8;
    let u24 = |value: u32| value & 0x00ff_ffff;
    match operation {
        VectorBinary::AddF16
        | VectorBinary::SubF16
        | VectorBinary::MulF16
        | VectorBinary::MinF16
        | VectorBinary::MaxF16
        | VectorBinary::FmacF16
        | VectorBinary::CvtPkrtzF16F32
        | VectorBinary::PackB32F16
        | VectorBinary::LdexpF16 => {
            unreachable!("binary16 operations are not constant-folded")
        }
        VectorBinary::Add => left.wrapping_add(right),
        VectorBinary::Sub => left.wrapping_sub(right),
        VectorBinary::Xnor => !(left ^ right),
        VectorBinary::MinSigned => (left as i32).min(right as i32) as u32,
        VectorBinary::MinUnsigned => left.min(right),
        VectorBinary::MaxSigned => (left as i32).max(right as i32) as u32,
        VectorBinary::MaxUnsigned => left.max(right),
        VectorBinary::Mul24Signed => (i24(left) as u32).wrapping_mul(i24(right) as u32),
        VectorBinary::Mul24Unsigned => u24(left).wrapping_mul(u24(right)),
        VectorBinary::MulHi24Signed => {
            ((i64::from(i24(left)) * i64::from(i24(right))) >> 32) as u32
        }
        VectorBinary::MulHi24Unsigned => {
            ((u64::from(u24(left)) * u64::from(u24(right))) >> 32) as u32
        }
        VectorBinary::MulUnsigned => left.wrapping_mul(right),
        VectorBinary::MulHiUnsigned => ((u64::from(left) * u64::from(right)) >> 32) as u32,
        VectorBinary::MulHiSigned => {
            ((i64::from(left as i32) * i64::from(right as i32)) >> 32) as u32
        }
        VectorBinary::And => left & right,
        VectorBinary::Or => left | right,
        VectorBinary::Xor => left ^ right,
        VectorBinary::ShiftLeft => left << (right & 31),
        VectorBinary::ShiftRight => left >> (right & 31),
        VectorBinary::ArithmeticShiftRight => ((left as i32) >> (right & 31)) as u32,
        VectorBinary::AddF32
        | VectorBinary::SubF32
        | VectorBinary::MulF32
        | VectorBinary::MulLegacyF32
        | VectorBinary::MinF32
        | VectorBinary::MaxF32 => unreachable!("binary32 operations are not folded"),
    }
}

/// Whether `slot` is a destination of the one outstanding returning DS instruction.
fn pending_ds_contains(pending: PendingDsReturn, slot: usize) -> bool {
    pending.is_some_and(|(first, values)| {
        slot.checked_sub(first)
            .and_then(|component| values.get(component))
            .is_some_and(Option::is_some)
    })
}

/// The ADDTID byte base must leave room for every Wave32 lane's complete dword.
fn ds_addtid_offset(m0: ScalarValue, immediate: u16) -> Result<u16, &'static str> {
    let ScalarValue::Known(m0) = m0 else {
        return Err("LDS ADDTID requires a statically known M0");
    };
    let m0_base = m0 & 0xffff;
    if !m0_base.is_multiple_of(4) {
        return Err("LDS ADDTID requires dword-aligned M0");
    }
    let base = m0_base + u32::from(immediate);
    if !base.is_multiple_of(4) {
        return Err("LDS ADDTID address is not dword-aligned");
    }
    if base + 32 * 4 > 1024 {
        return Err("LDS ADDTID exceeds the 1024-byte Wave32 allocation");
    }
    Ok(base as u16)
}

fn ds_addtid_lane_address(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
) -> Value {
    // Internal lane arithmetic does not expose v0 or select indexed output.
    let address = Value(operations.len());
    operations.push((offset, Op::DsLaneAddress));
    facts.push(KnownBits {
        zero: !124,
        ..KnownBits::UNKNOWN
    });
    address
}

/// Conservative static proof of the bounded LDS contract. `facts.zero` bits
/// are certainly zero; setting every other bit gives a safe maximum. Every
/// effective byte offset must keep the dword aligned and inside 1024 bytes.
fn verify_ds_address(
    facts: &[KnownBits],
    address: Value,
    offsets: &[u32],
) -> Result<(), &'static str> {
    let bits = facts[address.0];
    let maximum = u64::from(!bits.zero);
    if (bits.zero | bits.one) & 3 != 3
        || offsets
            .iter()
            .any(|offset| ((bits.one & 3) + (offset & 3)) & 3 != 0)
    {
        return Err("data-share address is not provably dword-aligned");
    }
    if offsets
        .iter()
        .any(|offset| maximum + u64::from(*offset) + 3 >= 1024)
    {
        return Err("data-share address is not provably inside the 1024-byte LDS allocation");
    }
    Ok(())
}

fn verify_ds_subword_address(bits: KnownBits, offset: u16, bytes: u64) -> Result<(), &'static str> {
    if bytes == 2 {
        let aligned = if offset & 1 == 0 {
            bits.zero & 1 != 0
        } else {
            bits.one & 1 != 0
        };
        if !aligned {
            return Err("data-share halfword address is not provably aligned");
        }
    }
    if u64::from(!bits.zero) + u64::from(offset) + bytes > 1024 {
        return Err("data-share address is not provably inside the 1024-byte LDS allocation");
    }
    Ok(())
}

fn verify_ds_narrow_address(
    bits: KnownBits,
    offset: u16,
    width: DataShareReadWidth,
) -> Result<(), &'static str> {
    let bytes = match width {
        DataShareReadWidth::U8 | DataShareReadWidth::I8 => 1u64,
        DataShareReadWidth::U16 | DataShareReadWidth::I16 => 2u64,
    };
    verify_ds_subword_address(bits, offset, bytes)
}

fn emit_ds_narrow_load(
    dest: Value,
    address: Value,
    offset: u16,
    width: DataShareReadWidth,
) -> String {
    let effective = if offset == 0 {
        format!("({address})")
    } else {
        format!("({address} + {offset}u)")
    };
    let index = ds_index_expression(&effective);
    let (mask, sign) = match width {
        DataShareReadWidth::U8 => (0xff, None),
        DataShareReadWidth::I8 => (0xff, Some(0x80)),
        DataShareReadWidth::U16 => (0xffff, None),
        DataShareReadWidth::I16 => (0xffff, Some(0x8000)),
    };
    let mut statement = format!(
        "uint {dest} = (atomic_load_explicit(&xenora_lds[{index}], memory_order_relaxed) >> (({effective} & 3u) * 8u)) & {mask:#x}u;"
    );
    if let Some(sign) = sign {
        write!(statement, " {dest} = ({dest} ^ {sign:#x}u) - {sign:#x}u;").unwrap();
    }
    statement
}

fn emit_ds_bitwise(op: DataShareBitwiseOp, index: &str, value: &str, dest: Option<&str>) -> String {
    let intrinsic = match op {
        DataShareBitwiseOp::And => "atomic_fetch_and_explicit",
        DataShareBitwiseOp::Or => "atomic_fetch_or_explicit",
        DataShareBitwiseOp::Xor => "atomic_fetch_xor_explicit",
    };
    let call = format!("{intrinsic}(&xenora_lds[{index}], {value}, memory_order_relaxed)");
    match dest {
        Some(dest) => format!("uint {dest} = {call};"),
        None => format!("{call};"),
    }
}

fn emit_ds_minmax(op: DataShareMinMaxOp, index: &str, value: &str, dest: Option<&str>) -> String {
    use DataShareMinMaxOp::{MaxI32, MaxU32, MinI32, MinU32};
    let comparison = match op {
        MinI32 => "<",
        MaxI32 => ">",
        MinU32 | MaxU32 => {
            let intrinsic = if op == MinU32 {
                "atomic_fetch_min_explicit"
            } else {
                "atomic_fetch_max_explicit"
            };
            let call = format!("{intrinsic}(&xenora_lds[{index}], {value}, memory_order_relaxed);");
            return match dest {
                Some(dest) => format!("uint {dest} = {call}"),
                None => call,
            };
        }
    };

    // Keep the storage atomic_uint when an LDS program mixes signed atomics
    // with unsigned word, byte or halfword accesses.
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint operand = {value};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   while (as_type<int>(operand) {comparison} as_type<int>(expected)) {{\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, operand, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_arith(
    op: DataShareArithmeticOp,
    index: &str,
    value: &str,
    dest: Option<&str>,
) -> String {
    let desired = match op {
        DataShareArithmeticOp::Sub => {
            let fetch = format!(
                "atomic_fetch_sub_explicit(&xenora_lds[{index}], {value}, memory_order_relaxed);"
            );
            return match dest {
                Some(dest) => format!("uint {dest} = {fetch}"),
                None => fetch,
            };
        }
        DataShareArithmeticOp::Rsub => "operand - expected",
        DataShareArithmeticOp::Inc => "expected >= operand ? 0u : expected + 1u",
        DataShareArithmeticOp::Dec => {
            "(expected == 0u || expected > operand) ? operand : expected - 1u"
        }
    };
    emit_ds_cas(index, value, desired, dest)
}

fn emit_ds_cas(index: &str, value: &str, desired: &str, dest: Option<&str>) -> String {
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint operand = {value};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   for (;;) {{\n\
         \x20       uint desired = {desired};\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_exchange(
    op: DataShareExchangeOp,
    index: &str,
    data0: &str,
    data1: Option<&str>,
    dest: Option<&str>,
) -> String {
    let float_condition;
    let (condition, desired) = match op {
        DataShareExchangeOp::MaskedOr => ("true", "(expected & ~first) | second"),
        DataShareExchangeOp::CompareStore => ("expected == first", "second"),
        DataShareExchangeOp::CompareStoreF32 => {
            float_condition = float_compare_expression(CompareRelation::Equal, "expected", "first");
            (float_condition.as_str(), "second")
        }
        DataShareExchangeOp::Exchange => {
            let fetch = format!(
                "atomic_exchange_explicit(&xenora_lds[{index}], {data0}, memory_order_relaxed);"
            );
            return match dest {
                Some(dest) => format!("uint {dest} = {fetch}"),
                None => fetch,
            };
        }
    };
    let data1 = data1.expect("MSKOR and CMPST have two data sources");
    let mut msl = String::new();
    if let Some(dest) = dest {
        writeln!(msl, "uint {dest};").unwrap();
    }
    write!(
        msl,
        "{{ threadgroup atomic_uint *target = &xenora_lds[{index}];\n\
         \x20   uint first = {data0};\n\
         \x20   uint second = {data1};\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   while ({condition}) {{\n\
         \x20       uint desired = {desired};\n\
         \x20       if (atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{ break; }}\n\
         \x20   }}\n"
    ).unwrap();
    if let Some(dest) = dest {
        writeln!(msl, "    {dest} = expected;").unwrap();
    }
    msl.push('}');
    msl
}

fn emit_ds_narrow_store(
    address: Value,
    value: Value,
    offset: u16,
    width: DataShareWriteWidth,
) -> String {
    let effective = format!("({address} + {offset}u)");
    let index = ds_index_expression("effective");
    let low_mask = match width {
        DataShareWriteWidth::Byte => "0xffu",
        DataShareWriteWidth::Halfword => "0xffffu",
    };

    format!(
        "{{\n\
         \x20   uint effective = uint({effective});\n\
         \x20   uint shift = ((effective & 3u) * 8u);\n\
         \x20   uint mask = {low_mask} << shift;\n\
         \x20   uint data = (uint({value}) & {low_mask}) << shift;\n\
         \x20   threadgroup atomic_uint* target = &xenora_lds[{index}];\n\
         \x20   uint expected = atomic_load_explicit(target, memory_order_relaxed);\n\
         \x20   uint desired = (expected & ~mask) | data;\n\
         \x20   while (!atomic_compare_exchange_weak_explicit(target, &expected, desired, memory_order_relaxed, memory_order_relaxed)) {{\n\
         \x20       desired = (expected & ~mask) | data;\n\
         \x20   }}\n\
         }}\n"
    )
}

/// A wave-uniform constant operand at `offset`.
fn constant(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    bits: u32,
) -> Value {
    let value = Value(operations.len());
    operations.push((offset, Op::Constant(bits)));
    facts.push(KnownBits::constant(bits));
    value
}

/// Assemble the returning word while the prior destination is still live.
fn merge_ds_halfword(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    previous: Value,
    loaded: Value,
    high: bool,
) -> Value {
    let (preserve_bits, operation, operand) = if high {
        (0x0000_ffff, VectorBinary::ShiftLeft, 16)
    } else {
        (0xffff_0000, VectorBinary::And, 0x0000_ffff)
    };
    let preserve = constant(operations, facts, offset, preserve_bits);
    let preserved = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(VectorBinary::And), previous, preserve),
    ));
    facts.push(facts[previous.0].and(facts[preserve.0]));

    let operand = constant(operations, facts, offset, operand);
    let updated = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(operation), loaded, operand),
    ));
    facts.push(KnownBits {
        zero: preserve_bits,
        ..KnownBits::UNKNOWN
    });

    let merged = Value(operations.len());
    operations.push((
        offset,
        Op::Binary(Binary::Vector(VectorBinary::Or), preserved, updated),
    ));
    facts.push(facts[preserved.0].or(facts[updated.0]));
    merged
}

/// Applies the VOP3 ABS then NEG input modifier to one binary32 source. The
/// bit operations are exact for every encoding, including NaN payloads.
fn float_source_modifier(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    source: Value,
    abs: bool,
    neg: bool,
) -> Value {
    let mut value = source;
    if abs {
        let mask = constant(operations, facts, offset, 0x7fff_ffff);
        let next = Value(operations.len());
        operations.push((
            offset,
            Op::Binary(Binary::Vector(VectorBinary::And), value, mask),
        ));
        facts.push(KnownBits::UNKNOWN);
        value = next;
    }
    if neg {
        let sign = constant(operations, facts, offset, 0x8000_0000);
        let next = Value(operations.len());
        operations.push((
            offset,
            Op::Binary(Binary::Vector(VectorBinary::Xor), value, sign),
        ));
        facts.push(KnownBits::UNKNOWN);
        value = next;
    }
    value
}

// Keeping a value for inactive lanes requires a previously initialized destination.
fn merge_lanes(
    operations: &mut Vec<(usize, Op)>,
    facts: &mut Vec<KnownBits>,
    offset: usize,
    mask: u32,
    runtime: Option<Value>,
    active: Value,
    inactive: Option<Value>,
) -> Result<Value, CompileError> {
    if runtime.is_none() && mask == u32::MAX {
        return Ok(active);
    }
    let inactive = inactive.ok_or(CompileError::Verify {
        offset,
        reason: "partial EXEC requires an initialized vector destination",
    })?;
    let next = Value(operations.len());
    if let Some(mask) = runtime {
        operations.push((
            offset,
            Op::MergeRuntime {
                mask,
                active,
                inactive,
            },
        ));
        facts.push(KnownBits {
            zero: facts[active.0].zero & facts[inactive.0].zero,
            one: facts[active.0].one & facts[inactive.0].one,
            values: None,
        });
        return Ok(next);
    }
    operations.push((
        offset,
        Op::MergeLanes {
            mask,
            active,
            inactive,
        },
    ));
    facts.push(KnownBits {
        zero: facts[active.0].zero & facts[inactive.0].zero,
        one: facts[active.0].one & facts[inactive.0].one,
        values: None,
    });
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::{
        KnownBits, Op, Value, VectorBinary, VectorUnary, eval_unary, eval_vector_binary,
        vector_expression,
    };

    #[test]
    fn refuses_dpp_even_when_exec_is_empty() {
        // LLVM gfx1030: s_mov_b32 exec_lo, 0; v_mov_b32_dpp v0, v1
        // quad_perm:[1,0,3,2] row_mask:0xf bank_mask:0xf; s_endpgm.
        let words = [0xbefe_0380_u32, 0x7e00_02fa, 0xff00_b101, 0xbf81_0000];
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert!(matches!(
            super::compile(super::Architecture::Gfx1030, &bytes),
            Err(super::CompileError::Verify {
                offset: 4,
                reason: "DPP-modified source is unsupported in MSL",
            })
        ));
    }

    /// Every foldable vector op must keep a matching MSL template and eval arm
    /// so the fold table cannot drift from emission. Match arms in
    /// `vector_expression` / `eval_vector_binary` / unary `expression` are
    /// exhaustive; this test calls both sides for each variant.
    #[test]
    fn every_foldable_vector_op_has_matching_msl_template() {
        for operation in [
            VectorBinary::Add,
            VectorBinary::Sub,
            VectorBinary::Xnor,
            VectorBinary::MinSigned,
            VectorBinary::MinUnsigned,
            VectorBinary::MaxSigned,
            VectorBinary::MaxUnsigned,
            VectorBinary::Mul24Signed,
            VectorBinary::Mul24Unsigned,
            VectorBinary::MulHi24Signed,
            VectorBinary::MulHi24Unsigned,
            VectorBinary::And,
            VectorBinary::Or,
            VectorBinary::Xor,
            VectorBinary::ShiftLeft,
            VectorBinary::ShiftRight,
            VectorBinary::ArithmeticShiftRight,
        ] {
            let expression = vector_expression(operation, "left", "right");
            assert!(
                !expression.is_empty(),
                "missing MSL template for {operation:?}"
            );
            let _ = eval_vector_binary(operation, 0x11, 0x22);
        }
        for operation in [
            VectorUnary::Not,
            VectorUnary::ReverseBits,
            VectorUnary::FindHighUnsigned,
            VectorUnary::FindLow,
            VectorUnary::FindHighSigned,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| v.to_string(), "", "");
            assert!(
                !expression.is_empty(),
                "missing MSL template for {operation:?}"
            );
            assert!(eval_unary(operation, 0x8000_0001).is_some());
        }
        for operation in [
            VectorUnary::TruncateF32,
            VectorUnary::CeilingF32,
            VectorUnary::RoundNearestEvenF32,
            VectorUnary::FloorF32,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| v.to_string(), "", "");
            assert!(!expression.contains("as_type"), "float op in {operation:?}");
            assert!(eval_unary(operation, 0x3fc0_0000).is_none());
        }
        for operation in [
            VectorUnary::ConvertI32ToF32,
            VectorUnary::ConvertU32ToF32,
            VectorUnary::ConvertUbyte0ToF32,
            VectorUnary::ConvertUbyte1ToF32,
            VectorUnary::ConvertUbyte2ToF32,
            VectorUnary::ConvertUbyte3ToF32,
        ] {
            let expression = Op::Unary(operation, Value(0)).expression(&|v| v.to_string(), "", "");
            assert!(!expression.contains("as_type"), "float op in {operation:?}");
            assert!(!expression.contains("float"), "float op in {operation:?}");
            assert!(eval_unary(operation, 0x0100_0001).is_none());
        }
    }

    #[test]
    fn propagates_known_bits_through_integer_operators() {
        let left = KnownBits::constant(0b1100);
        let right = KnownBits::constant(0b1010);
        let and = left.and(right);
        assert_eq!((and.zero, and.one), (!0b1000, 0b1000));
        let xor = left.xor(right);
        assert_eq!((xor.zero, xor.one), (!0b0110, 0b0110));
    }
}


// PHOENIX_COMPUTE_BATCH_V8: reuse the production bounded decoder. A successful
// decode proves instruction framing/branch targets, not GPU execution.
pub fn phoenix_v8_native_decode_census(
    bytes: &[u8],
) -> Result<(usize, usize), CompileError> {
    // PHOENIX_FIRST_LIGHT_V13: admit terminal code padding in native census only.
    let mut code=bytes;
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()) {code=&code[..code.len()-4];}
    if code.len()!=bytes.len() && !code.ends_with(&0xbf810000u32.to_le_bytes()) {code=bytes;}
    let decoded = decode_fixture(Architecture::Gfx1030, code)?;
    let branches = decoded.iter().filter(|i| i.branch_target().is_some()).count();
    Ok((decoded.len(), branches))
}

#[cfg(test)]
#[test]
fn phoenix_v8_native_decode_census_test() {
    assert_eq!(phoenix_v8_native_decode_census(&0xbf810000u32.to_le_bytes()).unwrap(), (1,0));
    assert!(phoenix_v8_native_decode_census(&[]).is_err());
    assert!(phoenix_v8_native_decode_census(&[0;3]).is_err());
}


#[cfg(test)]
#[test]
fn phoenix_v9_native_marker_and_padding() {
    let w=[0xd580_2468u32,255<<18,0x1234_5678,0xbf81_0000,0xbf80_0000];
    let bytes:Vec<u8>=w.iter().flat_map(|v|v.to_le_bytes()).collect();
    let decoded=decode_fixture(Architecture::Gfx1030,&bytes).unwrap();
    assert_eq!(decoded.len(),2);
    assert_eq!(decoded[1].offset,12);
    assert_eq!(decoded[1].instruction,Instruction::EndProgram);
    // A non-NOP following ENDPGM must not be removed.
    let mut bad=bytes[..16].to_vec();bad.extend_from_slice(&0xbf81_0000u32.to_le_bytes());
    assert_eq!(decode_fixture(Architecture::Gfx1030,&bad).unwrap().len(),3);
}

#[cfg(test)]
#[test]
fn phoenix_v13_native_padding(){
    let code:Vec<u8>=[0xbf810000u32,0xbf9f0000,0xbf9f0000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert_eq!(phoenix_v8_native_decode_census(&code).unwrap(),(1,0));
    assert!(phoenix_v8_native_decode_census(&0xbf9f0000u32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17


/// Native decoder coverage is not executable Metal coverage. Inventory the
/// actual decoded instruction variants without inventing a resource ABI.
pub fn phoenix_v26_instruction_inventory(mut code:&[u8])->Result<std::collections::BTreeMap<String,usize>, &'static str>{
    if code.is_empty()||code.len()>1024*1024||code.len()%4!=0{return Err("invalid native corpus length");}
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()){code=&code[..code.len()-4];}
    if code.is_empty(){return Err("padding-only native code");}
    let decoded=xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030,code).map_err(|_|"native decode failed")?;
    let mut count=std::collections::BTreeMap::new();
    for item in decoded{
        let debug=format!("{:?}",item.instruction);
        let name=debug.split(|c:char|c=='{'||c=='('||c.is_whitespace()).next().ok_or("missing instruction name")?;
        if name.is_empty(){return Err("empty instruction name");}
        *count.entry(name.to_owned()).or_insert(0)+=1;
    }
    Ok(count)
}
#[cfg(test)]
#[test]
fn phoenix_v26_inventory_fixture(){
    let counts=phoenix_v26_instruction_inventory(&0xbf810000u32.to_le_bytes()).unwrap();
    assert_eq!(counts.get("EndProgram"),Some(&1));
    assert!(phoenix_v26_instruction_inventory(&[]).is_err());
}
#[cfg(test)]
#[test]
#[ignore="local authorized shader corpus required"]
fn phoenix_v26_inventory_corpus(){
    let dir=std::env::var_os("XENORA_PHOENIX_CAPTURE_DIR").expect("capture directory");
    let mut paths=Vec::new();
    for entry in std::fs::read_dir(dir).unwrap(){let e=entry.unwrap();if e.file_type().unwrap().is_file()&&e.path().extension().is_some_and(|x|x=="rdna"){assert!(paths.len()<128);paths.push(e.path());}}
    paths.sort();assert!(!paths.is_empty());
    let mut failures=0usize;
    for path in paths{
        let code=std::fs::read(&path).unwrap();
        match phoenix_v26_instruction_inventory(&code){
            Ok(count)=>{let name=path.file_name().unwrap().to_string_lossy();for (op,n) in count{println!("[V26-ISA] {name} {op} {n}");}},
            Err(e)=>{failures+=1;println!("[V26-ISA-FAIL] {} {e}",path.display());}
        }
    }
    assert_eq!(failures,0);
}

// PHOENIX_FIRST_LIGHT_V26


/// Required byte extents of fixed-offset scalar pointer loads. The result is
/// usable only with the validated direct-root compiler path, not as a general
/// pointer analysis: descriptor loads, dynamic offsets and pointer mutation
/// must not be mistaken for reads from the original root.
pub fn phoenix_v27_pointer_extents(code:&[u8])->Result<std::collections::BTreeMap<u8,u32>, &'static str>{
    phoenix_v45_stage_extents(code,false)
}

/// Descriptor-quad reads (`s_buffer_load_*`) keyed by the resource SGPR base.
///
/// These are kept separate from [`phoenix_v45_stage_extents`] because a
/// descriptor's byte extent comes from the descriptor resolved at draw time,
/// not from a static root pointer. The value is the maximum byte end the shader
/// addresses inside that descriptor, so a caller can require that the bound
/// constant buffer is at least that large.
pub fn phoenix_v45_descriptor_loads(code:&[u8])->Result<std::collections::BTreeMap<u8,u32>, &'static str>{
    phoenix_v65_descriptor_contract(code,false).map(|(static_bytes,_)|static_bytes)
}

pub fn phoenix_v65_descriptor_contract(code:&[u8],allow_dynamic:bool)->Result<(std::collections::BTreeMap<u8,u32>,std::collections::BTreeSet<u8>),&'static str>{
    if code.is_empty()||code.len()>1024*1024||code.len()%4!=0{return Err("V45 native shader length");}
    let code=phoenix_v47_graphics_extent(code)?;
    if code.is_empty(){return Err("V45 padding-only program");}
    let decoded=xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030,code).map_err(|_|"V45 decode")?;
    let mut loads=std::collections::BTreeMap::<u8,u32>::new();
    let mut dynamic=std::collections::BTreeSet::<u8>::new();
    let mut ended=false;
    for item in decoded{
        if ended{return Err("V45 instruction after end program");}
        match item.instruction{
            Instruction::EndProgram=>ended=true,
            Instruction::ScalarBufferLoad{resource,offset,dwords,soffset,..}=>{
                if offset%4!=0||!matches!(dwords,1|2|4|8|16){return Err("V65 scalar descriptor load shape");}
                if resource%4!=0||u16::from(resource)+4>106{return Err("V45 descriptor resource quad");}
                if let Some(r)=soffset{
                    if !allow_dynamic||r>105{return Err("V46 scalar descriptor extent is not static");}
                    dynamic.insert(resource);continue;
                }
                let end=offset.checked_add(u32::from(dwords)*4).filter(|n|*n<=65536).ok_or("V45 descriptor load extent exceeds 64 KiB")?;
                loads.entry(resource).and_modify(|n|*n=(*n).max(end)).or_insert(end);
            }
            _=>{}
        }
    }
    if !ended{return Err("V45 missing end program");}Ok((loads,dynamic))
}

/// PHOENIX_V45_STAGE_EXTENTS: the strict V27 direct-pointer analysis, but with
/// an explicit opt-in for descriptor-table loads.
///
/// When `allow_descriptors` is true, an `s_buffer_load` (a descriptor-quad
/// read) is admitted instead of rejected. Such a load names no static byte
/// extent: its size comes from the descriptor resolved at draw time, so it
/// contributes nothing to the returned direct-root extents. A direct
/// `s_load_dword` still records the fixed offset it reads. Callers must only
/// set the flag when the stage's root signature really binds a descriptor
/// table; the flag is not a licence to treat a raw pointer as a descriptor.
pub fn phoenix_v45_stage_extents(code:&[u8],allow_descriptors:bool)->Result<std::collections::BTreeMap<u8,u32>, &'static str>{
    phoenix_v66_stage_pointers(code,allow_descriptors,false).map(|(extents,_)|extents)
}

/// PHOENIX_V66_DYNAMIC_SMEM: the V45 analysis plus register-offset `s_load`.
///
/// With `allow_dynamic`, `s_load_dword* s[d], s[b:b+1], sN offset:imm` is
/// admitted only when `s[b:b+1]` still holds the stage's entry user-data pair
/// at the load, i.e. it is a root pointer the host binds directly. Such a root
/// is recorded with the full 64 KiB SMEM window and returned in the dynamic
/// set; the host snapshots only the bytes that really belong to the guest
/// resource. A base that was overwritten (a pointer loaded from memory or
/// computed) is rejected with its provenance; it is never treated as a root.
pub fn phoenix_v66_stage_pointers(code:&[u8],allow_descriptors:bool,allow_dynamic:bool)
    ->Result<(std::collections::BTreeMap<u8,u32>,std::collections::BTreeSet<u8>), &'static str>{
    if code.is_empty()||code.len()>1024*1024||code.len()%4!=0{return Err("V27 native shader length");}
    let code=phoenix_v47_graphics_extent(code)?;
    if code.is_empty(){return Err("V27 padding-only program");}
    let decoded=xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030,code).map_err(|_|"V27 decode")?;
    let mut extents=std::collections::BTreeMap::<u8,u32>::new();
    let mut dynamic=std::collections::BTreeSet::<u8>::new();
    // V77-D: per-SGPR entry origin (which entry user-data word this SGPR
    // still holds), propagated through moves and merged across forward
    // regions and loop backedges instead of clearing on any branch.
    let mut origin:[Option<u8>;256]=std::array::from_fn(|r|if r<=105{Some(r as u8)}else{None});
    let mut zero=[false;256];
    let mut regions:Vec<(usize,[bool;256])>=Vec::new();
    let mut loop_written:std::collections::HashMap<usize,[bool;256]>=std::collections::HashMap::new();
    for (idx,item) in decoded.iter().enumerate() {
        let Some(target)=item.branch_target() else { continue };
        if target>=item.offset { continue; }
        let Some(header_idx)=decoded.iter().position(|n|n.offset==target) else { continue };
        let mut written=[false;256];
        for n in &decoded[header_idx..idx] {
            if let Some(Some((dst,m)))=phoenix_v56_sgpr_effect(n.instruction) {
                for r in usize::from(dst)..(usize::from(dst)+usize::from(m)).min(256){written[r]=true;}
            }
        }
        loop_written.insert(target,written);
    }
    let mut loop_snapshots:std::collections::HashMap<usize,([Option<u8>;256],[bool;256])>=std::collections::HashMap::new();
    let mut ended=false;
    for item in decoded{
        if ended{return Err("V27 instruction after end program");}
        match item.instruction{
            Instruction::EndProgram=>ended=true,
            Instruction::NativeScalarPointerLoadReg{base,offset,dwords,dst,soffset}=>{
                if !allow_dynamic{return Err("V55 dynamic SMEM requires live bounded root region");}
                if base%2!=0||usize::from(base)+2>106||offset%4!=0||!matches!(dwords,1|2|4|8|16)||usize::from(dst)+usize::from(dwords)>106||soffset>105{return Err("V66 invalid dynamic SMEM shape");}
                if item.branch_target().is_some(){return Err("V66 dynamic SMEM in control flow");}
                let root=origin[usize::from(base)].filter(|r|*r<=104&&(zero[usize::from(base)+1]||(origin[usize::from(base)+1]==Some(r+1)&&r%2==0))).ok_or("V66 dynamic SMEM base is a derived pointer, not an entry root")?;
                extents.insert(root,65536);dynamic.insert(root);
            }
            Instruction::ScalarPointerLoad{base,offset,dwords,dst}=>{
                if base%2!=0||usize::from(base)+2>106||offset%4!=0||!matches!(dwords,1|2|4|8|16)||usize::from(dst)+usize::from(dwords)>106{return Err("V27 invalid direct load");}
                let end=offset.checked_add(u32::from(dwords)*4).filter(|n|*n<=65536).ok_or("V27 direct root extent exceeds 64 KiB")?;
                extents.entry(base).and_modify(|n|*n=(*n).max(end)).or_insert(end);
            }
            // A descriptor quad is not a raw 64-bit pointer. Keep refusing a
            // mixed direct/descriptor program unless the caller has proved the
            // stage binds the descriptor table that supplies this quad.
            Instruction::ScalarBufferLoad{..} if !allow_descriptors=>return Err("V27 scalar descriptor ABI required"),
            Instruction::ScalarBufferLoad{..}=>{},
            _=>{}
        }
        // V77-D: forward branches open regions (merge written provenance
        // away at the target); proven loop backedges merge against the
        // header snapshot; any other backward branch clears tracking.
        while regions.last().is_some_and(|(target,_)|*target==item.offset){
            let (_,written)=regions.pop().unwrap();
            for r in 0..256{ if written[r]{origin[r]=None;zero[r]=false;} }
            if let Some((_,parent))=regions.last_mut(){ for r in 0..256{ if written[r]{parent[r]=true;} } }
        }
        if loop_written.contains_key(&item.offset){ loop_snapshots.entry(item.offset).or_insert((origin,zero)); }
        if let Some(target)=item.branch_target(){
            if target>item.offset{
                regions.push((target,[false;256]));
            } else if let Some(written)=loop_written.get(&target){
                if let Some((header_origin,header_zero))=loop_snapshots.get(&target){
                    for r in 0..256{ if written[r]&&(origin[r]!=header_origin[r]||zero[r]!=header_zero[r]){origin[r]=None;zero[r]=false;} }
                } else {
                    for r in 0..256{ if written[r]{origin[r]=None;zero[r]=false;} }
                }
            } else {
                origin=[None;256];zero=[false;256];regions.clear();continue;
            }
        }
        if let Instruction::ScalarNop{cycles}=item.instruction && cycles&0xf000==0x8000{
            let d=usize::from((cycles&127) as u8);let n=usize::from(((cycles>>7)&31) as u8);
            for r in d..(d+n).min(256){origin[r]=None;zero[r]=false;}
        }
        let prior_origin=origin;
        let prior_zero=zero;
        match phoenix_v56_sgpr_effect(item.instruction){
            Some(Some((dst,n)))=>{
                for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(256){origin[r]=None;zero[r]=false;}
                match item.instruction{
                    Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst,src:ScalarSource::Register(src)} if dst<=105&&src<=105=>{
                        origin[usize::from(dst)]=prior_origin[usize::from(src)];
                        zero[usize::from(dst)]=prior_zero[usize::from(src)];
                    }
                    Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst,src:ScalarSource::Immediate(0)} if dst<=105=>{zero[usize::from(dst)]=true;}
                    Instruction::NativeMaskPair{dst,src,wqm:false} if dst<=104&&src<=104=>{
                        let (d,a)=(usize::from(dst),usize::from(src));origin[d]=prior_origin[a];origin[d+1]=prior_origin[a+1];zero[d]=prior_zero[a];zero[d+1]=prior_zero[a+1];
                    }
                    Instruction::ScalarAlu{op,dst,src0,src1} if dst<=105&&matches!(op,xenora_decoder::ScalarAluOp::AddI32|xenora_decoder::ScalarAluOp::AddU32)=>{
                        let reg=match(src0,src1){(ScalarSource::Register(r),ScalarSource::Immediate(0))|(ScalarSource::Immediate(0),ScalarSource::Register(r)) if r<=105=>Some(r),_=>None};
                        if let Some(r)=reg{origin[usize::from(dst)]=prior_origin[usize::from(r)];zero[usize::from(dst)]=prior_zero[usize::from(r)];}
                    }
                    Instruction::ScalarImmediate{op:xenora_decoder::ScalarImmediateOp::AddkI32,dst,simm16} if dst<=105&&simm16==0=>{
                        origin[usize::from(dst)]=prior_origin[usize::from(dst)];
                        zero[usize::from(dst)]=prior_zero[usize::from(dst)];
                    }
                    _=>{},
                }
            },
            Some(None)=>{},
            None=>{origin=[None;256];zero=[false;256];},
        }
        if let Some((_,written))=regions.last_mut(){
            if let Some(Some((dst,n)))=phoenix_v56_sgpr_effect(item.instruction){
                for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(256){written[r]=true;}
            }
        }
    }
    if !ended{return Err("V27 missing end program");}
    // A static load from a dynamic root reads inside the same 64 KiB window.
    Ok((extents,dynamic))
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_smem_root_contract(){
    let raw=|w:&[u32]|->Vec<u8>{w.iter().flat_map(|x|x.to_le_bytes()).collect()};
    // s_lshl_b32 s14, s2, 4 ; s_load_dwordx4 s[0:3], s[16:17], s14 ; wait ; end
    let ok=raw(&[0x8f0e8402,0xf4080008,0x1c000000,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v45_stage_extents(&ok,false).is_err());
    let (e,d)=phoenix_v66_stage_pointers(&ok,false,true).unwrap();
    assert_eq!(e.get(&16),Some(&65536));assert!(d.contains(&16));
    // Base overwritten by an earlier load: a derived pointer, never a root.
    let derived=raw(&[0xf4040400,0xfa000000,0xbf8cc07f,0xf4080008,0x1c000000,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v66_stage_pointers(&derived,false,true).unwrap_err(),"V66 dynamic SMEM base is a derived pointer, not an entry root");
    // Compact pair: s_mov_b32 s20, s16 ; s_mov_b32 s21, 0 ; index ; load from s[20:21].
    let compact=raw(&[0xbe80_0000|(20<<16)|(3<<8)|16,0xbe80_0000|(21<<16)|(3<<8)|0x80,0x8f0e8402,0xf408000a,0x1c000000,0xbf8cc07f,0xbf810000]);
    let (e,d)=phoenix_v66_stage_pointers(&compact,false,true).unwrap();
    assert_eq!(e.get(&16),Some(&65536));assert!(d.contains(&16));
    // A nonzero high word proves no zero: still a derived pointer.
    let nonzero_hi=raw(&[0xbe80_0000|(20<<16)|(3<<8)|16,0xbe80_0000|(21<<16)|(3<<8)|0x81,0x8f0e8402,0xf408000a,0x1c000000,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v66_stage_pointers(&nonzero_hi,false,true).unwrap_err(),"V66 dynamic SMEM base is a derived pointer, not an entry root");
    // s_addk_i32 s20, 0 preserves the compact pair; a nonzero addk does not.
    let addk0=raw(&[0xbe80_0000|(20<<16)|(3<<8)|16,0xbe80_0000|(21<<16)|(3<<8)|0x80,0xb000_0000|(15<<23)|(20<<16),0x8f0e8402,0xf408000a,0x1c000000,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v66_stage_pointers(&addk0,false,true).is_ok());
    let addk4=raw(&[0xbe80_0000|(20<<16)|(3<<8)|16,0xbe80_0000|(21<<16)|(3<<8)|0x80,0xb000_0000|(15<<23)|(20<<16)|4,0x8f0e8402,0xf408000a,0x1c000000,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v66_stage_pointers(&addk4,false,true).unwrap_err(),"V66 dynamic SMEM base is a derived pointer, not an entry root");
    // The Wave64 gate admits the scalar load itself.
    assert!(phoenix_v33b_graphics_code(&ok,false).is_ok());
}
#[cfg(test)]
#[test]
fn phoenix_v27_pointer_extent_fixture(){
    let code:Vec<u8>=[0xf4080202u32,0xfa000040,0xbf8cc07f,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let e=phoenix_v27_pointer_extents(&code).unwrap();assert_eq!(e.get(&4),Some(&80));
    assert!(phoenix_v27_pointer_extents(&code[..8]).is_err());
    assert!(phoenix_v27_pointer_extents(&[]).is_err());
}

// PHOENIX_FIRST_LIGHT_V27

// PHOENIX_FIRST_LIGHT_V33B: a Wave64 declaration does not by itself require
// lane exchange. Admit only a statically lane-independent graphics subset.
// The actual graphics compiler must still validate all inputs and linkage.
// PHOENIX_V65_SCALAR_SSA: no SCC consumers are admitted here.
pub(crate) fn phoenix_v65_scalar_op(op:xenora_decoder::ScalarAluOp)->bool{
    use xenora_decoder::ScalarAluOp::*;
    matches!(op,LshlB32|LshrB32|AshrI32|AddU32|AddI32|SubU32|SubI32|AndB32|OrB32|XorB32|Andn2B32|MulI32|MinU32|MaxU32|MinI32|MaxI32|Lshl1AddU32|Lshl2AddU32|Lshl3AddU32|Lshl4AddU32)
}
pub fn phoenix_v33b_graphics_code(code:&[u8],wave32:bool)->Result<&[u8], &'static str>{
    let code=phoenix_v47_graphics_extent(code)?;
    let decoded=decode_fixture(Architecture::Gfx1030,code).map_err(|_|"V33B graphics decode")?;
    if decoded.is_empty() || !matches!(decoded.last().map(|d|d.instruction),Some(Instruction::EndProgram)) {
        return Err("V33B graphics missing end program");
    }
    if wave32{return Ok(code);}
    let source_ok=|s:VectorSource|matches!(s,VectorSource::Register(_)|VectorSource::Immediate(_)|VectorSource::Scalar(0..=105));
    for d in decoded {
        let safe=match d.instruction {
            // PHOENIX_V63_INTERPOLATION: stage-specific validation remains in SSA lift.
            Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:124,src:ScalarSource::Register(12)}=>std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v|v=="1"),
            // V77-D: s_and_b64 vcc, exec, cmp_pair (masklogic-to-VCC) is
            // lane-local at full EXEC; the lifter enforces that the other
            // operand is the most recent mixed compare destination.
            Instruction::NativeMaskLogic{dst:106,op:0,..}=>true,
            // V77-D: exec-save s_andn2_b64 saved, exec, cmp_pair: the
            // lifter records exec-derived mask provenance for the restore
            // AND and poisons the pair as data.
            Instruction::NativeMaskLogic{dst,src0,src1,op:3} if dst<=104&&dst%2==0&&(src0==126||src1==126)=>true,
            Instruction::VectorCndmaskVop3{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            // V77-D: exact-word s_mov_b32 null, 0 form; destination is
            // discarded, so it is a no-op in the per-lane SSA lifter.
            Instruction::NativeNullMove=>true,
            // PHOENIX_V62_MIXED_F32
            Instruction::NativeBinaryF32Vop3{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            // PHOENIX_V60_INDEXED_CBV: actual binding and bounds checked by lift.
            Instruction::BufferLoad{width:xenora_decoder::BufferLoadWidth::Dwordx4,..}=>true,
            // PHOENIX_V59_LANE_MASK
            Instruction::VectorCompare{op,src0,..} if matches!(op,xenora_decoder::VectorCompareOp::CmpFF32|xenora_decoder::VectorCompareOp::CmpLtF32|xenora_decoder::VectorCompareOp::CmpEqF32|xenora_decoder::VectorCompareOp::CmpGtF32|xenora_decoder::VectorCompareOp::CmpLeF32|xenora_decoder::VectorCompareOp::CmpGeF32|xenora_decoder::VectorCompareOp::CmpLgF32|xenora_decoder::VectorCompareOp::CmpNeqF32|xenora_decoder::VectorCompareOp::CmpNgeF32|xenora_decoder::VectorCompareOp::CmpNleF32|xenora_decoder::VectorCompareOp::CmpNltF32|xenora_decoder::VectorCompareOp::CmpNgtF32|xenora_decoder::VectorCompareOp::CmpNlgF32|xenora_decoder::VectorCompareOp::CmpOF32|xenora_decoder::VectorCompareOp::CmpUF32)=>source_ok(src0),
            Instruction::NativeCndmaskImmediate{..}=>true,
            // PHOENIX_V59_RCP
            Instruction::NativeRcpF32{src,..}=>source_ok(src),
            Instruction::NativeSqrtF32{src,..}=>source_ok(src),
            Instruction::NativeCosF32{src,..}=>source_ok(src),
            Instruction::NativeSinF32{src,..}=>source_ok(src),
            // PHOENIX_V70_READFIRSTLANE: admitted by the gate; the lifter
            // additionally proves the source lane-uniform (or the wave
            // compilers execute the true lane-0 read).
            Instruction::NativeReadFirstLane{src,..}=>source_ok(src),
            // PHOENIX_V70_EXEC_REGION: EXEC-setting compares and the
            // structured BranchExecZero are admitted; the lifter merges
            // the region with per-lane selects (no independent waves).
            Instruction::NativeCmpxEqU32Mixed{src0,..}=>source_ok(src0),
            // V77-D: float EXEC compare, scalar SSA compare/select, and
            // SCC branches are wave-width independent in the lifter
            // (predicate provenance is enforced there).
            Instruction::NativeCmpxF32{src0,..}=>source_ok(src0),
            Instruction::ScalarCompare{..}=>true,
            Instruction::ScalarCselectB64{..}=>true,
            Instruction::BranchSccZero{..}|Instruction::BranchSccNonzero{..}=>true,
            Instruction::Branch{target} if target>d.offset=>true,
            Instruction::NativeReadLane{..}=>true,
            Instruction::NativeCmpVop3Mixed{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            Instruction::NativeCmpxEqU32{..}=>true,
            Instruction::BranchExecZero{..}=>true,
            Instruction::BranchVccZero{..}=>true,
            Instruction::BranchVccNonzero{..}=>true,
            // PHOENIX_V59_LEGACY
            Instruction::VectorFloatAluVop3{src0,src1,abs,neg,..}=>abs<4&&neg<4&&source_ok(src0)&&source_ok(src1),
            // PHOENIX_V59_SYNCHRONOUS_WAITS
            Instruction::WaitLoad|Instruction::WaitStore|Instruction::NativeWaitCounts{..}=>true,
            Instruction::ScalarNop{..}|Instruction::VectorNop|Instruction::InstructionPrefetch{..}|Instruction::EndProgram=>true,
            Instruction::MoveB32{src,..}|Instruction::VectorUnary{src,..}=>source_ok(src),
            Instruction::NativeFmaF32{sources,..}=>sources.into_iter().all(source_ok),
            // PHOENIX_V51_MASK_RESOURCE: actual lift must prove raster mask invariance.
            Instruction::NativeMaskLogic{dst:126,op:0,..}=>true,
            Instruction::NativeMaskPair{..}|Instruction::NativeFloatTriple{..}=>true,
            Instruction::NativeFloatTripleMixed{sources,..}=>sources.into_iter().all(source_ok),
            Instruction::NativeFmacF32{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:0..=105,src}=>matches!(src,ScalarSource::Immediate(_)|ScalarSource::Register(0..=105)),
            Instruction::ScalarImmediate{op,dst:0..=105,..}=>matches!(op,xenora_decoder::ScalarImmediateOp::MovkI32|xenora_decoder::ScalarImmediateOp::AddkI32|xenora_decoder::ScalarImmediateOp::MulkI32),
            Instruction::ScalarAlu{op,dst:0..=105,src0,src1}=>phoenix_v65_scalar_op(op)&&[src0,src1].into_iter().all(|s|matches!(s,ScalarSource::Immediate(_)|ScalarSource::Register(0..=105))),
            // PHOENIX_V70_CNDMASK: v_cndmask_b32 selects on the lane VCC
            // produced by the preceding vector compare (lane-local).
            Instruction::VectorAlu{op:xenora_decoder::VectorAluOp::CndmaskB32,src0,..}=>source_ok(src0),
            Instruction::VectorAlu{op,src0,..}=>source_ok(src0)&&!op.writes_vcc()&&matches!(op.lowering(),VectorLowering::Binary(_)),
            Instruction::VectorUnaryVop3{..}|Instruction::VectorIntegerTernaryVop3{..}=>true,
            // PHOENIX_V49_SIGNATURE_RECOVERY: existing per-lane packed SSA lowering.
            Instruction::VectorPackedFloatVop3{..}|Instruction::VectorPackedFloatTernaryVop3{..}|
            Instruction::VectorPackedVop3{..}|Instruction::VectorPackedMadVop3{..}|
            Instruction::VectorPackedDotVop3{..}=>true,
            Instruction::VectorIntegerMixedVop3{src0,src1,src2,..}=>source_ok(src0)&&source_ok(src1)&&source_ok(src2),
            Instruction::VectorBinaryMixedVop3{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            Instruction::VectorPackF16Vop3{src0,src1,..}|Instruction::VectorLdexpF16Vop3{src0,src1,..}|Instruction::VectorF16AluVop3{src0,src1,..}=>source_ok(src0)&&source_ok(src1),
            Instruction::VectorF16TernaryVop3{src0,src1,src2,..}=>source_ok(src0)&&source_ok(src1)&&source_ok(src2),
            Instruction::ScalarPointerLoad{base,dst,dwords,..}=>base<104&&u16::from(dst)+u16::from(dwords)<=106,
            // PHOENIX_V66_DYNAMIC_SMEM: SMEM is scalar and therefore uniform
            // across the wave; a register offset does not make it lane-dependent.
            // Provenance of the base and the offset is verified by later stages.
            Instruction::NativeScalarPointerLoadReg{base,dst,dwords,soffset,..}=>base<104&&base%2==0&&soffset<=105&&u16::from(dst)+u16::from(dwords)<=106,
            Instruction::ScalarBufferLoad{..}|Instruction::WaitScalarLoad=>true,
            Instruction::Interpolate{..}|Instruction::ImageSampleLz{..}|Instruction::ImageSampleL{..}|Instruction::NativeImageSample2d{..}|Instruction::NativeImageSample2dArray{..}|Instruction::ImageLoad{..}|Instruction::Export{..}=>true,
            // PHOENIX_V43_STAGE_ABI: V41 lowering, unchanged full EXEC.
            Instruction::NativeCompressedExport{target,valid_mask:true,..} if target<4=>true,
            // Unknown instructions, control flow, lane reads, LDS, masks,
            // DPP and VCC comparisons are not admitted by this subset.
            _=>false,
        };
        if !safe{
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some(){eprintln!("[PHOENIX-V33B-GFX-LOWER] offset={} instruction={:?}",d.offset,d.instruction);}
            return Err("V33B Wave64 graphics requires native wave execution");
        }
    }
    Ok(code)
}

#[cfg(test)]
#[test]
fn phoenix_v33b_graphics_wave_gate(){
    let code:Vec<u8>=[0xf4080202u32,0xfa000040,0xbf8cc07f,0xbf810000,0xbf9f0000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert_eq!(phoenix_v33b_graphics_code(&code,false).unwrap().len(),16);
    let compare:Vec<u8>=[0x7d841080u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&compare,false).is_err());
    // V77-D: masklogic-to-VCC and the null move admit under Wave64.
    let masklogic:Vec<u8>=[0x87ea007eu32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&masklogic,false).is_ok());
    let nullmove:Vec<u8>=[0xbefd0380u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&nullmove,false).is_ok());
    // SOPK movk/addk/mulk into s0 admitted; SCC-dependent cmovk is not.
    let sopk:Vec<u8>=[0xb000_0005u32,0xb780_0001,0xb800_0002,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&sopk,false).is_ok());
    let cmovk:Vec<u8>=[0xb100_0001u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&cmovk,false).is_err());
    assert!(phoenix_v33b_graphics_code(&[],false).is_err());
    assert!(phoenix_v33b_graphics_code(&code[..8],false).is_err());
}

// PHOENIX_V66_DYNAMIC_DESCRIPTORS
pub mod phoenix_v66_dynamic;
pub use phoenix_v66_dynamic::{PhoenixV66DynamicTransfer, PhoenixV66Index, PhoenixV66Step, phoenix_v66_apply_dynamic_transfers, phoenix_v66_dynamic_table_loads, phoenix_v66_scalar_alu};

// PHOENIX_V34_DIVERGENT_CORE
pub mod phoenix_v34_divergent;
// PHOENIX_V36: divergent Wave64 prepass with DPP, LDS and resource access.
pub mod phoenix_v36_wave;
// PHOENIX_V36: bounded native Metal graphics compiler for the observed
// Wave64 startup vertex/pixel pair.
pub mod phoenix_v36_graphics;

// PHOENIX_V35_DECODED_WAVE
pub mod phoenix_v35_wave;


// PHOENIX_V46_FIRST_DRAW_RECOVERY
/// Census actual image sample operand pairs for the typed stage ABI. The
/// current resource upload path is a single selected mip; explicit arbitrary
/// LOD and other image instructions remain outside this contract.
pub fn phoenix_v46_sample_pairs(code:&[u8])->Result<Vec<(u8,u8)>, &'static str>{
    if code.is_empty()||code.len()>1024*1024||code.len()%4!=0{return Err("V46 shader extent");}
    let code=phoenix_v47_graphics_extent(code)?;
    let decoded=xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030,code).map_err(|_|"V46 sample census decode")?;
    let mut pairs=std::collections::BTreeSet::new();let mut ended=false;
    for d in decoded{
        if ended{return Err("V46 instruction after end program");}
        match d.instruction{
            Instruction::ImageSampleLz{resource,sampler,..}|Instruction::NativeImageSample2d{resource,sampler,..}=>{pairs.insert((resource,sampler));},
            Instruction::ImageSampleL{..}=>return Err("V46 explicit LOD requires a full mip-view contract"),
            Instruction::EndProgram=>ended=true,
            _=>{}
        }
    }
    if !ended||pairs.len()>16{return Err("V46 missing end or excessive sample pairs");}
    Ok(pairs.into_iter().collect())
}


/// PHOENIX_V70_IMAGE_LOAD: distinct resource SGPRs read by `image_load`
/// texel loads. These need texture bindings without any sampler consumer.
pub fn phoenix_v70_load_resources(code: &[u8]) -> Result<Vec<u8>, &'static str> {
    if code.is_empty() || code.len() > 1024 * 1024 || code.len() % 4 != 0 { return Err("V70 load census extent"); }
    let code = phoenix_v47_graphics_extent(code)?;
    let decoded = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, code).map_err(|_| "V70 load census decode")?;
    let mut resources = std::collections::BTreeSet::new();
    let mut ended = false;
    for d in decoded {
        if ended { return Err("V70 load census after end"); }
        match d.instruction {
            Instruction::ImageLoad { resource, .. } => { resources.insert(resource); }
            Instruction::EndProgram => ended = true,
            _ => {}
        }
    }
    if !ended || resources.len() > 16 { return Err("V70 load census missing end or excessive loads"); }
    Ok(resources.into_iter().collect())
}

// PHOENIX_V47_SHADER_EXECUTION
/// Normalize only instruction-boundary termination followed by known padding.
/// An end-program bit pattern inside a literal is not a terminator. A branch
/// into discarded storage is rejected by the decoder's boundary validation.
/// No unsupported instruction inside the executable prefix is skipped.
pub fn phoenix_v47_graphics_extent(code: &[u8]) -> Result<&[u8], &'static str> {
    if code.is_empty() || code.len() > 1024*1024 || code.len()%4 != 0 {
        return Err("V47 invalid graphics code extent");
    }
    let mut offset=0usize;
    while offset<code.len() {
        let node=xenora_decoder::decode_at(Architecture::Gfx1030,code,offset).map_err(|e| {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                let w0 = code.get(offset..offset + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                let w1 = code.get(offset + 4..offset + 8).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                eprintln!("[PHOENIX-V47-FAIL] code_len={} error={e} word0={w0:?} word1={w1:?}", code.len());
            }
            phoenix_v47_decode_report(&e,code.len());
            phoenix_v52_census_report("EXTENT",code);
            "V47 graphics instruction decode"
        })?;
        offset=offset.checked_add(usize::from(node.byte_len)).filter(|n|*n<=code.len()&&*n>offset).ok_or("V47 invalid instruction boundary")?;
        if matches!(node.instruction,Instruction::EndProgram) {
            let padding=code[offset..].chunks_exact(4).all(|b| {
                let w=u32::from_le_bytes(b.try_into().unwrap());
                // Zero-fill, canonical s_code_end and ordinary s_nop only.
                w==0 || w==0xbf9f0000 || (w&0xffff0000)==0xbf800000
            });
            if !padding { return Err("V47 nonpadding bytes after end program"); }
            xenora_decoder::decode(Architecture::Gfx1030,&code[..offset]).map_err(|e|{
                phoenix_v47_decode_report(&e,offset);"V47 graphics branch or decode validation"
            })?;
            if offset!=code.len() && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                phoenix_v47_report(format!("[PHOENIX-V47-EXTENT] executable={offset} allocation={} padding={}",code.len(),code.len()-offset));
            }
            return Ok(&code[..offset]);
        }
    }
    Err("V47 graphics missing end program")
}
fn phoenix_v47_report(message:String) {
    use std::collections::BTreeSet;
    use std::sync::{Mutex,OnceLock};
    static SEEN:OnceLock<Mutex<BTreeSet<String>>>=OnceLock::new();
    if let Ok(mut seen)=SEEN.get_or_init(||Mutex::new(BTreeSet::new())).lock() {
        if seen.len()<128 && seen.insert(message.clone()){eprintln!("{message}");}
    }
}
// PHOENIX_V52_DIAGNOSE
/// Best-effort GFX10 encoding family of one instruction word, for humans.
fn phoenix_v52_class(w: u32) -> &'static str {
    match w >> 23 { 0x17d => return "SOP1", 0x17e => return "SOPC", 0x17f => return "SOPP", _ => {} }
    match w >> 26 {
        0x32 => return "VINTRP", 0x33 => return "VOP3P", 0x35 => return "VOP3", 0x36 => return "DS",
        0x37 => return "FLAT", 0x38 => return "MUBUF", 0x3a => return "MTBUF", 0x3c => return "MIMG",
        0x3d => return "SMEM", 0x3e => return "EXP", _ => {}
    }
    if w >> 28 == 0xb { return "SOPK"; }
    match w >> 25 { 0x3e => return "VOPC", 0x3f => return "VOP1", _ => {} }
    if w >> 30 == 2 { return "SOP2"; }
    if w >> 31 == 0 { return "VOP2"; }
    "UNKNOWN"
}

/// Decode a whole shader, skipping each undecodable word instead of stopping.
/// Returns the number of decoded instructions and, per undecodable position,
/// (byte offset, first word, second word, decoder message). After a skip the
/// stream may be misaligned, so the FIRST entry is authoritative and later
/// ones are leads. Capped at 32 entries.
pub fn phoenix_v52_census(code: &[u8]) -> (usize, Vec<(usize, u32, u32, String)>) {
    let mut at = 0usize;
    let mut ok = 0usize;
    let mut bad = Vec::new();
    while at + 4 <= code.len() && bad.len() < 32 {
        match xenora_decoder::decode_at(Architecture::Gfx1030, code, at) {
            Ok(node) => {
                let n = usize::from(node.byte_len);
                if n == 0 || at + n > code.len() { break; }
                at += n;
                ok += 1;
                if matches!(node.instruction,Instruction::EndProgram){break;}
            }
            Err(e) => {
                let w0 = u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
                let w1 = code.get(at + 4..at + 8).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
                bad.push((at, w0, w1, format!("{e}")));
                at += 4;
            }
        }
    }
    (ok, bad)
}

/// One deduplicated trace line per distinct shader.
pub fn phoenix_v52_census_report(label: &str, code: &[u8]) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() { return; }
    let (ok, bad) = phoenix_v52_census(code);
    let list = bad.iter()
        .map(|(at, w0, w1, e)| format!("@{at:#x} {w0:08x} {w1:08x} [{}] {e}", phoenix_v52_class(*w0)))
        .collect::<Vec<_>>().join("; ");
    use std::collections::BTreeSet;
    use std::sync::{Mutex,OnceLock};
    static CENSUS_SEEN:OnceLock<Mutex<BTreeSet<(String,String)>>>=OnceLock::new();
    let message=format!("[PHOENIX-V52-CENSUS] stage={label} bytes={} decoded={ok} undecodable={} {list}",code.len(),bad.len());
    if let Ok(mut seen)=CENSUS_SEEN.get_or_init(||Mutex::new(BTreeSet::new())).lock(){
        let key=(label.to_owned(),message.clone());
        if seen.iter().filter(|(stage,_)|stage==label).count()<128 && seen.insert(key){eprintln!("{message}");}
    }
}

fn phoenix_v47_decode_report(e:&xenora_decoder::DecodeError,bytes:usize) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        phoenix_v47_report(format!("[PHOENIX-V47-DECODE] bytes={bytes} error={e}"));
    }
}

#[cfg(test)]
#[test]
fn phoenix_v47_extent_accepts_only_known_tail() {
    let words=|x:&[u32]|x.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let valid=words(&[0xbf810000,0,0xbf800000,0xbf9f0000]);
    assert_eq!(phoenix_v47_graphics_extent(&valid).unwrap().len(),4);
    assert_eq!(phoenix_v33b_graphics_code(&valid,false).unwrap().len(),4);
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf810000,0xdeadbeef])).is_err());
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf800000,0])).is_err());
    // Branch from byte 0 to byte 8, which would lie in discarded padding.
    assert!(phoenix_v47_graphics_extent(&words(&[0xbf820001,0xbf810000,0])).is_err());
    // Literal containing the ENDPGM bit pattern is consumed with its MOV.
    let literal=words(&[0xbe8003ff,0xbf810000,0xbf810000,0]);
    // Verify the instruction shape rather than accepting a raw word search.
    let first=xenora_decoder::decode_at(Architecture::Gfx1030,&literal,0).unwrap();
    assert_eq!(first.byte_len,8);
    assert_eq!(phoenix_v47_graphics_extent(&literal).unwrap().len(),12);
}


// PHOENIX_V48_VERTEX_FETCH
/// Locate the supported fetch-call form at a decoded instruction boundary.
/// This is NOT a general SWAPPC implementation. Only an independently
/// validated vertex fetch plan may consume this result.
pub fn phoenix_v48_fetch_call(code: &[u8]) -> Result<Option<usize>, &'static str> {
    const CALL: [u8;4]=0xbe842104u32.to_le_bytes();
    if !code.chunks_exact(4).any(|w|w==CALL){return Ok(None);}
    if code.is_empty()||code.len()%4!=0||code.len()>1024*1024{return Err("V48 code extent");}
    let mut at=0usize;
    while at<code.len() && at<=128 {
        if code.get(at..at+4)==Some(&CALL[..]){return Ok(Some(at));}
        let d=xenora_decoder::decode_at(Architecture::Gfx1030,code,at).map_err(|_|"V48 fetch prefix decode")?;
        // Preloading vertex inputs at function entry is equivalent only if
        // the prefix cannot read/write VGPRs, masks or the call-address pair.
        match d.instruction {
            Instruction::ScalarNop{..}|Instruction::VectorNop|Instruction::InstructionPrefetch{..}=>{},
            Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:0..=105,src}
                if !matches!(d.instruction,Instruction::ScalarUnary{dst:4|5,..}) &&
                matches!(src,ScalarSource::Immediate(_)|ScalarSource::Register(0..=3|6..=105))=>{},
            Instruction::EndProgram=>return Ok(None),
            _=>return Err("V48 unsupported instruction before fetch call"),
        }
        at=at.checked_add(usize::from(d.byte_len)).filter(|n|*n>at && *n<=code.len()).ok_or("V48 instruction bounds")?;
    }
    Err("V48 fetch call not in a validated entry prefix")
}

/// Lower a proven, driver-generated vertex fetch to the existing Metal
/// vertex-attribute input ABI. Caller must prove the full fetch contract
/// and remap the vertex attributes BEFORE calling. Never use for arbitrary
/// indirect calls. The original byte slice is not mutated.
pub fn phoenix_v48_link_fetch(code:&[u8],at:usize,abi:&GraphicsAbi)->Result<Vec<u8>, &'static str>{
    if phoenix_v48_fetch_call(code)?!=Some(at){return Err("V48 call identity");}
    if abi.vertex_attributes.is_empty()||abi.vertex_buffers.is_empty(){return Err("V48 missing fetched vertex input");}
    validate_graphics_abi(abi).map_err(|_|"V48 invalid vertex input")?;
    let mut out=code.to_vec();
    // Attribute loads already emitted by lift(Stage::Vertex,...) supply the
    // fetched values. Preserve byte offsets for every other instruction.
    // The unsupported link-register pair is never initialized by this API.
    out[at..at+4].copy_from_slice(&0xbf800000u32.to_le_bytes());
    let normalized=phoenix_v47_graphics_extent(&out)?;
    let decoded=xenora_decoder::decode(Architecture::Gfx1030,normalized).map_err(|_|"V48 linked decode")?;
    if decoded.iter().any(|d|d.branch_target().is_some()) {return Err("V48 fetch with branch requires control-flow proof");}
    out.truncate(normalized.len());
    Ok(out)
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_boundary_and_contract(){
    let pack=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let code=pack(&[0xbf800000,0xbe842104,0xbf810000,0]);
    assert_eq!(phoenix_v48_fetch_call(&code),Ok(Some(4)));
    let empty=GraphicsAbi::default();
    assert!(phoenix_v48_link_fetch(&code,4,&empty).is_err());
    let abi=GraphicsAbi{indexed_cbvs: Vec::new(), vertex_buffers:vec![VertexBuffer{slot:0,stride:8,step_rate:InputRate::PerVertex}],
        vertex_attributes:vec![VertexAttribute{vgpr:2,buffer:0,offset:0,format:VertexFormat::Float32x2}],..Default::default()};
    let linked=phoenix_v48_link_fetch(&code,4,&abi).unwrap();
    assert_eq!(linked,pack(&[0xbf800000,0xbf800000,0xbf810000]));
    assert_eq!(code[4..8],0xbe842104u32.to_le_bytes());
    // A matching word inside an s_mov literal is not an indirect call.
    let literal=pack(&[0xbe8003ff,0xbe842104,0xbf810000]);
    assert_eq!(phoenix_v48_fetch_call(&literal),Ok(None));
    // A prior write to the call target pair or a different target is refused.
    assert!(phoenix_v48_fetch_call(&pack(&[0xbe840380,0xbe842104,0xbf810000])).is_err());
    assert!(phoenix_v48_link_fetch(&code,0,&abi).is_err());
    let two=pack(&[0xbe842104,0xbe842104,0xbf810000]);
    assert!(phoenix_v48_link_fetch(&two,0,&abi).is_err());
}

// PHOENIX_V50_SHADER_RESOURCE_RECOVERY
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV50DescriptorOrigin {pub base:u8,pub byte_offset:u32,pub words:u8}

/// Relocate typed descriptor loads into the explicit graphics ABI. Each
/// recognized pointer load must cover complete consecutive declared resources.
/// Restrict to a straight-line program with all such loads before any typed
/// resource consumer; ordinary scalar data loads stay in the program.
pub fn phoenix_v50_descriptor_origins(code:&[u8],origins:&[PhoenixV50DescriptorOrigin])
    ->Result<(Vec<u8>,Vec<Option<u8>>),&'static str>{
    phoenix_v57_descriptor_origins(code,origins,&[])
}

// PHOENIX_V57_COMPACT_ROOT: a one-word root is not a full pointer pair.
// Only the loader's validated kind-3, one-DWORD metadata may select this path.
pub fn phoenix_v57_descriptor_origins(code:&[u8],origins:&[PhoenixV50DescriptorOrigin],compact_roots:&[u8])
    ->Result<(Vec<u8>,Vec<Option<u8>>),&'static str>{
    phoenix_v58_relocate_impl(code,origins,compact_roots,false)
}
// PHOENIX_V58_DESCRIPTOR_LIFETIME: only the typed loader opts into timed transfers.
pub fn phoenix_v58_descriptor_origins(code:&[u8],origins:&[PhoenixV50DescriptorOrigin],compact_roots:&[u8])
    ->Result<(Vec<u8>,Vec<Option<u8>>),&'static str>{
    phoenix_v58_relocate_impl(code,origins,compact_roots,true)
}
fn phoenix_v58_relocate_impl(code:&[u8],origins:&[PhoenixV50DescriptorOrigin],compact_roots:&[u8],timed:bool)
    ->Result<(Vec<u8>,Vec<Option<u8>>),&'static str>{
    if compact_roots.iter().any(|&r|r>104||r%2!=0||!origins.iter().any(|o|o.base==r)){
        return Err("V57 invalid compact root declaration");
    }
    let mut known_zero=[false;256];

    let code=phoenix_v47_graphics_extent(code)?;
    let specialized=phoenix_v55_specialize_smem(code)?;let code=specialized.as_slice();
    if origins.len()>64{return Err("V50 descriptor census limit");}
    for (i,o) in origins.iter().enumerate(){
        if o.base%2!=0 || o.base>104 || !matches!(o.words,4|8)||o.byte_offset%4!=0{return Err("V50 malformed descriptor origin");}
        let end=o.byte_offset.checked_add(u32::from(o.words)*4).ok_or("V50 descriptor extent")?;
        if origins[..i].iter().any(|p|p.base==o.base&&p.byte_offset<end&&p.byte_offset.checked_add(u32::from(p.words)*4).is_none_or(|e|o.byte_offset<e)){return Err("V50 overlapping descriptor origins");}
    }
    let decoded=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"V50 descriptor decode")?;
    // PHOENIX_V70_EXEC_REGION: with no descriptor origins there is nothing
    // to relocate; accept control flow as-is (the lifter judges it).
    if origins.is_empty() {
        if decoded.iter().any(|item| matches!(item.instruction,Instruction::ScalarNop{cycles} if cycles>=0x8000)) {
            return Err("V58 internal transfer in input");
        }
        return Ok((code.to_vec(),Vec::new()));
    }
    // V77-D loop support: index backward conditional branches by header.
    // A loop body may not contain scalar pointer loads (descriptor or
    // dynamic transfers repeat with carried state this pass cannot model),
    // nested backedges, or instructions with unknown scalar effects.
    let mut loop_headers: std::collections::HashMap<usize,[bool;256]> = std::collections::HashMap::new();
    for (idx,item) in decoded.iter().enumerate() {
        let target=match item.instruction {
            Instruction::BranchVccZero{target}|Instruction::BranchVccNonzero{target}|Instruction::BranchSccZero{target}|Instruction::BranchSccNonzero{target} if target<item.offset=>target,
            _=>continue,
        };
        let Some(header_idx)=decoded.iter().position(|n|n.offset==target) else {
            return Err("V50 loop header is not an instruction boundary");
        };
        let mut written=[false;256];
        for n in &decoded[header_idx..idx] {
            // Immediate-offset table transfers repeat with carried state
            // this pass cannot model; dynamic (soffset) loads are tracked
            // by the V66 pass and stay in the stream untouched.
            if matches!(n.instruction,Instruction::ScalarPointerLoad{..}) {
                return Err("V50 scalar pointer load inside a loop body is unsupported");
            }
            match phoenix_v56_sgpr_effect(n.instruction) {
                Some(Some((dst,m)))=>{ for r in usize::from(dst)..(usize::from(dst)+usize::from(m)).min(256){written[r]=true;} }
                Some(None)=>{},
                None=>return Err("V50 unknown scalar effect inside a loop body"),
            }
        }
        if loop_headers.insert(target,written).is_some() { return Err("V50 multiple loop backedges for one header"); }
    }
    let mut loop_snapshots: std::collections::HashMap<usize,([Option<u8>;256],[bool;256])> = std::collections::HashMap::new();
    let mut output=code.to_vec();let mut mapped=vec![None;origins.len()];let mut consumed_spans:Vec<(u8,u8)>=Vec::new();
    // PHOENIX_V70_DESC_LIFETIME: pending scalar-load tracking is per
    // register span, not global -- a transfer into one quad must not block
    // an unrelated consumer of an already-waited quad.
    let mut pending_regs=[false;256];let mut transfers:Vec<(usize,u8,u8,u8)>=Vec::new();
    let mut entry_word:[Option<u8>;256]=std::array::from_fn(|i|Some(i as u8));
    // PHOENIX_V70_EXEC_REGION: a compare + BranchExecZero pair opens a
    // structured divergent region. Transfers inside it are admitted (the
    // lifter executes tags in masked order); provenance written inside
    // merges conservatively at the target (written registers lose entry
    // identity on the skip path).
    let mut exec_region: Option<usize> = None;
    let mut exec_written = [false; 256];
    let mut prev_cmpx = false;
    // PHOENIX_V70_CMP_MIXED: a mixed VOP3 compare, optionally followed by a
    // masklogic-to-VCC, opens the same structured region shape as the
    // EXEC compare + BranchExecZero pair (the graphics lifter executes
    // both); provenance written inside merges conservatively at the target.
    let mut prev_mixed_cmp = false;
    let mut prev_vcc_masklogic = false;
    for item in &decoded {
        // Reserved compiler-transport encodings are never accepted as raw shader input.
        if matches!(item.instruction,Instruction::ScalarNop{cycles} if cycles>=0x8000){return Err("V58 internal transfer in input");}
        if exec_region == Some(item.offset) {
            for r in 0..256 {
                if exec_written[r] { entry_word[r] = None; known_zero[r] = false; }
            }
            exec_region = None;
        }
        if loop_headers.contains_key(&item.offset) {
            loop_snapshots.entry(item.offset).or_insert((entry_word,known_zero));
        }
        let is_vcc_masklogic = matches!(item.instruction, Instruction::NativeMaskLogic { dst: 106, .. });
        if let Instruction::BranchExecZero { target } = item.instruction {
            if !prev_cmpx || target <= item.offset { return Err("V50 relocation requires straight-line control flow"); }
            exec_region = Some(target);
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } if (prev_mixed_cmp || prev_vcc_masklogic) && target > item.offset) {
            exec_region = Some(item.branch_target().expect("decoded VCC branch target"));
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } if target > item.offset) {
            // V77-D: plain e32-compare VCC regions (no masklogic step)
            // take the same structured region; the lifter requires a
            // bound lane predicate and rejects otherwise.
            exec_region = Some(item.branch_target().expect("decoded VCC branch target"));
            exec_written = [false; 256];
        } else if matches!(item.instruction, Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } | Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } if target < item.offset) {
            // V77-D loop support: a proven backedge merges provenance
            // conservatively: SGPRs written in the body whose entry
            // identity or known-zero state changed since the header lose
            // it for the exit path; loop-invariant provenance survives.
            let target = item.branch_target().expect("decoded loop backedge target");
            let written = loop_headers.get(&target).ok_or("V50 loop backedge has no proven header")?;
            let (header_words, header_zero) = loop_snapshots.get(&target).ok_or("V50 loop header not reached in relocation scan")?;
            if pending_regs.iter().any(|p|*p) { return Err("V50 loop backedge with pending scalar load"); }
            for r in 0..256 {
                if written[r] && (entry_word[r] != header_words[r] || known_zero[r] != header_zero[r]) {
                    entry_word[r] = None;
                    known_zero[r] = false;
                }
            }
        } else if matches!(item.instruction, Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } if target > item.offset) {
            exec_region = Some(item.branch_target().expect("decoded SCC branch target"));
            exec_written = [false; 256];
        } else if let Instruction::Branch { target } = item.instruction {
            // V77-D: unconditional forward branch. Inside a structured
            // region it must jump to that region's target; outside, it
            // opens a region whose writes merge away at the target.
            if target <= item.offset { return Err("V50 backward unconditional branch is unsupported"); }
            if exec_region == Some(target) {
            } else if exec_region.is_none() {
                exec_region = Some(target);
                exec_written = [false; 256];
            } else {
                return Err("V50 unconditional branch crosses a structured region");
            }
        } else if item.branch_target().is_some() {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static FAIL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                if FAIL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!("[PHOENIX-V50-BRANCH-TRACE] at={:#x} instr={} target={:?} prev_cmpx={} prev_mixed={} prev_vcclogic={} exec_region={:?}", item.offset, item.instruction, item.branch_target(), prev_cmpx, prev_mixed_cmp, prev_vcc_masklogic, exec_region);
                }
            }
            return Err("V50 relocation requires straight-line control flow");
        }
        // V77-D: waits/nops/prefetches between a compare and its branch
        // do not disturb EXEC/VCC provenance; keep the prev flags sticky
        // across them instead of rejecting the straight-line shape.
        let benign = matches!(item.instruction,
            Instruction::WaitLoad | Instruction::WaitStore | Instruction::WaitScalarLoad
            | Instruction::NativeWaitCounts { .. } | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. })
            || matches!(item.instruction, Instruction::ScalarNop { cycles } if cycles < 0x8000);
        if !benign {
            if prev_cmpx && !matches!(item.instruction, Instruction::BranchExecZero { .. }) {
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    static FAIL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                    if FAIL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                        eprintln!("[PHOENIX-V50-CMPX-TRACE] at={:#x} instr={} prev_cmpx=1", item.offset, item.instruction);
                    }
                }
                return Err("V50 relocation requires straight-line control flow");
            }
            prev_cmpx = matches!(item.instruction, Instruction::NativeCmpxEqU32 { .. } | Instruction::NativeCmpxEqU32Mixed { .. } | Instruction::NativeCmpxF32 { .. });
            // V77-D: guest schedulers interleave ordinary vector work
            // between a mixed compare, its masklogic-to-VCC, and the
            // branch. The predicate lives in the lifter's SSA state
            // (lane_vcc + last_cmp_sdst, both enforced there), so these
            // flags stay sticky instead of demanding adjacency.
            if is_vcc_masklogic && prev_mixed_cmp { prev_vcc_masklogic = true; }
            if matches!(item.instruction, Instruction::NativeCmpVop3Mixed { .. }) { prev_mixed_cmp = true; }
        }
        // PHOENIX_V55_OPERANDS: both halves must trace to the same entry pair.
        let root_of=|base:u8|->Option<u8>{
            let lo=usize::from(base);if lo>=105{return None;}
            let origin=entry_word[lo]?;
            if origin>104||origin%2!=0{return None;}
            // Compact roots require an actual reaching zero in the high word.
            // For full-width roots, preserve the original pair identity rule.
            if compact_roots.contains(&origin){
                if !known_zero[lo+1]{return None;}
            }else if entry_word[lo+1]!=Some(origin+1){return None;}
            Some(origin)
        };
        match item.instruction{
            Instruction::ScalarBufferLoad{resource,..}|Instruction::BufferLoad{resource,..}=>{
                if pending_regs[usize::from(resource)..usize::from(resource)+4].iter().any(|p|*p){return Err("V50 descriptor consumed before scalar wait");}consumed_spans.push((resource,4));
            }
            Instruction::ImageSampleLz{resource,sampler,..}|Instruction::ImageSampleL{resource,sampler,..}|Instruction::NativeImageSample2d{resource,sampler,..}=>{
                if pending_regs[usize::from(resource)..usize::from(resource)+8].iter().any(|p|*p)||pending_regs[usize::from(sampler)..usize::from(sampler)+4].iter().any(|p|*p){return Err("V50 descriptor consumed before scalar wait");}consumed_spans.push((resource,8));consumed_spans.push((sampler,4));
            }
            Instruction::WaitScalarLoad|Instruction::NativeWaitCounts{lgkm:0,..}=>pending_regs=[false;256],
            Instruction::ScalarPointerLoad{dst,base,offset,dwords} if origins.iter().any(|o|o.base==base||root_of(base)==Some(o.base))=>{
                // Transfers inside an EXEC region are admitted: the lifter
                // executes the timed tag in masked order and writes merged
                // at the target hold a uniform descriptor value.
                if item.byte_len!=8 || offset%4!=0 || u16::from(dst)+u16::from(dwords)>106{return Err("V53 invalid table descriptor transfer shape");}
                let root=match root_of(base){
                    Some(root)=>root,
                    None=>{
                        phoenix_v56_pointer_trace(&decoded,item.offset,base,&entry_word,origins);
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some(){
                            static FAIL:std::sync::atomic::AtomicUsize=std::sync::atomic::AtomicUsize::new(0);
                            if FAIL.fetch_add(1,std::sync::atomic::Ordering::Relaxed)<32{
                                eprintln!("[PHOENIX-V57-ROOT-REJECT] at={:#x} base={} high_zero={} compact={:?}",item.offset,base,known_zero[usize::from(base)+1],compact_roots);
                            }
                        }
                        return Err("V57 unproved descriptor table pointer");
                    }
                };
                if !origins.iter().any(|o|o.base==root){return Err("V55 pointer aliases an undeclared table");}
                let end=offset.checked_add(u32::from(dwords)*4).ok_or("V50 descriptor transfer extent")?;
                let mut cursor=offset;let mut transfer=Vec::new();
                while cursor<end{
                    let (i,o)=origins.iter().enumerate().find(|(_,o)|o.base==root&&o.byte_offset==cursor).ok_or("V50 raw table load includes unknown data")?;
                    let target=u32::from(dst)+(cursor-offset)/4;
                    cursor=cursor.checked_add(u32::from(o.words)*4).ok_or("V50 descriptor extent")?;
                    if cursor>end||target%4!=0||target+u32::from(o.words)>106{return Err("V50 partial or unaligned descriptor transfer");}
                    let target=target as u8;
                    // PHOENIX_V70_DESC_LIFETIME: sequential rematerialization
                    // is legal in every overlap shape (the guest reloads a
                    // quad after its last consumer, reloads the same origin
                    // to a second destination, or overwrites half a quad
                    // with a narrower descriptor). Consumers already
                    // processed precede this transfer in stream order, and
                    // the timed tag (with its origin code) rebinds every
                    // consumer after it; partial overlaps are resolved by
                    // the lifter's origin-aware tag segments.
                    transfer.push((i,target));
                }
                if compact_roots.contains(&root)&&std::env::var_os("XENORA_SLOT86_TRACE").is_some(){
                    static ACCEPT:std::sync::atomic::AtomicUsize=std::sync::atomic::AtomicUsize::new(0);
                    if ACCEPT.fetch_add(1,std::sync::atomic::Ordering::Relaxed)<32{
                        eprintln!("[PHOENIX-V57-COMPACT-ROOT] at={:#x} root=s{} base=s{} byte_offset={} dwords={}",item.offset,root,base,offset,dwords);
                    }
                }
                let first_origin = transfer.first().map(|(i, _)| *i as u8).unwrap_or(0);
                // PHOENIX_V70_DESC_LIFETIME: the tag code rides in the s_nop
                // delay field (cycles 0..=7 static, 8+ dynamic); origins
                // beyond the code space are refused, never misbound.
                if first_origin > 7 { return Err("V50 descriptor origin code space exceeded"); }
                for (i,target) in transfer{mapped[i]=Some(target);}
                for r in usize::from(dst)..usize::from(dst)+usize::from(dwords){pending_regs[r]=true;}
                transfers.push((item.offset,dst,dwords,first_origin));
                // No guest bytes are modified. These two dwords are a lowered
                // IR transport for an operation represented by typed ABI state.
                // All actual resource data is still obtained at draw time.
                output[item.offset..item.offset+4].copy_from_slice(&0xbf800000u32.to_le_bytes());
                output[item.offset+4..item.offset+8].copy_from_slice(&(0xbf800000u32|u32::from(first_origin)).to_le_bytes());
            }
            _=>{}
        }
        // Detect modifications to an entry root pointer before its use.
        // Capture sources before overwriting destinations (including overlapping moves).
        let prior=entry_word;let prior_zero=known_zero;
        match phoenix_v56_sgpr_effect(item.instruction){
            Some(Some((dst,n)))=>{
                if exec_region.is_some(){ for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(256){exec_written[r]=true;} }
                for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(256){entry_word[r]=None;known_zero[r]=false;}
                match item.instruction{
                    Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst,src:ScalarSource::Register(src)} if dst<=105&&src<=105=>{
                        entry_word[usize::from(dst)]=prior[usize::from(src)];
                        known_zero[usize::from(dst)]=prior_zero[usize::from(src)];
                    },
                    Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst,src:ScalarSource::Immediate(0)} if dst<=105=>known_zero[usize::from(dst)]=true,
                    Instruction::NativeMaskPair{dst,src,wqm:false} if dst<=104&&src<=104=>{
                        let(d,a)=(usize::from(dst),usize::from(src));entry_word[d]=prior[a];entry_word[d+1]=prior[a+1];known_zero[d]=prior_zero[a];known_zero[d+1]=prior_zero[a+1];
                    }
                    _=>{},
                }
            }
            Some(None)=>{},
            None=>{if exec_region.is_some(){exec_written=[true;256];}entry_word.fill(None);known_zero.fill(false);},
        }
    }
    if mapped.iter().any(Option::is_some){
        if pending_regs.iter().any(|p|*p){return Err("V50 descriptor transfer without scalar wait");}
        // Initial descriptor ABI cannot model delayed overwrites of ordinary
        // scalar values. Reject any instruction that writes one of the mapped
        // destinations outside the recognized descriptor transfer itself.
        let normalized=xenora_decoder::decode(Architecture::Gfx1030,&output).map_err(|_|"V50 relocation output decode")?;
        let overlaps=|dst:u8,words:u8| origins.iter().enumerate().any(|(i,o)|mapped[i].is_some_and(|r|u16::from(dst)<u16::from(r)+u16::from(o.words)&&u16::from(r)<u16::from(dst)+u16::from(words)));
        let mut needs_timing=false;
        for item in &normalized{
            match phoenix_v56_sgpr_effect(item.instruction){
                Some(Some((dst,n))) if overlaps(dst,n)=>{
                    if !timed{return Err("V56 preloaded descriptor destination overwritten");}
                    needs_timing=true;
                }
                None=>return Err("V56 unknown scalar effect during descriptor relocation"),
                _=>{},
            }
        }
        if needs_timing{
            // Preserve the original byte extent. The reserved s_nop transport
            // denotes a proven descriptor transfer, not an actual guest NOP.
            // All real descriptor bytes still come from the typed draw binding.
            for &(at,dst,dwords,origin_idx) in &transfers{
                if !matches!(dwords,4|8|16)||u16::from(dst)+u16::from(dwords)>106{return Err("V58 invalid timed transfer");}
                let tag=0xbf808000u32|(u32::from(dwords)<<7)|u32::from(dst);
                output[at..at+4].copy_from_slice(&tag.to_le_bytes());
                output[at+4..at+8].copy_from_slice(&(0xbf800000u32|u32::from(origin_idx)).to_le_bytes());
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some(){
                    static COUNT:std::sync::atomic::AtomicUsize=std::sync::atomic::AtomicUsize::new(0);
                    if COUNT.fetch_add(1,std::sync::atomic::Ordering::Relaxed)<64{
                        eprintln!("[PHOENIX-V58-TIMED-TRANSFER] at={at:#x} dst=s{dst} dwords={dwords}");
                    }
                }
            }
        }
    }
    Ok((output,mapped))
}
#[cfg(test)]
#[test]
fn phoenix_v50_descriptor_provenance(){
    let words=|ws:&[u32]|ws.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let origins=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4},PhoenixV50DescriptorOrigin{base:8,byte_offset:16,words:4}];
    let code=words(&[0xf40c0004,0xfa000000,0xbf8cc07f,0xbf810000]);
    let (out,mapped)=phoenix_v50_descriptor_origins(&code,&origins).unwrap();
    assert_eq!(mapped,[Some(0),Some(4)]);assert_eq!(&out[..8],&words(&[0xbf800000,0xbf800000]));
    assert!(phoenix_v50_descriptor_origins(&code,&origins[..1]).is_err());
    let bad=words(&[0xf40c0004,0xfa000000,0xf4000006,0xfa000000,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bad,&origins).is_err());
    let plain=words(&[0xf4000306,0xfa000000,0xbf8cc07f,0xbf810000]);
    let (out,mapped)=phoenix_v50_descriptor_origins(&plain,&origins).unwrap();assert_eq!(out,plain);assert_eq!(mapped,[None,None]);
}

#[cfg(test)]
#[test]
fn phoenix_v70_relocation_exec_region(){
    let words=|ws:&[u32]|ws.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let origins=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4},PhoenixV50DescriptorOrigin{base:8,byte_offset:16,words:4}];
    // Transfer + wait, then compare/branch over two nops: relocation succeeds
    // and the straight-line transfer mapping is unchanged.
    let code=words(&[0xf40c0004,0xfa000000,0xbf8cc07f,0x7da40f08,0xbf880002,0xbf800000,0xbf800000,0xbf810000]);
    let (_,mapped)=phoenix_v50_descriptor_origins(&code,&origins).unwrap();
    assert_eq!(mapped,[Some(0),Some(4)]);
    // The same transfer inside the divergent region is refused.
    let inside=words(&[0x7da40f08,0xbf880002,0xf40c0004,0xfa000000,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&inside,&origins).is_err());
    // A branch with no preceding EXEC compare is refused.
    let bare=words(&[0xbf880002,0xbf800000,0xbf800000,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bare,&origins).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v77_relocation_loop_backedge(){
    let words=|ws:&[u32]|ws.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let origins=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4},PhoenixV50DescriptorOrigin{base:8,byte_offset:16,words:4}];
    // Transfer + wait, then a one-instruction loop (header nop at 0xc,
    // s_cbranch_vccz at 0x10 back to 0xc: imm = (0xc-(0x10+4))/4 = -2).
    let code=words(&[0xf40c0004,0xfa000000,0xbf8cc07f,0xbf800000,0xbf86fffe,0xbf810000]);
    let (_,mapped)=phoenix_v50_descriptor_origins(&code,&origins).unwrap();
    assert_eq!(mapped,[Some(0),Some(4)]);
    // A dynamic (soffset) pointer load inside the loop body stays in the
    // stream for the V66 pass: relocation admits it.
    let dynload=words(&[0xf40c0004,0xfa000000,0xbf8cc07f,0xf4080314,0x00000000,0xbf86fffd,0xbf810000]);
    let (_,mapped)=phoenix_v50_descriptor_origins(&dynload,&origins).unwrap();
    assert_eq!(mapped,[Some(0),Some(4)]);
    // An immediate-offset table transfer inside the loop body is refused.
    let bad=words(&[0xf40c0004,0xfa000000,0xbf8cc07f,0xf4000306,0xfa000000,0xbf86fffd,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bad,&origins).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_descriptor_independent_consumer(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let o=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4}];
    // First read is from s[0:3]. A later table transfer fills s[16:19],
    // not the already-consumed descriptor. No earlier write overlaps it.
    let code=raw(&[0xf4200500,0xfa000000,0xbf8cc07f,0xf4080404,0xfa000000,0xbf8cc07f,0xbf810000]);
    let (_,m)=phoenix_v50_descriptor_origins(&code,&o).unwrap();assert_eq!(m,[Some(16)]);
    // PHOENIX_V70_DESC_LIFETIME: the same quad fully rematerialized after
    // its consumer executed is sequential reuse, admitted and rebound by
    // the timed transfer tag (the former blanket V51 rejection is gone).
    let code=raw(&[0xf4200508,0xfa000000,0xbf8cc07f,0xf4080404,0xfa000000,0xbf8cc07f,0xbf810000]);
    let (_,m)=phoenix_v50_descriptor_origins(&code,&o).unwrap();assert_eq!(m,[Some(16)]);
}

#[cfg(test)]
#[test]
fn phoenix_v52_census_lists_every_bad_word() {
    let raw = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    // 0xbe8f047e is an unaligned SGPR pair, which V51 deliberately rejects.
    let (ok, bad) = phoenix_v52_census(&raw(&[0xbf800000, 0xbe8f047e, 0xbf810000]));
    assert_eq!(ok, 2);
    assert_eq!(bad.len(), 1);
    assert_eq!((bad[0].0, bad[0].1), (4, 0xbe8f047e));
    let (ok, bad) = phoenix_v52_census(&raw(&[0xbf800000, 0xbf810000]));
    assert_eq!((ok, bad.len()), (2, 0));
    assert!(phoenix_v52_census(&[]).1.is_empty());
    // A truncated trailing word must not panic or loop.
    let _ = phoenix_v52_census(&[0x00, 0x00, 0x80]);
    for (w, c) in [(0xbe8f047eu32, "SOP1"), (0xf4080404, "SMEM"), (0xd5510108, "VOP3"), (0xf8001c0f, "EXP"), (0xbf810000, "SOPP")] {
        assert_eq!(phoenix_v52_class(w), c);
    }
}

// PHOENIX_V55_OPERANDS: only fold an offset if the precise reaching value
// was established by a scalar MOV in this straight-line instruction stream.
// A loaded scalar, a nonuniform/control-flow value, or an unknown write is
// not substituted. The dynamic instruction stays in the stream in that case.
fn phoenix_v55_specialize_smem(code:&[u8])->Result<Vec<u8>,&'static str>{
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"V55 SMEM decode")?;
    let mut output=code.to_vec();
    if nodes.iter().any(|n|n.branch_target().is_some()){return Ok(output);}
    let mut known:[Option<u32>;128]=[None;128];
    for n in nodes {
        match n.instruction {
            Instruction::NativeScalarPointerLoadReg{dst,offset,soffset,dwords,..}=>{
                if let Some(total)=known[usize::from(soffset)].and_then(|x|x.checked_add(offset)).filter(|x|x%4==0&&*x<0x100000){
                    output[n.offset+4..n.offset+8].copy_from_slice(&(0xfa000000u32|total).to_le_bytes());
                }
                for r in usize::from(dst)..usize::from(dst)+usize::from(dwords){known[r]=None;}
            }
            Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst,src} if dst<=105=>{
                let value=match src{ScalarSource::Immediate(v)=>Some(v),ScalarSource::Register(r) if r<=105=>known[usize::from(r)],_=>None};
                known[usize::from(dst)]=value;
            }
            Instruction::ScalarPointerLoad{dst,dwords,..}|Instruction::ScalarBufferLoad{dst,dwords,..}=>{
                for r in usize::from(dst)..(usize::from(dst)+usize::from(dwords)).min(128){known[r]=None;}
            }
            Instruction::ScalarNop{..}|Instruction::InstructionPrefetch{..}|Instruction::VectorNop|
            Instruction::WaitScalarLoad|Instruction::NativeWaitCounts{..}|Instruction::EndProgram=>{},
            _=>match phoenix_v56_sgpr_effect(n.instruction){
                Some(None)=>{},
                Some(Some((dst,n)))=>for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(128){known[r]=None;},
                None=>known.fill(None),
            },
        }
    }
    Ok(output)
}
#[cfg(test)]
#[test]
fn phoenix_v55_smem_static_reaching_value(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    // s_mov_b32 s0, 16; s_load_dwordx4 s[12:15], s[40:41], s0
    let before=raw(&[0xbe800390,0xf4080314,0,0xbf8cc07f,0xbf810000]);
    let after=phoenix_v55_specialize_smem(&before).unwrap();
    assert_eq!(&after[8..12],&0xfa000010u32.to_le_bytes());
    assert_eq!(after.len(),before.len());
    let dynamic=raw(&[0xf4080314,0,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v55_specialize_smem(&dynamic).unwrap(),dynamic);
}

#[cfg(test)]
#[test]
fn phoenix_v55_descriptor_alias(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let o=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4}];
    // Copy s[8:9] to s[12:13], then load s[0:3] using the alias.
    let code=raw(&[0xbe8c0308,0xbe8d0309,0xf4080006,0xfa000000,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v50_descriptor_origins(&code,&o).unwrap().1,[Some(0)]);
    let bad=raw(&[0xbe8c0308,0xbe8d030a,0xf4080004,0xfa000000,0xbe880380,0xf4080004,0xfa000000,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bad,&o).is_err());
}

// PHOENIX_V56_SGPR_EFFECTS
// Some(None): no ordinary SGPR write. Some(Some): explicit destination span.
// None: unclassified effects, never use a guessed entry-root identity.
fn phoenix_v56_sgpr_effect(ins:Instruction)->Option<Option<(u8,u8)>> {
    match ins {
        Instruction::ScalarPointerLoad{dst,dwords,..}|
        Instruction::NativeScalarPointerLoadReg{dst,dwords,..}|
        Instruction::ScalarBufferLoad{dst,dwords,..}=>Some(Some((dst,dwords))),
        Instruction::NativeMaskPair{dst,..}|Instruction::NativeMaskLogic{dst,..}=>Some(Some((dst,2))),
        Instruction::NativeReadLane{dst,..}|Instruction::NativeReadFirstLane{dst,..}|Instruction::ScalarUnary{dst,..}|
        Instruction::ScalarAlu{dst,..}|Instruction::ScalarImmediate{dst,..}=>Some(Some((dst,1))),
        Instruction::VectorCarryVop3{sdst,..}|Instruction::VectorCompareVop3{sdst,..}|
        Instruction::VectorCompareVop3Pair{sdst,..}=>Some(Some((sdst,2))),
        Instruction::NativeCmpVop3Mixed{sdst,..}=>Some(Some((sdst,2))),
        Instruction::ScalarNop{..}|
        Instruction::VectorNop|
        Instruction::InstructionPrefetch{..}|
        Instruction::EndProgram|
        Instruction::WaitLoad|
        Instruction::WaitStore|
        Instruction::WaitScalarLoad|
        Instruction::NativeWaitCounts{..}|
        Instruction::MoveB32{..}|
        Instruction::VectorUnary{..}|
        Instruction::VectorSwap{..}|
        Instruction::VectorUnaryVop3{..}|
        Instruction::VectorIntegerMixedVop3{..}|
        Instruction::VectorIntegerTernaryVop3{..}|
        Instruction::VectorAluVop3{..}|
        Instruction::VectorBinaryMixedVop3{..}|
        Instruction::VectorBinaryVop3{..}|
        Instruction::VectorCndmaskVop3{..}|
        Instruction::VectorFloatAluVop3{..}|Instruction::NativeBinaryF32Vop3{..}|
        Instruction::VectorF16AluVop3{..}|
        Instruction::VectorLdexpF16Vop3{..}|
        Instruction::VectorPackF16Vop3{..}|
        Instruction::VectorF16TernaryVop3{..}|
        Instruction::VectorTernaryVop3{..}|
        Instruction::VectorPackedVop3{..}|
        Instruction::VectorPackedMadVop3{..}|
        Instruction::VectorPackedDotVop3{..}|
        Instruction::VectorPackedFloatVop3{..}|
        Instruction::VectorPackedFloatTernaryVop3{..}|
        Instruction::VectorAlu{..}|
        Instruction::VectorCompare{..}|
        Instruction::ScalarCompare{..}|
        Instruction::ScalarBitTest{..}|
        Instruction::ScalarImmediateCompare{..}|
        Instruction::NativeScalarAddF32{..}|
        Instruction::NativeCndmaskImmediate{..}|
        Instruction::NativeCmpxEqU32{..}|
        Instruction::NativeCmpxEqU32Mixed{..}|
        Instruction::BranchSccZero{..}|
        Instruction::BranchSccNonzero{..}|
        Instruction::BranchExecZero{..}|
        Instruction::BranchExecNonzero{..}|
        Instruction::BranchVccZero{..}|
        Instruction::BranchVccNonzero{..}|
        Instruction::Branch{..}|
        Instruction::NativeNullMove|
        Instruction::NativeFmacF32{..}|
        Instruction::NativeFmaF32{..}|
        Instruction::NativeFloatTriple{..}|
        Instruction::NativeFloatTripleMixed{..}|
        Instruction::NativeExpF32{..}|
        Instruction::NativeLogF32{..}|
        Instruction::NativeBufferLoad4Offset{..}|
        Instruction::NativeBufferLoad3{..}|
        Instruction::NativeImageStore{..}|
        Instruction::NativeSampleArrayL{..}|
        Instruction::NativeGather4Lz{..}|
        Instruction::NativeCompressedExport{..}|
        Instruction::NativeImageSample2d{..}|
        Instruction::BufferLoad{..}|
        Instruction::BufferStore{..}|
        Instruction::TypedBufferLoad{..}|
        Instruction::TypedBufferStore{..}|
        Instruction::BufferAtomicAdd{..}|
        Instruction::BufferAtomicCmpSwap{..}|
        Instruction::FlatLoadDword{..}|
        Instruction::FlatLoadDwordx4{..}|
        Instruction::FlatStoreDword{..}|
        Instruction::FlatStoreDwordx4{..}|
        Instruction::GlobalLoadDword{..}|
        Instruction::GlobalLoadDwordx4{..}|
        Instruction::GlobalStoreDword{..}|
        Instruction::GlobalStoreDwordx4{..}|
        Instruction::ScratchLoadUbyte{..}|
        Instruction::ScratchLoadSbyte{..}|
        Instruction::ScratchLoadUshort{..}|
        Instruction::ScratchLoadSshort{..}|
        Instruction::ScratchLoadDword{..}|
        Instruction::ScratchLoadDwordx2{..}|
        Instruction::ScratchLoadDwordx3{..}|
        Instruction::ScratchLoadDwordx4{..}|
        Instruction::ScratchStoreByte{..}|
        Instruction::ScratchStoreShort{..}|
        Instruction::ScratchStoreDword{..}|
        Instruction::ScratchStoreDwordx2{..}|
        Instruction::ScratchStoreDwordx3{..}|
        Instruction::ScratchStoreDwordx4{..}|
        Instruction::Interpolate{..}|
        Instruction::InterpolateMove{..}|
        Instruction::Export{..}|
        Instruction::ImageLoad{..}|
        Instruction::ImageLoadMip{..}|
        Instruction::ImageStore{..}|
        Instruction::ImageStoreMip{..}|
        Instruction::ImageGetResInfo{..}|
        Instruction::ImageSampleLz{..}|
        Instruction::ImageSampleL{..}|
        Instruction::ImageSampleB{..}|
        Instruction::ImageSampleD{..}|
        Instruction::ImageGather4{..}|
        Instruction::DataShareWrite{..}|
        Instruction::DataShareSwizzle{..}|
        Instruction::DataSharePermute{..}|
        Instruction::DataShareWriteAddTid{..}|
        Instruction::DataShareReadAddTid{..}|
        Instruction::DataShareWriteNarrow{..}|
        Instruction::DataShareWriteD16High{..}|
        Instruction::DataShareWriteWide{..}|
        Instruction::DataShareWrite2{..}|
        Instruction::DataShareWrite2Wide{..}|
        Instruction::DataShareRead{..}|
        Instruction::DataShareReadNarrow{..}|
        Instruction::DataShareReadD16{..}|
        Instruction::DataShareReadWide{..}|
        Instruction::DataShareRead2{..}|
        Instruction::DataShareRead2Wide{..}|
        Instruction::DataShareAtomicAdd{..}|
        Instruction::DataShareAtomicAddReturn{..}|
        Instruction::DataShareAtomicAddF32{..}|
        Instruction::DataShareAtomicBitwise{..}|
        Instruction::DataShareAtomicMinMax{..}|
        Instruction::DataShareAtomicArithmetic{..}|
        Instruction::DataShareAtomicExchange{..}|
        Instruction::DataShareAtomicExchange2{..}|
        Instruction::Barrier|Instruction::NativeRcpF32{..}|Instruction::NativeSqrtF32{..}|Instruction::NativeCosF32{..}|Instruction::NativeSinF32{..}=>Some(None),
        _=>None,
    }
}

// Limit evidence to 16 sites per process; thousands of identical PSO attempts
// must not generate an unbounded amount of output.
fn phoenix_v56_pointer_trace(nodes:&[xenora_decoder::DecodedInstruction],at:usize,base:u8,words:&[Option<u8>;256],origins:&[PhoenixV50DescriptorOrigin]){
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none(){return;}
    static COUNT:std::sync::atomic::AtomicUsize=std::sync::atomic::AtomicUsize::new(0);
    if COUNT.fetch_add(1,std::sync::atomic::Ordering::Relaxed)>=16{return;}
    let b=usize::from(base);
    eprintln!("[PHOENIX-V56-PROVENANCE] at={at:#x} base=s{base} identity={:?}/{:?} origins={origins:?}",words[b],words[b+1]);
    for n in nodes.iter().filter(|n|n.offset<at).rev().take(32).collect::<Vec<_>>().into_iter().rev(){
        eprintln!("[PHOENIX-V56-PREFIX] at={:#x} {:?}",n.offset,n.instruction);
    }
}

// PHOENIX_V70_READFIRSTLANE: the destination is an SGPR (like
// NativeReadLane), so overwriting it invalidates any descriptor identity
// tracked for that SGPR rather than for a VGPR of the same number.
#[cfg(test)]
#[test]
fn phoenix_v56_readfirstlane_is_sgpr_write(){
    assert_eq!(
        phoenix_v56_sgpr_effect(Instruction::NativeReadFirstLane{dst:1,src:VectorSource::Register(6)}),
        Some(Some((1,1)))
    );
}

#[cfg(test)]
#[test]
fn phoenix_v56_descriptor_survives_vector_work(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let roots=[PhoenixV50DescriptorOrigin{base:8,byte_offset:0,words:4}];
    // Copy the table pointer pair to s12:s13; unrelated v_mov must not erase it.
    let code=raw(&[0xbe8c0308,0xbe8d0309,0x7e040280,0xf4080006,0xfa000000,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v50_descriptor_origins(&code,&roots).unwrap().1,[Some(0)]);
    // A real modification to the low half is still rejected.
    let bad=raw(&[0xbe880380,0x7e040280,0xf4080004,0xfa000000,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v50_descriptor_origins(&bad,&roots).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v56_smem_constant_survives_vector_work(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let code=raw(&[0xbe800390,0x7e040280,0xf4080314,0,0xbf8cc07f,0xbf810000]);
    let specialized=phoenix_v55_specialize_smem(&code).unwrap();
    assert_eq!(&specialized[12..16],&0xfa000010u32.to_le_bytes());
    assert_eq!(specialized.len(),code.len());
}

#[cfg(test)]
#[test]
fn phoenix_v57_compact_root_zero_extension(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let o=[PhoenixV50DescriptorOrigin{base:8,byte_offset:32,words:4}];
    let code=raw(&[0xbe890380,0xf4080004,0xfa000020,0xbf8cc07f,0xbf810000]);
    let (out,map)=phoenix_v57_descriptor_origins(&code,&o,&[8]).unwrap();
    assert_eq!(map,[Some(0)]);
    assert_eq!(&out[4..12],&raw(&[0xbf800000,0xbf800000]));
    assert_eq!(&out[..4],&code[..4]);
    // Never reinterpret a full-width pointer as a compact one.
    assert!(phoenix_v50_descriptor_origins(&code,&o).is_err());
    let nonzero=raw(&[0xbe890381,0xf4080004,0xfa000020,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&nonzero,&o,&[8]).is_err());
    let low_overwritten=raw(&[0xbe880380,0xbe890380,0xf4080004,0xfa000020,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&low_overwritten,&o,&[8]).is_err());
    let high_unknown=raw(&[0xf4080004,0xfa000020,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&high_unknown,&o,&[8]).is_err());
    assert!(phoenix_v50_descriptor_origins(&high_unknown,&o).is_ok());
    assert!(phoenix_v57_descriptor_origins(&code,&o,&[10]).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v57_compact_root_copy(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let o=[PhoenixV50DescriptorOrigin{base:8,byte_offset:64,words:4}];
    let code=raw(&[0xbe890380,0xbe8c0308,0xbe8d0309,0x7e040280,0xf4080006,0xfa000040,0xbf8cc07f,0xbf810000]);
    assert_eq!(phoenix_v57_descriptor_origins(&code,&o,&[8]).unwrap().1,[Some(0)]);
}

#[cfg(test)]
#[test]
fn phoenix_v58_timed_descriptor_overlap(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let origins=[PhoenixV50DescriptorOrigin{base:8,byte_offset:32,words:4}];
    // s9=0 is needed for the compact root; the load then writes s8:s11.
    let code=raw(&[0xbe890380,0xf4080204,0xfa000020,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v57_descriptor_origins(&code,&origins,&[8]).is_err());
    let(out,map)=phoenix_v58_descriptor_origins(&code,&origins,&[8]).unwrap();
    assert_eq!(map,[Some(8)]);assert_eq!(out.len(),code.len());
    assert_eq!(&out[..4],&code[..4]);assert_eq!(&out[4..8],&0xbf808208u32.to_le_bytes());
    assert!(phoenix_v58_descriptor_origins(&out,&origins,&[8]).is_err());
    let bad=raw(&[0xbe890381,0xf4080204,0xfa000020,0xbf8cc07f,0xbf810000]);
    assert!(phoenix_v58_descriptor_origins(&bad,&origins,&[8]).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_wait_gate(){
    let code:Vec<u8>=[0xbf8c3f70u32,0xbf8cff0f,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(phoenix_v33b_graphics_code(&code,false).is_ok());
}

/// V60: collect actual indexed CBV consumer quads. No resource kind or stride
/// is inferred here; the loader must validate both against the used record.
pub fn phoenix_v60_indexed_resources(code:&[u8])->Result<std::collections::BTreeSet<u8>,&'static str>{
    let code=phoenix_v47_graphics_extent(code)?;
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"V60 indexed load decode")?;
    let mut out=std::collections::BTreeSet::new();
    for node in nodes{
        match node.instruction{
            Instruction::BufferLoad{resource,width:xenora_decoder::BufferLoadWidth::Dwordx4,..} if resource%4==0&&resource<=100=>{out.insert(resource);},
            Instruction::BufferLoad{..}=>return Err("V60 unsupported indexed buffer width/resource"),
            _=>{},
        }
    }
    Ok(out)
}
#[cfg(test)]
#[test]
fn phoenix_v60_indexed_census(){
    let code:Vec<u8>=[0xe0382000u32,0x80000a00,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    assert_eq!(phoenix_v60_indexed_resources(&code).unwrap().into_iter().collect::<Vec<_>>(),vec![0]);
    assert!(phoenix_v33b_graphics_code(&code,false).is_ok());
}

// Verify that a typed resource lifetime actually starts at a V58 transfer.
// A scalar constant may share physical SGPRs only when the decoded shader
// reaches a full descriptor replacement BEFORE any corresponding sample.
pub fn phoenix_v63_timed_sample_span(code:&[u8],base:u8,words:u8)->Result<bool,&'static str>{
    if !matches!(words,4|8)||u16::from(base)+u16::from(words)>106{return Err("V63 descriptor span");}
    let end=u16::from(base)+u16::from(words);
    let mut ready=false;let mut sampled=false;
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"V63 lifetime decode")?;
    for n in nodes{
        match n.instruction{
            Instruction::ScalarNop{cycles} if cycles&0xf000==0x8000=>{
                let first=cycles&127;let count=(cycles>>7)&31;
                if first<end&&u16::from(base)<first+count{
                    ready=first<=u16::from(base)&&first+count>=end;
                }
            }
            Instruction::ImageSampleLz{resource,sampler,..}|Instruction::ImageSampleL{resource,sampler,..}|Instruction::NativeImageSample2d{resource,sampler,..}=>{
                if (words==8&&resource==base)||(words==4&&sampler==base){
                    if !ready{return Ok(false);}sampled=true;
                }
            }
            _=>{},
        }
    }
    Ok(sampled)
}


#[cfg(test)]
#[test]
fn phoenix_v65_descriptor_census(){
    // s_buffer_load_dwordx4 s[8:11],s[0:3],s14; s_waitcnt; s_endpgm.
    let code:Vec<u8>=[0xf4280200u32,0x1c000000,0xbf8cc07f,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let (fixed,dynamic)=phoenix_v65_descriptor_contract(&code,true).unwrap();
    assert!(fixed.is_empty());assert_eq!(dynamic.into_iter().collect::<Vec<_>>(),vec![0]);
    assert!(phoenix_v45_descriptor_loads(&code).is_err());
}
