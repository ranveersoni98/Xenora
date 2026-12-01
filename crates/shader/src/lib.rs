// SPDX-License-Identifier: GPL-3.0-or-later

//! Verified compilation for Xenora's synthetic compute and graphics ABIs.

use std::collections::HashMap;
use std::fmt::{self, Write};

mod graphics;

pub use graphics::{PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};

pub use xenora_decoder::Architecture;

use xenora_decoder::{CompareRelation, Signedness, SoppControlOp};

use xenora_decoder::{
    DecodeError, DecodedInstruction, Instruction, PackedSelect, ScalarSource, ScalarUnaryOp,
    VectorAluOp, VectorAluVop3Op, VectorBinary, VectorCompareOp, VectorLowering, VectorPacked,
    VectorSource, VectorTernary, VectorUnary, VectorVcc,
    DecodeError, DecodedInstruction, Instruction, ScalarSource, ScalarUnaryOp, VectorAluOp,
    VectorAluVop3Op, VectorBinary, VectorCompareOp, VectorLowering, VectorSource, VectorTernary,
    VectorUnary, VectorVcc,
    VectorAluOp, VectorAluVop3Op, VectorBinary, VectorCompareOp, VectorF16TernaryVop3Op,
    VectorLowering, VectorPacked, VectorSource, VectorTernary, VectorUnary, VectorVcc,
};

/// SGPR index of `vcc_lo`.

const VCC_LO: usize = 106;

/// SGPR index of `vcc_hi`.

const VCC_HI: usize = 107;

/// SGPR index of `exec_lo`.

const EXEC_LO: usize = 126;

/// Entry point of all kernels produced by this compiler.

pub const ENTRY_POINT: &str = "xenora_compute";

const MAX_CODE_BYTES: usize = 1024;

#[derive(Debug)]

pub struct CompiledShader {
    pub disassembly: String,
    pub ir: String,
    pub msl: String,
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

#[derive(Clone, Copy)]

struct Value(usize);

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "t{}", self.0)
    }
}

enum Op {
    Load(BufferLoadWidth),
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
        exec: u32,
    },
}

impl Op {
    fn operands(self) -> Vec<Value> {
        match self {
            Self::Load(_) | Self::Constant(_) | Self::ScalarBranch { .. } => Vec::new(),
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
            Self::Store { value, .. } => vec![value],
            Self::LaneMask {
                src0, src1, high, ..
            } => {
                let mut operands = vec![src0, src1];
                if let Some((left, right)) = high {
                    operands.extend([left, right]);
                }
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
            Self::CarryMask { flag, .. } => vec![flag],
            Self::JoinRuntime {
                mask,
                fallthrough,
                taken,
                ..
            } => vec![mask, fallthrough, taken],
            Self::Reuse(source) => vec![source],
            Self::Sample { u, v, lod, .. } => vec![u, v, lod],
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
                    BufferLoadWidth::Dword => word,
                }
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
            Self::JoinRuntime {
                mask,
                fallthrough,
                taken,
                ..
            } => format!(
                "{} != 0u ? {} : {}",
                name(mask),
                name(fallthrough),
                name(taken)
            ),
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
            Self::ScalarBitTest {
                expected,
                low,
                high,
                bit_index,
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
            Self::Store(_)
            Self::Store { .. }
            | Self::ScalarBranch { .. }
            | Self::CarryMask { .. }
            | Self::LaneMask { .. }
            | Self::RuntimeElse { .. }
            | Self::RuntimeBranch { .. } => unreachable!("not a per-thread expression"),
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

#[derive(Clone, Copy, PartialEq, Eq)]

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

/// The compute and graphics emitters share this builder so the VOP1 unary

/// semantics have a single implementation; callers keep the value in a dword

/// slot and reinterpret it with `as_type` when a floating-point result is

/// needed.

fn unary_expression(operation: VectorUnary, src: &str) -> String {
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

fn vector_expression(operation: VectorBinary, left: &str, right: &str) -> String {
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

fn dot_helper_name(operation: VectorPacked) -> &'static str {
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

/// Every half is computed on `ushort` or a wider integer, so the 16-bit

/// results wrap at 16 bits unless CLAMP is set, in which case the integer

/// add and subtract forms saturate to their signed or unsigned range (guide

/// 6.5, printed page 48). The shifts read the low-half count from S0[3:0] and

/// the high-half count from S0[19:16] of the selected count half.

fn packed_expression(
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

fn packed_mad_expression(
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

/// Compiles explicitly tagged raw machine code to a synthetic Metal compute kernel.

/// Bind equal-length disjoint input and output word buffers and dispatch one

/// invocation per word in a one-dimensional grid. Equivalent to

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
    if options.fold_constants {
        fold_constant_ops(&mut operations);
    }
    // Fold first so a constant expression is `const.u32` before reuse. CSE does
    // not fold, and it does not turn those constants back into arithmetic.
    if options.eliminate_common_subexpressions {
        eliminate_common_subexpressions(&mut operations);
    }

    let disassembly = decoded.iter().map(|line| format!("{line}\n")).collect();
    let mut ir = String::new();
    let reads_grid = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::LaneMask { .. } | Op::CarryMask { .. } | Op::ScalarLoad { .. }
        )
    });
    let grid = if reads_grid {
        ",\n    uint grid [[threads_per_grid]]"
    } else {
        ""
    };
    let samples = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Sample { .. }));
    // A texture and sampler pair must precede the grid attribute, so the
    // parameter list is built in one piece instead of rewriting the signature.
    let sampled = if samples {
        "    texture2d<float, access::sample> tex0 [[texture(0)]],\n    sampler samp0 [[sampler(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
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
    if ternaries {
        helpers.push_str(MED3_F32_HELPERS);
    }
    if samples {
        helpers.push_str(SAMPLE_DOMAIN_HELPERS);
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
    let mut msl = format!(
        "#include <metal_stdlib>\nusing namespace metal;\n{helpers}kernel void {ENTRY_POINT}(\n    device const uint* input [[buffer(0)]],\n    device uint* output [[buffer(1)]],\n{sampled}    uint index [[thread_position_in_grid]]{grid}) {{\n"
    );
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
        )
    }) {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }
    // Wave-uniform values: identical in every lane of an RDNA wave.
    let mut uniform = Vec::with_capacity(operations.len());
    for (index, &(offset, operation)) in operations.iter().enumerate() {
        let dest = Value(index);
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load(_) | Op::MergeLanes { .. } | Op::VccArithmetic { .. } => false,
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
                };
                (
                    format!("{dest} = {mnemonic} input[index]"),
                    format!(
                        "uint {dest} = {};",
                        operation.expression(&thread, "index", "")
                    ),
                )
            }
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
            Op::CarryMask { flag, exec } => {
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
                    vec![flag],
                    |name| name(flag),
                );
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
                );
                continue;
            }
            Op::Store { value, width } => {
                let mnemonic = match width {
                    BufferStoreWidth::Byte => "store.u8",
                    BufferStoreWidth::Short => "store.u16",
                    BufferStoreWidth::Dword => "store.u32",
                };
                let statement = match width {
                    BufferStoreWidth::Byte => format!(
                        "output[index] = (output[index] & 0xffffff00u) | ({value} & 0xffu);"
                    ),
                    BufferStoreWidth::Short => format!(
                        "output[index] = (output[index] & 0xffff0000u) | ({value} & 0xffffu);"
                    ),
                    BufferStoreWidth::Dword => format!("output[index] = {value};"),
                };
                (format!("{mnemonic} output[index], {value}"), statement)
            }
            Op::Reuse(source) => (
                format!("{dest} = reuse.u32 {source}"),
                format!("uint {dest} = {source};"),
            ),
            Op::Sample {
                u,
                v,
                lod,
                component,
                explicit_lod,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (form, level, lod_check) = if explicit_lod {
                    (
                        "sample_l.2d.f32",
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
    })
}

/// Emit a Wave32 predicate mask without any cross-thread operation: the thread
/// recomputes the lane-dependent operands of each lane of its own RDNA wave
/// (dispatch indices `(index & ~31) + n`) from those lanes' input words.
/// Absent lanes of a final partial wave contribute 0.
fn emit_lane_mask(
    msl: &mut String,
    operations: &[(usize, Op)],
    uniform: &[bool],
    index: usize,
    exec: u32,
    mut pending: Vec<Value>,
    predicate: impl FnOnce(&dyn Fn(Value) -> String) -> String,
) {
    let mut cone = vec![false; index];
    while let Some(value) = pending.pop() {
        if uniform[value.0] || cone[value.0] {
            continue;
        }
        cone[value.0] = true;
        pending.extend(operations[value.0].1.operands());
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
    let _ = writeln!(
        msl,
        "        uint pass = {};\n        {dest} |= ((0x{exec:08x}u >> lane) & pass) << lane;\n    }}",
        predicate(&name)
    );
}

fn decode_fixture(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, CompileError> {
    if bytes.is_empty() || bytes.len() > MAX_CODE_BYTES || !bytes.len().is_multiple_of(4) {
        return Err(CompileError::InvalidLength { bytes: bytes.len() });
    }
    xenora_decoder::decode(architecture, bytes).map_err(CompileError::Decode)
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

/// MSL helpers for the sample domain check. Both compare raw bits, so the
/// check does not depend on the compiler's floating-point mode. A whole level
/// is -0.0 or the exact binary32 value of a level below `levels`, the domain
/// `xenora_ref::texture_sampling::lod_to_mip` accepts.
const SAMPLE_DOMAIN_HELPERS: &str = "static inline bool xenora_finite(uint bits) {\n    return (bits & 0x7f800000u) != 0x7f800000u;\n}\nstatic inline bool xenora_whole_level(uint bits, uint levels) {\n    if (bits == 0x80000000u) { return true; }\n    for (uint level = 0u; level < levels; ++level) {\n        if (bits == as_type<uint>(float(level))) { return true; }\n    }\n    return false;\n}\n";

/// MSL helpers for the integer CLAMP saturation of the packed forms (guide
/// 6.5, printed page 48): signed and unsigned 16-bit saturation of an exact
/// integer result.
const PACKED_SAT_HELPERS: &str = "static inline uint xenora_sat_i16(int v) {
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
const DOT_HELPERS: &str = "static inline uint xenora_sext16(uint v) {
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

fn lift(decoded: &[DecodedInstruction], code_len: usize) -> Result<Vec<(usize, Op)>, CompileError> {
    let mut operations = Vec::new();
    let mut registers = [None::<Value>; 256];
    let mut facts = Vec::<KnownBits>::new();
    let mut pending_load = None;
    let mut stored = false;
    let mut store_pending = false;
    let mut scalars = [ScalarValue::Uninitialized; 128];
    // For s8..s19, the byte offset of the `s_buffer_load_dwordx4` that last
    // wrote the register, or `None` after any other write. The image sample
    // requires the synthetic binding ABI's three descriptor loads.
    let mut descriptor_origin = [None::<u32>; 128];
    let mut exec = u32::MAX; // The fixture starts with full Wave32 EXEC.
    scalars[126] = ScalarValue::Known(exec);
    let mut scc = Scc::Uninitialized;
    let mut skip_before = 0;
    // VCC_LO can forward a lane-derived mask to its supported runtime consumers.
    let mut lane_vcc: Option<Value> = None;
    let mut region: Option<Region> = None;

    // Every decoded instruction must satisfy the fixture layout and binding
    // contract, even when a known branch skips it.
    for (index, instruction) in decoded.iter().enumerate() {
        let offset = instruction.offset;
        if let Some(target) = instruction.branch_target()
            && (target <= offset
                || decoded
                    .binary_search_by_key(&target, |instruction| instruction.offset)
                    .is_err())
        {
            return Err(CompileError::Verify {
                offset,
                reason: "branch target must be a forward instruction boundary",
            });
        }
        let reason = match instruction.instruction {
            Instruction::BufferLoad {
                index, resource, ..
            } if (index, resource) != (0, 0) => "unsupported resource or buffer index",
            Instruction::BufferStore {
                index, resource, ..
            } if (index, resource) != (0, 4) => "unsupported resource or buffer index",
            Instruction::ScalarBufferLoad { resource, .. } if resource != 0 => {
                "unsupported resource or buffer index"
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                "graphics instruction is unsupported in a compute fixture"
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            } if (resource, sampler) != (8, 16) => {
                "sampling outside synthetic resource binding ABI s[8:15] and s[16:19]"
            }
            Instruction::ImageSampleL {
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

    for instruction in decoded {
        let offset = instruction.offset;
        let error = |reason| CompileError::Verify { offset, reason };
        if let Some(Region {
            end,
            test,
            mask,
            before,
            fallthrough,
        }) = region.take_if(|region| offset >= region.end)
        {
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
        // docs/shaders/vector-compare.md section 6: checked whatever EXEC is.
        if let Some(region) = &mut region {
            // An `s_branch` that ends the fall-through part skips an `else`. The
            // `s_cbranch_vccz` contract has none.
            if let Instruction::Branch { target } = instruction.instruction
                && region.test == "scc0"
                && region.fallthrough.is_none()
                && offset + usize::from(instruction.byte_len) == region.end
            {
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
        if offset < skip_before {
            continue;
        }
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
                | Instruction::VectorUnaryVop3 { .. }
                | Instruction::VectorIntegerTernaryVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorAlu { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. } => continue,
                _ => {}
            }
        }
        if exec != u32::MAX
            && matches!(
                instruction.instruction,
                Instruction::BufferLoad { .. } | Instruction::BufferStore { .. }
            )
        {
            return Err(error("vector memory requires full Wave32 EXEC"));
        }
        if let Instruction::BufferLoad { resource, .. }
        | Instruction::BufferStore { resource, .. } = instruction.instruction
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
            Instruction::BufferLoad { data, width, .. } => {
                let slot = usize::from(data);
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                registers[slot] = None;
                pending_load = Some((slot, next));
                (None, Op::Load(width))
            }
            Instruction::BufferStore { data, width, .. } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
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
            Instruction::WaitStore => {
                store_pending = false;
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
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Register(src),
            } => {
                let value = read(src)?;
                let slot = usize::from(dst);
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
            } => {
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
                let (value, _, _) = op.evaluate(read_scalar(src)?, exec);
                if dst < 8 {
                    return Err(error("scalar move would modify a resource descriptor"));
                }
                if dst == 126 {
                    exec = value;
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
            | Instruction::BranchExecZero { .. }
            | Instruction::BranchVccZero { .. }
            | Instruction::WaitLoad
            | Instruction::EndProgram => {
                match instruction
                    .instruction
                    .sopp_control()
                    .expect("decoded SOPP control")
                {
                    SoppControlOp::WaitLoad => {
                        if let Some((register, value)) = pending_load.take() {
                            registers[register] = Some(value);
                        }
                        continue;
                    }
                    SoppControlOp::EndProgram => {
                        if !stored
                            || store_pending
                            || pending_load.is_some()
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
                            (SoppControlOp::BranchVccZero, Some(mask), _) => Some(("vccz", mask)),
                            (SoppControlOp::BranchSccZero, _, Scc::Runtime(value)) => {
                                Some(("scc0", value))
                            }
                            _ => None,
                        };
                        if let Some((test, mask)) = runtime {
                            if pending_load.is_some() {
                                return Err(error(
                                    "a runtime branch requires no outstanding vector load",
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
                                SoppControlOp::BranchSccZero => !scc
                                    .known("conditional branch reads uninitialized SCC")
                                    .map_err(error)?,
                                SoppControlOp::BranchVccZero => {
                                    let ScalarValue::Known(bits) = scalars[VCC_LO] else {
                                        return Err(error(
                                            "conditional branch reads uninitialized VCC_LO",
                                        ));
                                    };
                                    bits == 0
                                }
                                SoppControlOp::BranchExecZero => exec == 0,
                                SoppControlOp::WaitLoad | SoppControlOp::EndProgram => {
                                    unreachable!()
                                }
                            };
                            if taken {
                                skip_before = target;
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
                    } => (op.base(), dst, src0, src1),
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
                    operations.push((offset, Op::CarryMask { flag, exec }));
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
                            operations.push((offset, Op::CarryMask { flag, exec }));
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
                        old_src,
                        Some(old_dst),
                    )?);
                    registers[usize::from(src)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        old_dst,
                        Some(old_src),
                    )?);
                }
                continue;
            }
            Instruction::ImageSampleLz {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleL {
                dst, coord, dmask, ..
            } => {
                let first_slot = usize::from(dst);
                let end_slot = first_slot + dmask.count_ones() as usize;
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
                let explicit_lod =
                    matches!(instruction.instruction, Instruction::ImageSampleL { .. });
                let u = read(coord)?;
                let v = read(coord + 1)?;
                let lod = if explicit_lod {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0.0f32.to_bits()));
                    operations.push((offset, Op::Constant(0.0f32.to_bits())));
                    zero
                };
                // Guide Table 41, printed page 69: DMASK bit 0 = red, bit 1 =
                // green, bit 2 = blue, bit 3 = alpha; selected components are
                // written to consecutive destination VGPRs in that order.
                let components = (0..4u8).filter(|&component| dmask & (1 << component) != 0);
                for (slot, component) in (first_slot..end_slot).zip(components) {
                    if slot == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let sample = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        Op::Sample {
                            u,
                            v,
                            lod,
                            component,
                            explicit_lod,
                            exec,
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        sample,
                        registers[slot],
                    )?);
                }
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
        facts.push(value_bits);
        operations.push((offset, operation));
        if let Some(dest) = dest {
            let slot = usize::from(dest);
            if dest == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                return Err(error(
                    "instruction writes the index register or replaces a pending load",
                ));
            }
            registers[slot] = Some(merge_lanes(
                &mut operations,
                &mut facts,
                offset,
                exec,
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
        Op::Load(_) | Op::Constant(_) | Op::ScalarBranch { .. } => operation,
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
        Op::CarryMask { flag, exec } => Op::CarryMask {
            flag: map(flag),
            exec,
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
        Op::Sample {
            u,
            v,
            lod,
            component,
            explicit_lod,
            exec,
        } => Op::Sample {
            u: map(u),
            v: map(v),
            lod: map(lod),
            component,
            explicit_lod,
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
    active: Value,
    inactive: Option<Value>,
) -> Result<Value, CompileError> {
    if mask == u32::MAX {
        return Ok(active);
    }
    let inactive = inactive.ok_or(CompileError::Verify {
        offset,
        reason: "partial EXEC requires an initialized vector destination",
    })?;
    let next = Value(operations.len());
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

#[derive(Clone, Copy, PartialEq, Eq)]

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

fn vector_expression(operation: VectorBinary, left: &str, right: &str) -> String {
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

fn dot_helper_name(operation: VectorPacked) -> &'static str {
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

/// Every half is computed on `ushort` or a wider integer, so the 16-bit

/// results wrap at 16 bits unless CLAMP is set, in which case the integer

/// add and subtract forms saturate to their signed or unsigned range (guide

/// 6.5, printed page 48). The shifts read the low-half count from S0[3:0] and

/// the high-half count from S0[19:16] of the selected count half.

fn packed_expression(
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

fn packed_mad_expression(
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

/// Compiles explicitly tagged raw machine code to a synthetic Metal compute kernel.

/// Bind equal-length disjoint input and output word buffers and dispatch one

/// invocation per word in a one-dimensional grid. Equivalent to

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
    if options.fold_constants {
        fold_constant_ops(&mut operations);
    }
    // Fold first so a constant expression is `const.u32` before reuse. CSE does
    // not fold, and it does not turn those constants back into arithmetic.
    if options.eliminate_common_subexpressions {
        eliminate_common_subexpressions(&mut operations);
    }

    let disassembly = decoded.iter().map(|line| format!("{line}\n")).collect();
    let mut ir = String::new();
    let reads_grid = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::LaneMask { .. } | Op::CarryMask { .. } | Op::ScalarLoad { .. }
        )
    });
    let grid = if reads_grid {
        ",\n    uint grid [[threads_per_grid]]"
    } else {
        ""
    };
    let samples = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Sample { .. }));
    // A texture and sampler pair must precede the grid attribute, so the
    // parameter list is built in one piece instead of rewriting the signature.
    let sampled = if samples {
        "    texture2d<float, access::sample> tex0 [[texture(0)]],\n    sampler samp0 [[sampler(0)]],\n    device atomic_uint* fault [[buffer(2)]],\n"
    } else {
        ""
    };
    let ternaries = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::Ternary(_, _, _, _)));
    let dots = operations
        .iter()
        .any(|(_, operation)| matches!(operation, Op::PackedDot(..)));
    let f16 = operations
        .any(|(_, operation)| matches!(operation, Op::PackedF16 { .. } | Op::PackedF16Fma { .. }));
    let mut helpers = String::new();
    if ternaries {
        helpers.push_str(MED3_F32_HELPERS);
    }
    if samples {
        helpers.push_str(SAMPLE_DOMAIN_HELPERS);
    if dots {
        helpers.push_str(DOT_HELPERS);
    if f16 {
        helpers.push_str(F16_HELPERS);
    let saturating = operations.iter().any(|(_, operation)| {
        matches!(
            operation,
            Op::Packed {
                select: PackedSelect { clamp: true, .. },
                ..
            } | Op::PackedMad {
        )
    });
    if saturating {
        helpers.push_str(PACKED_SAT_HELPERS);
    let helpers = match (ternaries, samples) {
        (true, true) => format!("{MED3_F32_HELPERS}{SAMPLE_DOMAIN_HELPERS}"),
        (true, false) => MED3_F32_HELPERS.to_string(),
        (false, true) => SAMPLE_DOMAIN_HELPERS.to_string(),
        (false, false) => String::new(),
    };
    // Helper blocks are emitted only when the operations need them, so a
    // shader that just widens binary16 does not carry the packed arithmetic and
    // packed templates.
    let packed_f16 = operations
    let half_conversion = operations.iter().any(|(_, operation)| {
            Op::Unary(
                VectorUnary::ConvertF16ToF32
                    | VectorUnary::ConvertF32ToF16
                    | VectorUnary::ConvertF16ToU16
                    | VectorUnary::ConvertF16ToI16,
                _
    let integer_to_half = operations.iter().any(|(_, operation)| {
                VectorUnary::ConvertU16ToF16 | VectorUnary::ConvertI16ToF16,
    let med3_f16 = operations
        .any(|(_, operation)| matches!(operation, Op::Ternary(VectorTernary::Med3F16, _, _, _)));
    let ldexp_f16 = operations.iter().any(|(_, operation)| {
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_ldexp_f16()
    let half_binary = operations.iter().any(|(_, operation)| match operation {
        Op::Binary(Binary::Vector(operation), _, _) => operation.is_f16(),
        Op::Ternary(
            VectorTernary::FmaF16 | VectorTernary::Min3F16 | VectorTernary::Max3F16,
            _,
        ) => true,
        _ => false,
    let pkrtz = operations.iter().any(|(_, operation)| {
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_pkrtz()
    let half_fract = operations.iter().any(|(_, operation)| {
                VectorUnary::FractF16 | VectorUnary::FrexpMantF16 | VectorUnary::FrexpExpI16F16,
    if packed_f16 || integer_to_half || half_fract || half_binary || med3_f16 {
        helpers.push_str(F16_CLASSIFY_HELPERS);
    if packed_f16 || half_binary || med3_f16 {
        helpers.push_str(F16_ARITHMETIC_HELPERS);
    if packed_f16 {
        helpers.push_str(F16_PACKED_HELPERS);
    if integer_to_half {
        helpers.push_str(F16_INTEGER_HELPERS);
    if half_conversion {
        helpers.push_str(F16_CONVERSION_HELPERS);
    let half_rounding = operations.iter().any(|(_, operation)| {
                VectorUnary::TruncateF16
                    | VectorUnary::FloorF16
                    | VectorUnary::CeilingF16
                    | VectorUnary::RoundNearestEvenF16,
    if half_rounding {
        helpers.push_str(F16_ROUNDING_HELPERS);
    if half_fract {
        helpers.push_str(F16_FRACT_HELPERS);
    if pkrtz {
        helpers.push_str(PKRTZ_HELPERS);
    if ldexp_f16 {
        helpers.push_str(F16_LDEXP_HELPERS);
    if med3_f16 {
        helpers.push_str(F16_MED3_HELPERS);
    let f32_fract = operations.iter().any(|(_, operation)| {
                VectorUnary::FractF32 | VectorUnary::FrexpMantF32 | VectorUnary::FrexpExpI32F32,
    if f32_fract {
        helpers.push_str(F32_FRACT_HELPERS);
    let float_int = operations.iter().any(|(_, operation)| {
                VectorUnary::ConvertF32ToU32
                    | VectorUnary::ConvertF32ToI32
                    | VectorUnary::ConvertI4ToF32,
    if float_int {
        helpers.push_str(FLOAT_INT_HELPERS);
    let mut msl = format!(
        "#include <metal_stdlib>\nusing namespace metal;\n{helpers}kernel void {ENTRY_POINT}(\n    device const uint* input [[buffer(0)]],\n    device uint* output [[buffer(1)]],\n{sampled}    uint index [[thread_position_in_grid]]{grid}) {{\n"
    );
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
        )
    }) {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }
    // Wave-uniform values: identical in every lane of an RDNA wave.
    let mut uniform = Vec::with_capacity(operations.len());
    for (index, &(offset, operation)) in operations.iter().enumerate() {
        let dest = Value(index);
        uniform.push(match operation {
            Op::Constant(_) | Op::LaneMask { .. } | Op::CarryMask { .. } => true,
            Op::Load | Op::MergeLanes { .. } | Op::VccArithmetic { .. } => false,
            _ => operation.operands().iter().all(|value| uniform[value.0]),
        });
        let thread = |value: Value| value.to_string();
        let (step, statement) = match operation {
            Op::Load => (
                format!("{dest} = load.u32 input[index]"),
                format!(
                    "uint {dest} = {};",
                    operation.expression(&thread, "index", "")
                ),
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
            Op::CarryMask { flag, exec } => {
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
                    vec![flag],
                    |name| name(flag),
                );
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
                );
                continue;
            }
            Op::Store(value) => (
                format!("store.u32 output[index], {value}"),
                format!("output[index] = {value};"),
            ),
            Op::Reuse(source) => (
                format!("{dest} = reuse.u32 {source}"),
                format!("uint {dest} = {source};"),
            ),
            Op::Sample {
                u,
                v,
                lod,
                component,
                explicit_lod,
                exec,
            } => {
                let channel = ["r", "g", "b", "a"][usize::from(component)];
                let (form, level, lod_check) = if explicit_lod {
                    (
                        "sample_l.2d.f32",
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
    })
}

/// Emit a Wave32 predicate mask without any cross-thread operation: the thread
/// recomputes the lane-dependent operands of each lane of its own RDNA wave
/// (dispatch indices `(index & ~31) + n`) from those lanes' input words.
/// Absent lanes of a final partial wave contribute 0.
fn emit_lane_mask(
    msl: &mut String,
    operations: &[(usize, Op)],
    uniform: &[bool],
    index: usize,
    exec: u32,
    mut pending: Vec<Value>,
    predicate: impl FnOnce(&dyn Fn(Value) -> String) -> String,
) {
    let mut cone = vec![false; index];
    while let Some(value) = pending.pop() {
        if uniform[value.0] || cone[value.0] {
            continue;
        }
        cone[value.0] = true;
        pending.extend(operations[value.0].1.operands());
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
    let _ = writeln!(
        msl,
        "        uint pass = {};\n        {dest} |= ((0x{exec:08x}u >> lane) & pass) << lane;\n    }}",
        predicate(&name)
    );
}

fn decode_fixture(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, CompileError> {
    if bytes.is_empty() || bytes.len() > MAX_CODE_BYTES || !bytes.len().is_multiple_of(4) {
        return Err(CompileError::InvalidLength { bytes: bytes.len() });
    }
    xenora_decoder::decode(architecture, bytes).map_err(CompileError::Decode)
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

/// MSL helpers for the sample domain check. Both compare raw bits, so the
/// check does not depend on the compiler's floating-point mode. A whole level
/// is -0.0 or the exact binary32 value of a level below `levels`, the domain
/// `xenora_ref::texture_sampling::lod_to_mip` accepts.
const SAMPLE_DOMAIN_HELPERS: &str = "static inline bool xenora_finite(uint bits) {\n    return (bits & 0x7f800000u) != 0x7f800000u;\n}\nstatic inline bool xenora_whole_level(uint bits, uint levels) {\n    if (bits == 0x80000000u) { return true; }\n    for (uint level = 0u; level < levels; ++level) {\n        if (bits == as_type<uint>(float(level))) { return true; }\n    }\n    return false;\n}\n";

/// MSL helpers for the integer CLAMP saturation of the packed forms (guide
/// 6.5, printed page 48): signed and unsigned 16-bit saturation of an exact
/// integer result.
const PACKED_SAT_HELPERS: &str = "static inline uint xenora_sat_i16(int v) {
    int clamped = v < -32768 ? -32768 : (v > 32767 ? 32767 : v);
    return uint(as_type<ushort>(short(clamped)));
}
static inline uint xenora_sat_u16(ulong v) {
    return v > ulong(65535) ? 65535u : uint(v);
static inline uint xenora_sat_u16_signed(long v) {
    if (v < 0) { return 0u; }
    return v > 65535 ? 65535u : uint(v);
";

/// MSL helpers for the integer dot products (guide 12.10, printed pages
/// 164-165). Every lane is extracted with masks and sign-extended by an
/// unsigned multiply by an all-ones mask, then the products and the 32-bit
/// accumulator are added with wrapping `uint` arithmetic. No floating-point
/// operation is involved, so Metal math modes cannot change the result.
const DOT_HELPERS: &str = "static inline uint xenora_sext16(uint v) {
    return (v & 0xffffu) | (0xffff0000u * ((v >> 15u) & 1u));
static inline uint xenora_sext8(uint v) {
    return (v & 0xffu) | (0xffffff00u * ((v >> 7u) & 1u));
static inline uint xenora_sext4(uint v) {
    return (v & 0xfu) | (0xfffffff0u * ((v >> 3u) & 1u));
static inline uint xenora_dot2_i16(uint a, uint b, uint c) {
    return xenora_sext16(a) * xenora_sext16(b)
        + xenora_sext16(a >> 16u) * xenora_sext16(b >> 16u) + c;
static inline uint xenora_dot2_u16(uint a, uint b, uint c) {
    return (a & 0xffffu) * (b & 0xffffu) + (a >> 16u) * (b >> 16u) + c;
static inline uint xenora_dot4_i8(uint a, uint b, uint c) {
    return xenora_sext8(a) * xenora_sext8(b)
        + xenora_sext8(a >> 8u) * xenora_sext8(b >> 8u)
        + xenora_sext8(a >> 16u) * xenora_sext8(b >> 16u)
        + xenora_sext8(a >> 24u) * xenora_sext8(b >> 24u) + c;
static inline uint xenora_dot4_u8(uint a, uint b, uint c) {
    return (a & 0xffu) * (b & 0xffu)
        + ((a >> 8u) & 0xffu) * ((b >> 8u) & 0xffu)
        + ((a >> 16u) & 0xffu) * ((b >> 16u) & 0xffu)
        + ((a >> 24u) & 0xffu) * ((b >> 24u) & 0xffu) + c;
static inline uint xenora_dot8_i4(uint a, uint b, uint c) {
    return xenora_sext4(a) * xenora_sext4(b)
        + xenora_sext4(a >> 4u) * xenora_sext4(b >> 4u)
        + xenora_sext4(a >> 8u) * xenora_sext4(b >> 8u)
        + xenora_sext4(a >> 12u) * xenora_sext4(b >> 12u)
        + xenora_sext4(a >> 16u) * xenora_sext4(b >> 16u)
        + xenora_sext4(a >> 20u) * xenora_sext4(b >> 20u)
        + xenora_sext4(a >> 24u) * xenora_sext4(b >> 24u)
        + xenora_sext4(a >> 28u) * xenora_sext4(b >> 28u) + c;
static inline uint xenora_dot8_u4(uint a, uint b, uint c) {
    return (a & 0xfu) * (b & 0xfu)
        + ((a >> 4u) & 0xfu) * ((b >> 4u) & 0xfu)
        + ((a >> 8u) & 0xfu) * ((b >> 8u) & 0xfu)
        + ((a >> 12u) & 0xfu) * ((b >> 12u) & 0xfu)
        + ((a >> 16u) & 0xfu) * ((b >> 16u) & 0xfu)
        + ((a >> 20u) & 0xfu) * ((b >> 20u) & 0xfu)
        + ((a >> 24u) & 0xfu) * ((b >> 24u) & 0xfu)
        + ((a >> 28u) & 0xfu) * ((b >> 28u) & 0xfu) + c;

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
const F16_HELPERS: &str = "static inline bool xenora_f16_nan(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) != 0u;
static inline bool xenora_f16_inf(uint h) {
    return ((h >> 10u) & 0x1fu) == 0x1fu && (h & 0x3ffu) == 0u;
static inline bool xenora_f16_zero(uint h) {
    return (h & 0x7fffu) == 0u;
static inline uint xenora_f16_sign(uint h) {
    return h & 0x8000u;
static inline ulong xenora_f16_mag(uint h) {
    uint e = (h >> 10u) & 0x1fu;
    uint f = h & 0x3ffu;
    return e == 0u ? ulong(f) : ulong(1024u + f);
static inline int xenora_f16_expval(uint h) {
    return e == 0u ? -24 : int(e) - 25;
static inline uint xenora_f16_msb(ulong v) {
    ulong hi = v >> 32;
    if (hi != ulong(0)) { return 32u + 31u - clz(uint(hi)); }
    return 31u - clz(uint(v));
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
        if (mant == ulong(0x800)) { mant = ulong(0x400); e += 1; }
        return s | (uint(e + 15) << 10u) | uint(mant & ulong(0x3ff));
    int shift = exp + 24;
    ulong value = ulong(0);
    if (shift >= 0) {
        value = mag << uint(shift);
        uint d = uint(-shift);
        if (d < 64u) {
            ulong v = mag >> d;
            if (rem > mid || (rem == mid && (v & ulong(1)) == ulong(1))) { v += ulong(1); }
            value = v;
    if (value > ulong(1023)) { return s | 0x0400u; }
    return s | uint(value);
static inline uint xenora_f16_add(uint a, uint b) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b)) { return 0x7e00u; }
    if (xenora_f16_inf(a) || xenora_f16_inf(b)) {
        if (xenora_f16_inf(a) && xenora_f16_inf(b) && xenora_f16_sign(a) != xenora_f16_sign(b)) { return 0x7e00u; }
        return xenora_f16_inf(a) ? a : b;
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) {
        return (xenora_f16_sign(a) != 0u && xenora_f16_sign(b) != 0u) ? 0x8000u : 0u;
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
static inline uint xenora_f16_mul(uint a, uint b) {
    bool sign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
        if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return 0x7e00u; }
        return sign ? 0xfc00u : 0x7c00u;
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) { return sign ? 0x8000u : 0u; }
    return xenora_f16_round(sign ? 1u : 0u, xenora_f16_mag(a) * xenora_f16_mag(b),
                            xenora_f16_expval(a) + xenora_f16_expval(b));
static inline uint xenora_f16_fma(uint a, uint b, uint c) {
    if (xenora_f16_nan(a) || xenora_f16_nan(b) || xenora_f16_nan(c)) { return 0x7e00u; }
    bool psign = (xenora_f16_sign(a) != 0u) != (xenora_f16_sign(b) != 0u);
        if (xenora_f16_inf(c) && (xenora_f16_sign(c) != 0u) != psign) { return 0x7e00u; }
        return psign ? 0xfc00u : 0x7c00u;
    if (xenora_f16_inf(c)) { return c; }
    if (xenora_f16_zero(a) || xenora_f16_zero(b)) {
        return xenora_f16_add(psign ? 0x8000u : 0u, c);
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
static inline bool xenora_f16_mag_less(uint a, uint b) {
    if (xenora_f16_inf(a)) { return false; }
    if (xenora_f16_inf(b)) { return true; }
    ulong ma = xenora_f16_mag(a);
    ulong mb = xenora_f16_mag(b);
    if (ma == ulong(0) || mb == ulong(0)) { return ma < mb; }
    if (ea == eb) { return ma < mb; }
    if (ea > eb) { return (ma << uint(ea - eb)) < mb; }
    return ma < (mb << uint(eb - ea));
static inline bool xenora_f16_less(uint a, uint b) {
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return false; }
    if (sa != sb) { return sa; }
    if (sa) { return xenora_f16_mag_less(b, a); }
    return xenora_f16_mag_less(a, b);
static inline uint xenora_f16_min(uint a, uint b) {
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a | b; }
    return xenora_f16_less(a, b) ? a : b;
static inline uint xenora_f16_max(uint a, uint b) {
    if (xenora_f16_zero(a) && xenora_f16_zero(b)) { return a & b; }
    return xenora_f16_less(a, b) ? b : a;
static inline uint xenora_f16_neg(uint v, uint neg) {
    return neg != 0u ? (v ^ 0x8000u) : v;
static inline uint xenora_f16_pick(uint v, uint high) {
    return high != 0u ? (v >> 16u) : (v & 0xffffu);
static inline uint xenora_f16_clamp01(uint v) {
    uint raised = xenora_f16_max(0x0000u, v);
    return xenora_f16_min(0x3c00u, raised);
static inline uint xenora_pk_f16_add(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint al = xenora_f16_neg(xenora_f16_pick(a, sel_lo & 1u), lo & 1u);
    uint bl = xenora_f16_neg(xenora_f16_pick(b, (sel_lo >> 1u) & 1u), (lo >> 1u) & 1u);
    uint ah = xenora_f16_neg(xenora_f16_pick(a, sel_hi & 1u), hi & 1u);
    uint bh = xenora_f16_neg(xenora_f16_pick(b, (sel_hi >> 1u) & 1u), (hi >> 1u) & 1u);
    uint low = xenora_f16_add(al, bl);
    uint high = xenora_f16_add(ah, bh);
    if (clamp01 != 0u) { low = xenora_f16_clamp01(low); high = xenora_f16_clamp01(high); }
    return low | (high << 16u);
static inline uint xenora_pk_f16_mul(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint low = xenora_f16_mul(al, bl);
    uint high = xenora_f16_mul(ah, bh);
static inline uint xenora_pk_f16_min(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint low = xenora_f16_min(al, bl);
    uint high = xenora_f16_min(ah, bh);
static inline uint xenora_pk_f16_max(uint a, uint b, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint low = xenora_f16_max(al, bl);
    uint high = xenora_f16_max(ah, bh);
static inline uint xenora_pk_f16_fma(uint a, uint b, uint c, uint lo, uint hi, uint sel_lo, uint sel_hi, uint clamp01) {
    uint cl = xenora_f16_neg(xenora_f16_pick(c, (sel_lo >> 2u) & 1u), (lo >> 2u) & 1u);
    uint ch = xenora_f16_neg(xenora_f16_pick(c, (sel_hi >> 2u) & 1u), (hi >> 2u) & 1u);
    uint low = xenora_f16_fma(al, bl, cl);
    uint high = xenora_f16_fma(ah, bh, ch);




/// MSL helpers for the binary16 rounding-to-integral forms (guide 12.8,
/// printed page 148): the printed trunc/floor/ceil/round-to-nearest-even
/// pseudocode evaluated exactly on the binary16 fields.
const F16_ROUNDING_HELPERS: &str =
    "static inline uint xenora_f16_from_integer(uint sign, uint magnitude) {
    if (magnitude == 0u) { return sign; }
    uint top = 31u - clz(magnitude);
    uint fraction = top <= 10u ? ((magnitude << (10u - top)) & 0x3ffu) : 0u;
    return sign | ((top + 15u) << 10u) | fraction;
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
        uint mid = 1u << (drop - 1u);
        magnitude = whole + ((frac > mid || (frac == mid && (whole & 1u) == 1u)) ? 1u : 0u);
    uint result_sign = negative ? 0x8000u : 0u;
    return xenora_f16_from_integer(result_sign, magnitude);

/// MSL helper for the packed binary32-to-binary16 conversion with
/// round-toward-zero (guide 12.7, printed page 135).
const PKRTZ_HELPERS: &str = "static inline uint xenora_f32_to_f16_rtz(uint bits) {
    uint sign = bits >> 31u;
    uint e = (bits >> 23u) & 0xffu;
    uint f = bits & 0x7fffffu;
    if (e == 255u) {
        if (f != 0u) { return 0x7e00u; }
        return (sign << 15u) | 0x7c00u;
    if (e == 0u) { return sign << 15u; }
    int eu = int(e) - 127;
    if (eu > 15) { return (sign << 15u) | 0x7c00u; }
    uint sig = f | 0x800000u;
    if (eu >= -14) {
        uint e16 = uint(eu + 15);
        uint mant = (sig >> 13u) & 0x3ffu;
        return (sign << 15u) | (e16 << 10u) | mant;
    int shift = -eu - 1;
    uint value = shift >= 32 ? 0u : (sig >> uint(shift));
    return (sign << 15u) | (value & 0xffffu);
static inline uint xenora_pkrtz_f16(uint first, uint second) {
    return xenora_f32_to_f16_rtz(first) | (xenora_f32_to_f16_rtz(second) << 16u);

/// MSL helpers for the binary16 fractional part and free-exponent forms (guide
/// 12.8, printed pages 148-149): the exact residual rounded once through the
/// shared binary16 round kernel, the normalized binary significant and the
/// two's-complement free exponent.
const F16_FRACT_HELPERS: &str = "static inline uint xenora_f16_fract(uint h) {
    if (e == 31u) { return 0x7e00u; }
        if (f == 0u) { return 0u; }
        if (sign == 0u) { return bits; }
        return xenora_f16_round(0u, ulong((1u << 24u) - f), -24);
    if (eu >= 11) { return 0u; }
    uint rem = mag & ((1u << drop) - 1u);
    if (rem == 0u) { return 0u; }
    if (sign == 0u) { return xenora_f16_round(0u, ulong(rem), eu - 10); }
    return xenora_f16_round(0u, ulong((1u << drop) - rem), eu - 10);
static inline uint xenora_f16_frexp_mant(uint h) {
    if (e == 31u) { return bits; }
        uint sig = f;
        while ((sig & 0x400u) == 0u) { sig <<= 1u; }
        return sign | (14u << 10u) | (sig & 0x3ffu);
    return sign | (14u << 10u) | f;
static inline uint xenora_f16_frexp_exp(uint h) {
    if (e == 31u) { return 0u; }
        int shift = 0;
        while ((f & 0x400u) == 0u) { f <<= 1u; shift += 1; }
        int exponent = -13 - shift;
        return uint(exponent) & 0xffffu;
    int exponent = int(e) - 14;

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
            ulong rem = mag & ((1ul << d) - 1ul);
            ulong mid = 1ul << (d - 1u);
            if (rem > mid || (rem == mid && (mant & 1ul) == 1ul)) { mant += 1ul; }
        if (mant == (1ul << 24)) { mant >>= 1; e += 1; }
        return sign | (uint(e + 127) << 23) | (uint(mant) & 0x7fffffu);
    int shift = exp + 149;
    if (shift < 0 || shift >= 64) { return sign; }
    ulong value = mag >> uint(shift);
    if (shift > 0) {
        ulong rem = mag & ((1ul << uint(shift)) - 1ul);
        ulong mid = 1ul << uint(shift - 1);
        if (rem > mid || (rem == mid && (value & 1ul) == 1ul)) { value += 1ul; }
    return sign | uint(value);
static inline uint xenora_f32_fract(uint bits) {
    if (e == 255u) { return 0x7fc00000u; }
        return 0x3f800000u;
    if (eu >= 23) { return 0u; }
    ulong mag = ulong(f | 0x800000u);
    if (sign == 0u) {
        if (eu < 0) { return bits; }
        uint drop = uint(23 - eu);
        ulong rem = mag & ((1ul << drop) - 1ul);
        if (rem == 0ul) { return 0u; }
        return xenora_f32_from_parts(0u, rem, eu - 23);
    if (eu <= -26) { return 0x3f800000u; }
    ulong residual = (1ul << drop) - rem;
    return xenora_f32_from_parts(0u, residual, eu - 23);
static inline uint xenora_f32_frexp_mant(uint bits) {
    uint sign = bits & 0x80000000u;
    if (e == 255u) { return bits; }
        while ((sig & 0x800000u) == 0u) { sig <<= 1u; }
        return sign | (126u << 23u) | (sig & 0x7fffffu);
    return sign | (126u << 23u) | f;
static inline uint xenora_f32_frexp_exp(uint bits) {
    if (e == 255u) { return 0u; }
        while ((f & 0x800000u) == 0u) { f <<= 1u; shift += 1; }
        return uint(-125 - shift);
    return uint(int(e) - 126);

/// MSL helpers for the binary32-to-integer and 4-bit offset conversions
/// (guide 12.8, printed pages 138-139): truncation toward zero, saturation of
/// out-of-range values and infinity, NaN to zero, and the exact 4-bit table.
const FLOAT_INT_HELPERS: &str = "static inline uint xenora_f32_to_i32(uint bits) {
    uint raw_exp = (bits >> 23u) & 0xffu;
    uint fraction = bits & 0x7fffffu;
    if (raw_exp == 255u) {
        if (fraction != 0u) { return 0u; }
        return sign != 0u ? 0x80000000u : 0x7fffffffu;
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
    if (value > 0x7ffffffful) { return 0x7fffffffu; }
    return uint(value);
static inline uint xenora_f32_to_u32(uint bits) {
        return sign != 0u ? 0u : 0xffffffffu;
    if (raw_exp == 0u || sign != 0u) { return 0u; }
    if (exponent >= 32) { return 0xffffffffu; }
    return value > 0xfffffffful ? 0xffffffffu : uint(value);
static inline uint xenora_i4_to_f32(uint v) {
    uint nibble = v & 0xfu;
    if (nibble == 0u) { return 0u; }
    uint sign = (nibble & 0x8u) << 28u;
    uint magnitude = (nibble & 0x8u) != 0u ? (0x10u - nibble) : nibble;
    uint exponent = uint(123 + int(top));
    uint fraction = (magnitude << (23u - top)) & 0x7fffffu;
    return sign | (exponent << 23u) | fraction;

/// MSL classification and round-to-nearest-even helpers for binary16 values: sign, magnitude, exponent, NaN/infinity/zero tests and the shared rounding kernel.
const F16_CLASSIFY_HELPERS: &str = "static inline bool xenora_f16_nan(uint h) {
}";

/// MSL exact binary16 arithmetic helpers (add, multiply, fused multiply-add, ordered compare, minimum and maximum) built on the classification/rounding block.
const F16_LDEXP_HELPERS: &str =
    "static inline uint xenora_f16_ldexp(uint bits, uint exponent_bits) {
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
    if (q >= 1024u) { return sign | 0x0400u; }
    return sign | q;

/// MSL helpers for the packed binary16 forms: per-half negate and selection, the [0.0, 1.0] clamp and the two- and three-source packed templates.
const F16_ARITHMETIC_HELPERS: &str = "static inline uint xenora_f16_add(uint a, uint b) {

const F16_MED3_HELPERS: &str = "static inline uint xenora_f16_med3(uint a, uint b, uint c) {
    uint high = xenora_f16_max(xenora_f16_max(a, b), c);
    if (high == a) { return xenora_f16_max(b, c); }
    if (high == b) { return xenora_f16_max(a, c); }
    return xenora_f16_max(a, b);

const F16_PACKED_HELPERS: &str = "static inline uint xenora_f16_neg(uint v, uint neg) {

/// MSL integer-only binary16/binary32 and binary16/integer conversion helpers (guide 12.8).
const F16_CONVERSION_HELPERS: &str = "static inline uint xenora_f16_to_f32(uint h) {
    uint sign = (bits & 0x8000u) << 16u;
        if (f == 0u) { return sign; }
        int exp = -14;
        while ((f & 0x400u) == 0u) { f <<= 1u; exp -= 1; }
        return sign | (uint(exp + 127) << 23u) | ((f & 0x3ffu) << 13u);
    if (e == 31u) { return sign | 0x7f800000u | (f << 13u); }
    return sign | ((e + 127u - 15u) << 23u) | (f << 13u);
static inline uint xenora_f32_to_f16(uint bits) {
    uint sign = (bits >> 16u) & 0x8000u;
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
    int shift = -exp - 1;
    uint value = 0u;
    bool guard = false;
    bool sticky = false;
    if (shift >= 32) {
        sticky = significand != 0u;
        uint sh = uint(shift);
        value = significand >> sh;
        if (sh > 0u) {
            guard = ((significand >> (sh - 1u)) & 1u) == 1u;
            sticky = (significand & ((1u << (sh - 1u)) - 1u)) != 0u;
    if (guard && (sticky || (value & 1u) == 1u)) { value += 1u; }
    return sign | (value & 0xffffu);
static inline uint xenora_f16_to_u16(uint h) {
    uint raw_exp = (bits >> 10u) & 0x1fu;
    if (raw_exp == 31u) {
        return (bits & 0x8000u) != 0u ? 0u : 65535u;
    if ((bits & 0x8000u) != 0u) { return 0u; }
    int exp = int(raw_exp) - 15;
    ulong magnitude = ulong(fraction | 0x400u);
    int shift = 10 - exp;
    ulong value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
    return value > 65535ul ? 65535u : uint(value);
static inline uint xenora_f16_to_i16(uint h) {
    bool negative = (bits & 0x8000u) != 0u;
        return negative ? 0x8000u : 0x7fffu;
    long value = 0;
    if (raw_exp != 0u) {
        long magnitude = long(fraction | 0x400u);
        value = shift > 0 ? (magnitude >> uint(shift)) : (magnitude << uint(-shift));
        if (negative) { value = -value; }
    if (value > 32767) { value = 32767; }
    if (value < -32768) { value = -32768; }
    return uint(value) & 0xffffu;

/// MSL 16-bit integer to binary16 helpers; they use the shared rounding kernel from the classification block.
const F16_INTEGER_HELPERS: &str = "static inline uint xenora_u16_to_f16(uint v) {
    return xenora_f16_round(0u, ulong(v & 0xffffu), 0);
static inline uint xenora_i16_to_f16(uint v) {
    uint bits = v & 0xffffu;
    ulong mag = sign != 0u ? ulong((~bits + 1u) & 0xffffu) : ulong(bits);
    return xenora_f16_round(sign, mag, 0);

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

fn lift(decoded: &[DecodedInstruction], code_len: usize) -> Result<Vec<(usize, Op)>, CompileError> {
    let mut operations = Vec::new();
    let mut registers = [None::<Value>; 256];
    let mut facts = Vec::<KnownBits>::new();
    let mut pending_load = None;
    let mut stored = false;
    let mut store_pending = false;
    let mut scalars = [ScalarValue::Uninitialized; 128];
    // For s8..s19, the byte offset of the `s_buffer_load_dwordx4` that last
    // wrote the register, or `None` after any other write. The image sample
    // requires the synthetic binding ABI's three descriptor loads.
    let mut descriptor_origin = [None::<u32>; 128];
    let mut exec = u32::MAX; // The fixture starts with full Wave32 EXEC.
    scalars[126] = ScalarValue::Known(exec);
    let mut scc = Scc::Uninitialized;
    let mut skip_before = 0;
    // VCC_LO can forward a lane-derived mask to its supported runtime consumers.
    let mut lane_vcc: Option<Value> = None;
    let mut region: Option<Region> = None;

    // Every decoded instruction must satisfy the fixture layout and binding
    // contract, even when a known branch skips it.
    for (index, instruction) in decoded.iter().enumerate() {
        let offset = instruction.offset;
        if let Some(target) = instruction.branch_target()
            && (target <= offset
                || decoded
                    .binary_search_by_key(&target, |instruction| instruction.offset)
                    .is_err())
        {
            return Err(CompileError::Verify {
                offset,
                reason: "branch target must be a forward instruction boundary",
            });
        }
        let reason = match instruction.instruction {
            Instruction::BufferLoadDword {
                index, resource, ..
            } if (index, resource) != (0, 0) => "unsupported resource or buffer index",
            Instruction::BufferStoreDword {
                index, resource, ..
            } if (index, resource) != (0, 4) => "unsupported resource or buffer index",
            Instruction::ScalarBufferLoad { resource, .. } if resource != 0 => {
                "unsupported resource or buffer index"
            }
            Instruction::Export { .. } | Instruction::Interpolate { .. } => {
                "graphics instruction is unsupported in a compute fixture"
            }
            Instruction::ImageSampleLz {
                resource, sampler, ..
            } if (resource, sampler) != (8, 16) => {
                "sampling outside synthetic resource binding ABI s[8:15] and s[16:19]"
            }
            Instruction::ImageSampleL {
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

    for instruction in decoded {
        let offset = instruction.offset;
        let error = |reason| CompileError::Verify { offset, reason };
        if let Some(Region {
            end,
            test,
            mask,
            before,
            fallthrough,
        }) = region.take_if(|region| offset >= region.end)
        {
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
        // docs/shaders/vector-compare.md section 6: checked whatever EXEC is.
        if let Some(region) = &mut region {
            // An `s_branch` that ends the fall-through part skips an `else`. The
            // `s_cbranch_vccz` contract has none.
            if let Instruction::Branch { target } = instruction.instruction
                && region.test == "scc0"
                && region.fallthrough.is_none()
                && offset + usize::from(instruction.byte_len) == region.end
            {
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
        if offset < skip_before {
            continue;
        }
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
                Instruction::MoveB32 { .. }
                | Instruction::VectorAluVop3 { .. }
                | Instruction::VectorFloatAluVop3 { .. }
                | Instruction::VectorTernaryVop3 { .. }
                | Instruction::VectorAlu { .. }
                | Instruction::VectorUnary { .. }
                | Instruction::VectorSwap { .. } => continue,
                _ => {}
            }
        }
        if exec != u32::MAX
            && matches!(
                instruction.instruction,
                Instruction::BufferLoadDword { .. } | Instruction::BufferStoreDword { .. }
            )
        {
            return Err(error("vector memory requires full Wave32 EXEC"));
        }
        if let Instruction::BufferLoadDword { resource, .. }
        | Instruction::BufferStoreDword { resource, .. } = instruction.instruction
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
            Instruction::BufferLoadDword { data, .. } => {
                let slot = usize::from(data);
                if data == 0 || pending_load.is_some() {
                    return Err(error(
                        "load writes the index register or another load is outstanding",
                    ));
                }
                registers[slot] = None;
                pending_load = Some((slot, next));
                (None, Op::Load)
            }
            Instruction::BufferStoreDword { data, .. } => {
                if stored {
                    return Err(error("only one output store is supported"));
                }
                stored = true;
                store_pending = true;
                (None, Op::Store(read(data)?))
            }
            Instruction::WaitStore => {
                store_pending = false;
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
                continue;
            }
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Register(src),
            } => {
                let value = read(src)?;
                let slot = usize::from(dst);
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
                if dst == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                    return Err(error(
                        "move writes the index register or replaces a pending load",
                    ));
                }
                registers[slot] = Some(merge_lanes(
                    &mut operations,
                    &mut facts,
                    offset,
                    exec,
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
            } => {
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
                let (value, _, _) = op.evaluate(read_scalar(src)?, exec);
                if dst < 8 {
                    return Err(error("scalar move would modify a resource descriptor"));
                }
                if dst == 126 {
                    exec = value;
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
            | Instruction::VectorCompareVop3 { .. }) => {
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
            | Instruction::BranchExecZero { .. }
            | Instruction::BranchVccZero { .. }
            | Instruction::WaitLoad
            | Instruction::EndProgram => {
                match instruction
                    .instruction
                    .sopp_control()
                    .expect("decoded SOPP control")
                {
                    SoppControlOp::WaitLoad => {
                        if let Some((register, value)) = pending_load.take() {
                            registers[register] = Some(value);
                        }
                        continue;
                    }
                    SoppControlOp::EndProgram => {
                        if !stored
                            || store_pending
                            || pending_load.is_some()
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
                            (SoppControlOp::BranchVccZero, Some(mask), _) => Some(("vccz", mask)),
                            (SoppControlOp::BranchSccZero, _, Scc::Runtime(value)) => {
                                Some(("scc0", value))
                            }
                            _ => None,
                        };
                        if let Some((test, mask)) = runtime {
                            if pending_load.is_some() {
                                return Err(error(
                                    "a runtime branch requires no outstanding vector load",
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
                                SoppControlOp::BranchSccZero => !scc
                                    .known("conditional branch reads uninitialized SCC")
                                    .map_err(error)?,
                                SoppControlOp::BranchVccZero => {
                                    let ScalarValue::Known(bits) = scalars[VCC_LO] else {
                                        return Err(error(
                                            "conditional branch reads uninitialized VCC_LO",
                                        ));
                                    };
                                    bits == 0
                                }
                                SoppControlOp::BranchExecZero => exec == 0,
                                SoppControlOp::WaitLoad | SoppControlOp::EndProgram => {
                                    unreachable!()
                                }
                            };
                            if taken {
                                skip_before = target;
                            }
                            (None, Op::ScalarBranch { target, taken })
                        }
                    }
                }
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
                            operations.push((offset, Op::CarryMask { flag, exec }));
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
                        old_src,
                        Some(old_dst),
                    )?);
                    registers[usize::from(src)] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        old_dst,
                        Some(old_src),
                    )?);
                }
                continue;
            }
            Instruction::ImageSampleLz {
                dst, coord, dmask, ..
            }
            | Instruction::ImageSampleL {
                dst, coord, dmask, ..
            } => {
                let first_slot = usize::from(dst);
                let end_slot = first_slot + dmask.count_ones() as usize;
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
                let explicit_lod =
                    matches!(instruction.instruction, Instruction::ImageSampleL { .. });
                let u = read(coord)?;
                let v = read(coord + 1)?;
                let lod = if explicit_lod {
                    read(coord + 2)?
                } else {
                    let zero = Value(operations.len());
                    facts.push(KnownBits::constant(0.0f32.to_bits()));
                    operations.push((offset, Op::Constant(0.0f32.to_bits())));
                    zero
                };
                // Guide Table 41, printed page 69: DMASK bit 0 = red, bit 1 =
                // green, bit 2 = blue, bit 3 = alpha; selected components are
                // written to consecutive destination VGPRs in that order.
                let components = (0..4u8).filter(|&component| dmask & (1 << component) != 0);
                for (slot, component) in (first_slot..end_slot).zip(components) {
                    if slot == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                        return Err(error(
                            "instruction writes the index register or replaces a pending load",
                        ));
                    }
                    let sample = Value(operations.len());
                    facts.push(KnownBits::UNKNOWN);
                    operations.push((
                        offset,
                        Op::Sample {
                            u,
                            v,
                            lod,
                            component,
                            explicit_lod,
                            exec,
                        },
                    ));
                    registers[slot] = Some(merge_lanes(
                        &mut operations,
                        &mut facts,
                        offset,
                        exec,
                        sample,
                        registers[slot],
                    )?);
                }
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
        facts.push(value_bits);
        operations.push((offset, operation));
        if let Some(dest) = dest {
            let slot = usize::from(dest);
            if dest == 0 || pending_load.is_some_and(|(register, _)| register == slot) {
                return Err(error(
                    "instruction writes the index register or replaces a pending load",
                ));
            }
            registers[slot] = Some(merge_lanes(
                &mut operations,
                &mut facts,
                offset,
                exec,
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
        Op::Load | Op::Constant(_) | Op::ScalarBranch { .. } => operation,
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
        Op::Store(value) => Op::Store(map(value)),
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
        Op::CarryMask { flag, exec } => Op::CarryMask {
            flag: map(flag),
            exec,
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
        Op::Sample {
            u,
            v,
            lod,
            component,
            explicit_lod,
            exec,
        } => Op::Sample {
            u: map(u),
            v: map(v),
            lod: map(lod),
            component,
            explicit_lod,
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
    active: Value,
    inactive: Option<Value>,
) -> Result<Value, CompileError> {
    if mask == u32::MAX {
        return Ok(active);
    }
    let inactive = inactive.ok_or(CompileError::Verify {
        offset,
        reason: "partial EXEC requires an initialized vector destination",
    })?;
    let next = Value(operations.len());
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

/// The MSL expression of a one-source vector operation on the raw dword bits.

/// The compute and graphics emitters share this builder so the VOP1 unary

/// semantics have a single implementation; callers keep the value in a dword

/// slot and reinterpret it with `as_type` when a floating-point result is

/// needed.

fn unary_expression(operation: VectorUnary, src: &str) -> String {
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
