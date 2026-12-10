// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V36: decoded gfx1030 Wave64 execution under an explicit prepass ABI.
//!
//! This module is an extension of `phoenix_v35_wave`. It keeps the same
//! execution model - one 64-thread Metal workgroup per logical wave, a uniform
//! scalar program counter, and EXEC as the only per-lane write mask - and adds
//! the pieces a graphics prepass needs:
//!
//! * every SOP1/SOPC/SOPK/SOP2 form the decoder exposes, including the
//!   `s_*_saveexec_b32` family and 64-bit scalar compares;
//! * VOP1/VOP2/VOP3 integer, floating, packed and dot operations through the
//!   audited lowering helpers in `crate::native_wave64`;
//! * DPP16 and DPP8 lane selection with row/bank masks and fetch-inactive;
//! * `v_readlane_b32`, lane swizzle/permute and byte-addressed LDS, including
//!   the DS atomics;
//! * immutable scalar resource regions through `s_load_dword*`.
//!
//! What this is not:
//!
//! * It is not a fragment-wave implementation. It does not model helper lanes,
//!   derivatives, discard, or texture LOD.
//! * It does not claim an Xbox ABI. The host binds the input/output buffers and
//!   the immutable regions explicitly.
//! * The `_b32` save/restore forms operate on `exec_lo`; lanes 32-63 keep their
//!   current EXEC bits. The decoder build this module targets does not expose
//!   the `_b64` saveexec encodings.
//!
//! Every emitted statement is derived from a checked decoder operation. No
//! arbitrary bytes become MSL and every branch target must be an instruction
//! boundary.

use std::fmt::Write as _;

pub use xenora_decoder::{
    Architecture, DataShareArithmeticOp, DataShareBitwiseOp, DataShareD16ReadWidth,
    DataShareExchangeOp, DataShareMinMaxOp, DataSharePairStride, DataShareReadWidth,
    DataShareWideWidth, DataShareWriteWidth, DecodedInstruction, Dpp16Control, DppKind, DppSource,
    ExportTarget, Instruction, PackedSelect, ScalarAluOp, ScalarBitTestOp, ScalarCompareOp,
    ScalarImmediateCompareOp, ScalarImmediateOp, ScalarSource, ScalarUnaryOp, VectorAluOp,
    VectorAluVop3Op, VectorBinary, VectorBinaryVop3Op, VectorCompareOp, VectorF16TernaryVop3Op,
    VectorF16Vop3Op, VectorFloatAluVop3Op, VectorIntegerTernaryVop3Op, VectorLowering,
    VectorPackedOp, VectorSource, VectorTernary, VectorTernaryVop3Op, VectorUnaryOp,
    VectorUnaryVop3Op, VectorVcc,
};

use crate::native_wave64::{
    binary, phoenix_v32_compare, phoenix_v32_helpers, phoenix_v29_swizzle_lane, ternary,
};

/// Entry point of the Wave64 prepass kernel.
pub const ENTRY: &str = "phoenix_v36_wave";

const MAX_CODE: usize = 8192;
const MAX_STEPS: u32 = 16384;
const MAX_WORDS: usize = 8192;
const MAX_INVOCATIONS: u32 = 65536;
/// LDS is 256 dwords, matching the independent reference model.
const LDS_WORDS: usize = 256;
const LDS_BYTES: usize = LDS_WORDS * 4;
const MAX_PARAMETERS: u8 = 8;

#[derive(Clone, Debug)]
pub struct Region {
    pub address: u64,
    pub words: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// value, fault, low EXEC, high EXEC (four words per invocation).
    Register(u8),
    /// Four finite clip-position words, or a nonfinite failure marker.
    Position,
    /// Clip position followed by `parameters` four-word parameter exports.
    Vertex { parameters: u8 },
}

#[derive(Clone, Debug)]
pub struct Abi {
    pub invocations: u32,
    pub input: u8,
    pub lane: Option<u8>,
    pub vertex_id: Option<u8>,
    pub scalar_words: Vec<(u8, u32)>,
    pub regions: Vec<Region>,
    pub output: Output,
    pub max_steps: u32,
}

impl Abi {
    pub fn register(invocations: u32, input: u8, output: u8) -> Self {
        Self {
            invocations,
            input,
            lane: None,
            vertex_id: None,
            scalar_words: vec![],
            regions: vec![],
            output: Output::Register(output),
            max_steps: MAX_STEPS,
        }
    }

    pub fn position(invocations: u32, input: u8) -> Self {
        let mut abi = Self::register(invocations, input, 0);
        abi.output = Output::Position;
        abi
    }

    pub fn vertex(invocations: u32, input: u8, parameters: u8) -> Self {
        let mut abi = Self::register(invocations, input, 0);
        abi.output = Output::Vertex { parameters };
        abi
    }

    pub fn padded_invocations(&self) -> Result<usize, String> {
        self.validate()?;
        Ok(self.invocations.div_ceil(64) as usize * 64)
    }

    /// Words written for each invocation by [`Output`].
    pub fn words_per_invocation(&self) -> usize {
        match self.output {
            Output::Register(_) | Output::Position => 4,
            Output::Vertex { parameters } => 4 + 4 * usize::from(parameters),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.invocations == 0
            || self.invocations > MAX_INVOCATIONS
            || self.max_steps == 0
            || self.max_steps > MAX_STEPS
        {
            return Err("invalid dispatch or fuel".into());
        }
        if let Output::Vertex { parameters } = self.output
            && parameters > MAX_PARAMETERS
        {
            return Err("too many vertex parameters".into());
        }
        if self.lane == Some(self.input)
            || self.vertex_id == Some(self.input)
            || self.lane.is_some() && self.lane == self.vertex_id
        {
            return Err("overlapping initial VGPRs".into());
        }
        let mut seen = [false; 128];
        for &(r, _) in &self.scalar_words {
            if !matches!(r, 0..=107 | 124) || std::mem::replace(&mut seen[r as usize], true) {
                return Err("invalid or repeated initial SGPR".into());
            }
        }
        let mut total = 0usize;
        for (i, r) in self.regions.iter().enumerate() {
            total = total
                .checked_add(r.words.len())
                .ok_or("region size overflow")?;
            if r.words.is_empty() || total > MAX_WORDS || r.address % 4 != 0 {
                return Err("invalid immutable region".into());
            }
            let end = r
                .address
                .checked_add((r.words.len() as u64) * 4)
                .ok_or("region address overflow")?;
            for old in &self.regions[..i] {
                let old_end = old
                    .address
                    .checked_add(old.words.len() as u64 * 4)
                    .ok_or("region address overflow")?;
                if r.address < old_end && old.address < end {
                    return Err("overlapping immutable regions".into());
                }
            }
        }
        Ok(())
    }
}

/// Every emitted program must be a contiguous instruction list that ends in
/// `s_endpgm`, and every branch target must name a real instruction.
fn check_nodes(nodes: &[DecodedInstruction]) -> Result<(), String> {
    if nodes.is_empty() || nodes.len() > 4096 || nodes[0].offset != 0 {
        return Err("invalid instruction list".into());
    }
    for pair in nodes.windows(2) {
        if pair[0].byte_len == 0
            || pair[0].offset.checked_add(usize::from(pair[0].byte_len)) != Some(pair[1].offset)
        {
            return Err("noncontiguous instruction list".into());
        }
    }
    if nodes.last().is_some_and(|d| d.byte_len == 0) {
        return Err("zero instruction length".into());
    }
    if !matches!(nodes.last().unwrap().instruction, Instruction::EndProgram) {
        return Err("no final end program".into());
    }
    for node in nodes {
        if let Some(target) = branch_target(&node.instruction) {
            index_of(nodes, target)?;
        }
    }
    Ok(())
}

fn branch_target(instruction: &Instruction) -> Option<usize> {
    match instruction {
        Instruction::Branch { target }
        | Instruction::BranchSccZero { target }
        | Instruction::BranchSccNonzero { target }
        | Instruction::BranchExecZero { target }
        | Instruction::BranchExecNonzero { target }
        | Instruction::BranchVccZero { target }
        | Instruction::BranchVccNonzero { target } => Some(*target),
        _ => None,
    }
}

fn index_of(nodes: &[DecodedInstruction], offset: usize) -> Result<usize, String> {
    nodes
        .binary_search_by_key(&offset, |d| d.offset)
        .map_err(|_| format!("branch not on instruction boundary: {offset}"))
}

fn vread(r: u8) -> String {
    format!("rdv(v,vvalid,{r}u,fault)")
}

fn sread(r: u8) -> Result<String, String> {
    if !matches!(r, 0..=107 | 124 | 126 | 127) {
        return Err(format!("unsupported SGPR {r}"));
    }
    Ok(format!("rds(s,svalid,pending,{r}u,fault)"))
}

fn read_source(source: VectorSource) -> Result<String, String> {
    match source {
        VectorSource::Register(r) => Ok(vread(r)),
        VectorSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
        VectorSource::Scalar(r) => sread(r),
        VectorSource::Dpp(_) => Err("DPP source must be lowered with its lane contract".into()),
    }
}

fn read_scalar(source: ScalarSource) -> Result<String, String> {
    match source {
        ScalarSource::Register(r) => sread(r),
        ScalarSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
    }
}

fn emit_vwrite(out: &mut String, dst: u8, expression: &str) {
    writeln!(
        out,
        "if(active) {{ uint value={expression}; v[{dst}]=value; vvalid[{dst}]=true; }}"
    )
    .unwrap();
}

fn emit_swrite(out: &mut String, dst: u8, expression: &str) -> Result<(), String> {
    if !matches!(dst, 0..=107 | 124..=127) {
        return Err("unsupported scalar destination".into());
    }
    writeln!(
        out,
        "if(pending[{dst}]) fault=true; s[{dst}]={expression}; svalid[{dst}]=true;"
    )
    .unwrap();
    Ok(())
}

/// Full-wave ballot. Every physical lane reaches this point because the scalar
/// PC is uniform; lanes outside the dispatch are counted as false.
fn emit_ballot(out: &mut String, condition: &str, destination: Ballot) {
    writeln!(
        out,
        "scratch[lane]=({condition})?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint lo=0u,hi=0u; for(uint j=0u;j<32u;j++) {{ lo|=scratch[j]<<j; hi|=scratch[j+32u]<<j; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    match destination {
        Ballot::Vcc => out.push_str(
            "s[106]=lo; s[107]=hi; svalid[106]=true; svalid[107]=true;\n",
        ),
        Ballot::Exec => out.push_str("s[126]=lo; s[127]=hi;\n"),
    }
}

#[derive(Clone, Copy)]
enum Ballot {
    Vcc,
    Exec,
}

// ---------------------------------------------------------------------------
// Scalar lowering
// ---------------------------------------------------------------------------

pub(crate) fn scalar_unary_value(op: ScalarUnaryOp, src: &str) -> (String, Option<String>) {
    use ScalarUnaryOp::*;
    match op {
        MovB32 => (src.to_owned(), None),
        NotB32 => {
            let value = format!("~({src})");
            (value.clone(), Some(format!("({value})!=0u")))
        }
        BrevB32 => ("xenora_brev(".to_owned() + src + ")", None),
        Bcnt0I32B32 => {
            let value = format!("popcount(~({src}))");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        Bcnt1I32B32 => {
            let value = format!("popcount({src})");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        Ff0I32B32 => (
            format!("((~({src}))==0u?0xffffffffu:ctz(~({src})))"),
            None,
        ),
        Ff1I32B32 => (format!("({src}==0u?0xffffffffu:ctz({src}))"), None),
        FlbitI32B32 => (format!("({src}==0u?0xffffffffu:clz({src}))"), None),
        FlbitI32 => (
            format!("(({src}==0u||{src}==0xffffffffu)?0xffffffffu:clz(({src})^(0u-(({src})>>31u))))"),
            None,
        ),
        SextI32I8 => (format!("uint(int(as_type<char>(uchar({src}))))"), None),
        SextI32I16 => (format!("uint(int(as_type<short>(ushort({src}))))"), None),
        AbsI32 => {
            let value = format!("(as_type<int>({src})<0?(0u-({src})):({src}))");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        AndSaveExecB32 | OrSaveExecB32 | XorSaveExecB32 | Andn2SaveExecB32
        | Orn2SaveExecB32 | NandSaveExecB32 | NorSaveExecB32 | XnorSaveExecB32
        | Andn1SaveExecB32 | Orn1SaveExecB32 | Andn1WrexecB32 | Andn2WrexecB32 => {
            unreachable!("saveexec forms are emitted by saveexec_value")
        }
    }
}

fn saveexec_value(op: ScalarUnaryOp, src: &str) -> (String, bool) {
    use ScalarUnaryOp::*;
    match op {
        AndSaveExecB32 => (format!("s[126]&({src})"), false),
        OrSaveExecB32 => (format!("s[126]|({src})"), false),
        XorSaveExecB32 => (format!("s[126]^({src})"), false),
        Andn2SaveExecB32 => (format!("s[126]&~({src})"), false),
        Orn2SaveExecB32 => (format!("s[126]|~({src})"), false),
        NandSaveExecB32 => (format!("~(s[126]&({src}))"), false),
        NorSaveExecB32 => (format!("~(s[126]|({src}))"), false),
        XnorSaveExecB32 => (format!("~(s[126]^({src}))"), false),
        Andn1SaveExecB32 => (format!("({src})&~s[126]"), false),
        Orn1SaveExecB32 => (format!("({src})|~s[126]"), false),
        Andn1WrexecB32 => (format!("({src})&~s[126]"), true),
        Andn2WrexecB32 => (format!("s[126]&~({src})"), true),
        _ => unreachable!(),
    }
}

pub(crate) fn scalar_alu_value(op: ScalarAluOp, a: &str, b: &str) -> (String, Option<String>) {
    use ScalarAluOp::*;
    let nonzero = |value: &str| Some(format!("{value}!=0u"));
    match op {
        AddU32 => {
            let value = format!("({a}+{b})");
            (value, Some(format!("ulong({a})+ulong({b})>0xfffffffful")))
        }
        SubU32 => {
            let value = format!("({a}-{b})");
            (value, Some(format!("{a}<{b}")))
        }
        AddI32 => {
            let value = format!("({a}+{b})");
            (value, Some(format!("(((~({a})^{b})&(({a})^({a}+{b})))>>31u)!=0u")))
        }
        SubI32 => {
            let value = format!("({a}-{b})");
            (value, Some(format!("(((({a})^{b})&(({a})^({a}-{b})))>>31u)!=0u")))
        }
        AddcU32 => {
            let value = format!("({a}+{b}+(scc?1u:0u))");
            (
                value,
                Some(format!(
                    "ulong({a})+ulong({b})+(scc?1ul:0ul)>0xfffffffful"
                )),
            )
        }
        SubbU32 => {
            let value = format!("({a}-{b}-(scc?1u:0u))");
            (
                value,
                Some(format!(
                    "ulong({a})<ulong({b})+(scc?1ul:0ul)"
                )),
            )
        }
        AndB32 => {
            let value = format!("({a}&{b})");
            (value.clone(), nonzero(&value))
        }
        OrB32 => {
            let value = format!("({a}|{b})");
            (value.clone(), nonzero(&value))
        }
        XorB32 => {
            let value = format!("({a}^{b})");
            (value.clone(), nonzero(&value))
        }
        Andn2B32 => {
            let value = format!("({a}&~{b})");
            (value.clone(), nonzero(&value))
        }
        Orn2B32 => {
            let value = format!("({a}|~{b})");
            (value.clone(), nonzero(&value))
        }
        NandB32 => {
            let value = format!("~({a}&{b})");
            (value.clone(), nonzero(&value))
        }
        NorB32 => {
            let value = format!("~({a}|{b})");
            (value.clone(), nonzero(&value))
        }
        XnorB32 => {
            let value = format!("~({a}^{b})");
            (value.clone(), nonzero(&value))
        }
        LshlB32 => {
            let value = format!("({a}<<({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        LshrB32 => {
            let value = format!("({a}>>({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        AshrI32 => {
            let value = format!("as_type<uint>(as_type<int>({a})>>({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        MinI32 => {
            let value = format!("as_type<uint>(min(as_type<int>({a}),as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        MinU32 => {
            let value = format!("min({a},{b})");
            (value.clone(), nonzero(&value))
        }
        MaxI32 => {
            let value = format!("as_type<uint>(max(as_type<int>({a}),as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        MaxU32 => {
            let value = format!("max({a},{b})");
            (value.clone(), nonzero(&value))
        }
        CselectB32 => (format!("(scc?{a}:{b})"), None),
        BfmB32 => (
            format!("(((1u<<(({a})&31u))-1u)<<(({b})&31u))"),
            None,
        ),
        MulI32 => (format!("({a}*{b})"), None),
        BfeU32 => {
            let value = format!("xenora_bfe_u32({a},{b})");
            (value.clone(), nonzero(&value))
        }
        BfeI32 => {
            let value = format!("xenora_bfe_i32({a},{b})");
            (value.clone(), nonzero(&value))
        }
        AbsdiffI32 => {
            let value = format!("as_type<uint>(abs(as_type<int>({a})-as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        Lshl1AddU32 => {
            let value = format!("(({a}<<1u)+{b})");
            (value, Some(format!("(ulong({a})<<1ul)+ulong({b})>0xfffffffful")))
        }
        Lshl2AddU32 => {
            let value = format!("(({a}<<2u)+{b})");
            (value, Some(format!("(ulong({a})<<2ul)+ulong({b})>0xfffffffful")))
        }
        Lshl3AddU32 => {
            let value = format!("(({a}<<3u)+{b})");
            (value, Some(format!("(ulong({a})<<3ul)+ulong({b})>0xfffffffful")))
        }
        Lshl4AddU32 => {
            let value = format!("(({a}<<4u)+{b})");
            (value, Some(format!("(ulong({a})<<4ul)+ulong({b})>0xfffffffful")))
        }
        MulHiU32 => (format!("uint((ulong({a})*ulong({b}))>>32ul)"), None),
        MulHiI32 => (
            format!("uint((long(as_type<int>({a}))*long(as_type<int>({b})))>>32)"),
            None,
        ),
    }
}

pub(crate) fn scalar_compare(op: ScalarCompareOp, a: &str, b: &str) -> Result<String, String> {
    use ScalarCompareOp::*;
    Ok(match op {
        CmpEqI32 | CmpEqU32 => format!("{a}=={b}"),
        CmpLgI32 | CmpLgU32 => format!("{a}!={b}"),
        CmpGtI32 => format!("as_type<int>({a})>as_type<int>({b})"),
        CmpGeI32 => format!("as_type<int>({a})>=as_type<int>({b})"),
        CmpLtI32 => format!("as_type<int>({a})<as_type<int>({b})"),
        CmpLeI32 => format!("as_type<int>({a})<=as_type<int>({b})"),
        CmpGtU32 => format!("{a}>{b}"),
        CmpGeU32 => format!("{a}>={b}"),
        CmpLtU32 => format!("{a}<{b}"),
        CmpLeU32 => format!("{a}<={b}"),
        CmpEqU64 => format!("ulong({a})==ulong({b})"),
        CmpLgU64 => format!("ulong({a})!=ulong({b})"),
    })
}

fn scalar_compare_pair(op: ScalarCompareOp, a: (&str, &str), b: (&str, &str)) -> Result<String, String> {
    use ScalarCompareOp::*;
    let (alo, ahi) = a;
    let (blo, bhi) = b;
    let al = format!("((ulong({ahi})<<32ul)|ulong({alo}))");
    let bl = format!("((ulong({bhi})<<32ul)|ulong({blo}))");
    Ok(match op {
        CmpEqU64 => format!("{al}=={bl}"),
        CmpLgU64 => format!("{al}!={bl}"),
        _ => return Err("scalar compare operation is not a 64-bit form".into()),
    })
}

fn scalar_immediate_value(
    op: ScalarImmediateOp,
    dst: &str,
    simm16: u16,
) -> (Option<String>, Option<String>) {
    use ScalarImmediateOp::*;
    let immediate = format!("0x{:08x}u", (simm16 as i16) as u32);
    match op {
        MovkI32 => (Some(immediate), None),
        CmovkI32 => (Some(format!("scc?{immediate}:({dst})")), None),
        AddkI32 => {
            let value = format!("({dst}+{immediate})");
            let scc = format!(
                "((((~({dst})^{immediate})&(({dst})^({value})))>>31u)!=0u)"
            );
            (Some(value), Some(scc))
        }
        MulkI32 => (Some(format!("({dst}*{immediate})")), None),
    }
}

fn scalar_immediate_compare(
    op: ScalarImmediateCompareOp,
    src: &str,
    simm16: u16,
) -> String {
    use ScalarImmediateCompareOp::*;
    let signed = format!("0x{:08x}u", (simm16 as i16) as u32);
    let unsigned = format!("0x{:08x}u", u32::from(simm16));
    match op {
        CmpkEqI32 => format!("{src}=={signed}"),
        CmpkLgI32 => format!("{src}!={signed}"),
        CmpkGtI32 => format!("as_type<int>({src})>as_type<int>({signed})"),
        CmpkGeI32 => format!("as_type<int>({src})>=as_type<int>({signed})"),
        CmpkLtI32 => format!("as_type<int>({src})<as_type<int>({signed})"),
        CmpkLeI32 => format!("as_type<int>({src})<=as_type<int>({signed})"),
        CmpkEqU32 => format!("{src}=={unsigned}"),
        CmpkLgU32 => format!("{src}!={unsigned}"),
        CmpkGtU32 => format!("{src}>{unsigned}"),
        CmpkGeU32 => format!("{src}>={unsigned}"),
        CmpkLtU32 => format!("{src}<{unsigned}"),
        CmpkLeU32 => format!("{src}<={unsigned}"),
    }
}

// ---------------------------------------------------------------------------
// Vector lowering
// ---------------------------------------------------------------------------

fn is_64_bit_compare(op: VectorCompareOp) -> bool {
    use VectorCompareOp::*;
    matches!(
        op,
        CmpLtI64
            | CmpEqI64
            | CmpLeI64
            | CmpGtI64
            | CmpNeI64
            | CmpGeI64
            | CmpLtU64
            | CmpEqU64
            | CmpLeU64
            | CmpGtU64
            | CmpNeU64
            | CmpGeU64
            | CmpFI64
            | CmpTI64
            | CmpFU64
            | CmpTU64
    )
}

fn compare_64(op: VectorCompareOp, a: (&str, &str), b: (&str, &str)) -> Result<String, String> {
    use VectorCompareOp::*;
    let al = format!("((ulong({})<<32ul)|ulong({}))", a.1, a.0);
    let bl = format!("((ulong({})<<32ul)|ulong({}))", b.1, b.0);
    let signed_a = format!("(long({al}))");
    let signed_b = format!("(long({bl}))");
    Ok(match op {
        CmpLtI64 => format!("{signed_a}<{signed_b}"),
        CmpEqI64 | CmpEqU64 => format!("{al}=={bl}"),
        CmpLeI64 => format!("{signed_a}<={signed_b}"),
        CmpGtI64 => format!("{signed_a}>{signed_b}"),
        CmpNeI64 | CmpNeU64 => format!("{al}!={bl}"),
        CmpGeI64 => format!("{signed_a}>={signed_b}"),
        CmpLtU64 => format!("{al}<{bl}"),
        CmpLeU64 => format!("{al}<={bl}"),
        CmpGtU64 => format!("{al}>{bl}"),
        CmpGeU64 => format!("{al}>={bl}"),
        CmpFI64 | CmpFU64 => "false".into(),
        CmpTI64 | CmpTU64 => "true".into(),
        _ => return Err("not a 64-bit compare".into()),
    })
}

fn vector_alu_expression(op: VectorAluOp, a: &str, b: &str) -> Result<String, String> {
    match op.lowering() {
        VectorLowering::Binary(kind) => {
            let (left, right) = if op.swaps_sources() { (b, a) } else { (a, b) };
            binary(kind, left, right).map_err(str::to_owned)
        }
        VectorLowering::Vcc(kind) => match kind {
            VectorVcc::Select => Ok(format!(
                "(svalid[106]&&svalid[107])?((((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u)?{b}:{a}):({a})"
            )),
            VectorVcc::AddCarry => Ok(format!(
                "(svalid[106]&&svalid[107])?({a}+{b}+(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?1u:0u)):({a}+{b})"
            )),
            VectorVcc::SubtractBorrow => Ok(format!(
                "(svalid[106]&&svalid[107])?({a}-{b}-(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?1u:0u)):({a}-{b})"
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// DPP lowering
// ---------------------------------------------------------------------------

fn quad_selector(selectors: [u8; 4]) -> String {
    format!(
        "((lane&3u)==0u?{0}u:((lane&3u)==1u?{1}u:((lane&3u)==2u?{2}u:{3}u)))",
        selectors[0], selectors[1], selectors[2], selectors[3]
    )
}

fn dpp16_lane(control: Dpp16Control) -> (String, String) {
    match control {
        Dpp16Control::QuadPerm(selectors) => (
            format!("((lane&~3u)|{})", quad_selector(selectors)),
            "true".into(),
        ),
        Dpp16Control::RowShiftLeft(amount) => (
            format!("(lane+{amount}u)"),
            format!("((lane&15u)+{amount}u)<16u"),
        ),
        Dpp16Control::RowShiftRight(amount) => (
            format!("(lane-{amount}u)"),
            format!("(lane&15u)>={amount}u"),
        ),
        Dpp16Control::RowRotateRight(amount) => (
            format!("((lane&~15u)|(((lane&15u)+16u-{amount}u)&15u))"),
            "true".into(),
        ),
        Dpp16Control::RowMirror => (
            "((lane&~15u)|(15u-(lane&15u)))".into(),
            "true".into(),
        ),
        Dpp16Control::RowHalfMirror => (
            "((lane&~7u)|(7u-(lane&7u)))".into(),
            "true".into(),
        ),
        Dpp16Control::RowShare(lane) => (
            format!("((lane&~15u)|{lane}u)"),
            "true".into(),
        ),
        Dpp16Control::RowXMask(mask) => (
            format!("((lane&~15u)|((lane&15u)^{mask}u))"),
            "true".into(),
        ),
    }
}

/// Publishes the source VGPR across the wave and returns the expression that
/// reads the DPP-selected lane.
fn emit_dpp_read(
    out: &mut String,
    source: &DppSource,
    old: &str,
    index: usize,
) -> Result<String, String> {
    let reg = source.register;
    let name = format!("dpp_value_{index}");
    writeln!(
        out,
        "uint {name}={old}; dpp[lane]=v[{reg}]; dpp_valid[lane]=vvalid[{reg}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    match source.kind {
        DppKind::Dpp16 {
            control,
            fetch_inactive,
            bound_control,
            row_mask,
            bank_mask,
        } => {
            let (target, in_range) = dpp16_lane(control);
            let bound = if bound_control { "0u" } else { old };
            writeln!(
                out,
                "if((({row_mask}u&(1u<<(lane/16u)))==0u)||(({bank_mask}u&(1u<<(lane&3u)))==0u)) {{ {name}={old}; }} else if(!({in_range})) {{ {name}={bound}; }} else {{ uint sel={target}; if(sel>=64u) {{ {name}={bound}; }} else if({fetch_inactive}) {{ if(dpp_valid[sel]==0u) fault=true; {name}=dpp[sel]; }} else {{ bool on=(((s[126u+(sel>>5u)]>>(sel&31u))&1u)!=0u); {name}=on?(dpp_valid[sel]!=0u?dpp[sel]:0u):0u; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
        DppKind::Dpp8 {
            lane_select,
            fetch_inactive,
        } => {
            let choice = format!(
                "((lane&7u)==0u?{0}u:((lane&7u)==1u?{1}u:((lane&7u)==2u?{2}u:((lane&7u)==3u?{3}u:((lane&7u)==4u?{4}u:((lane&7u)==5u?{5}u:((lane&7u)==6u?{6}u:{7}u)))))))",
                lane_select[0],
                lane_select[1],
                lane_select[2],
                lane_select[3],
                lane_select[4],
                lane_select[5],
                lane_select[6],
                lane_select[7]
            );
            let bound = if fetch_inactive { old } else { "0u" };
            writeln!(
                out,
                "uint sel=((lane&~7u)|{choice}); if({fetch_inactive}) {{ if(dpp_valid[sel]==0u) fault=true; {name}=dpp[sel]; }} else {{ bool on=(((s[126u+(sel>>5u)]>>(sel&31u))&1u)!=0u); {name}=on?(dpp_valid[sel]!=0u?dpp[sel]:{bound}):0u; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
    }
    Ok(name)
}

// ---------------------------------------------------------------------------
// LDS and cross-lane payload helpers
// ---------------------------------------------------------------------------

fn emit_lds_store_body(
    out: &mut String,
    address: &str,
    bytes: u32,
    value: &str,
) -> Result<(), String> {
    if !matches!(bytes, 1 | 2 | 4) {
        return Err("unsupported LDS store width".into());
    }
    // Ordinary data-share stores are applied in lane order by one owning
    // thread. Checking per byte in the owning thread is race-free, and it
    // reproduces the reference rule that two active lanes writing the same
    // byte in one instruction is a conflict. Misalignment faults; a store
    // outside the 1 KiB model is ignored.
    writeln!(
        out,
        "ds_payload[lane]=uint({value}); ds_address[lane]=ulong({address}); ds_bytes[lane]={bytes}u; ds_exec[lane]=active?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) {{ uint conflict=0u; for(uint s=0u;s<64u;s++) if(ds_exec[s]!=0u) {{ ulong a=ds_address[s]; if((a&{0}ul)!=0ul) conflict=1u; else if(a<{LDS_BYTES}ul) {{ for(uint b=0u;b<{bytes}u;b++) {{ if(a+ulong(b)>=ulong({LDS_BYTES})) break; uint byte=uint(a)+b; if(lds_stamp[byte]==ds_seq) conflict=1u; else {{ lds_stamp[byte]=ds_seq; lds[byte]=uchar((ds_payload[s]>>(b*8u))&0xffu); }} }} }} }} ds_conflict=conflict; }} threadgroup_barrier(mem_flags::mem_threadgroup); if(ds_conflict!=0u) fault=true;",
        if bytes == 1 { "0" } else if bytes == 2 { "1" } else { "3" }
    )
    .unwrap();
    Ok(())
}

fn emit_lds_seal(out: &mut String) {
    out.push_str(
        "threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) ds_seq++; threadgroup_barrier(mem_flags::mem_threadgroup);\n",
    );
}

fn emit_lds_store(
    out: &mut String,
    address: &str,
    bytes: u32,
    value: &str,
) -> Result<(), String> {
    emit_lds_store_body(out, address, bytes, value)?;
    emit_lds_seal(out);
    Ok(())
}

fn emit_lds_load(
    out: &mut String,
    dst: u8,
    address: &str,
    bytes: u32,
    sign: bool,
) -> Result<(), String> {
    writeln!(
        out,
        "if(active) {{ ulong ds_address={address}; uint value=0u; if((ds_address&{})!=0ul) fault=true; else if(ds_address<{LDS_BYTES}ul) {{ uint ds_first=uint(ds_address); for(uint b=0u;b<{bytes}u;b++) value|=uint(lds[ds_first+b])<<(b*8u); }}",
        if bytes == 1 { "0ul" } else if bytes == 2 { "1ul" } else { "3ul" }
    )
    .unwrap();
    match (bytes, sign) {
        (1, true) => out.push_str(" value=uint(int(as_type<char>(uchar(value))));\n"),
        (2, true) => out.push_str(" value=uint(int(as_type<short>(ushort(value))));\n"),
        _ => {}
    }
    writeln!(out, " v[{dst}]=value; vvalid[{dst}]=true; }}").unwrap();
    Ok(())
}

fn emit_cross_lane(
    out: &mut String,
    dst: u8,
    data: u8,
    target: &str,
) -> Result<(), String> {
    writeln!(
        out,
        "scratch[lane]=v[{data}]; scratch_valid[lane]=vvalid[{data}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(active) {{ uint sel={target}; if(sel>=64u) fault=true; else {{ if(scratch_valid[sel]==0u) fault=true; v[{dst}]=scratch[sel]; vvalid[{dst}]=true; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// Instruction emission
// ---------------------------------------------------------------------------

fn emit_instruction(
    out: &mut String,
    nodes: &[DecodedInstruction],
    i: usize,
    abi: &Abi,
    runtime: Option<&RuntimeWaveAbi>,
    fragment: Option<&FragmentWaveAbi>,
) -> Result<(), String> {
    use Instruction::*;
    let d = nodes[i];
    let next = i + 1;
    writeln!(out, "case {i}u: {{").unwrap();
    match d.instruction {
        ScalarNop { .. } | VectorNop | InstructionPrefetch { .. } => {}
        EndProgram => out.push_str("finished=true;\n"),
        Branch { target } => {
            writeln!(out, "pc={}u; break; }}", index_of(nodes, target)?).unwrap();
            return Ok(());
        }
        BranchExecZero { target } | BranchExecNonzero { target } => {
            let op = if matches!(d.instruction, BranchExecZero { .. }) {
                "=="
            } else {
                "!="
            };
            writeln!(
                out,
                "pc=(((s[126]|s[127]){op}0u)?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        BranchVccZero { target } | BranchVccNonzero { target } => {
            let op = if matches!(d.instruction, BranchVccZero { .. }) { "==" } else { "!=" };
            writeln!(
                out,
                "if(!svalid[106]||!svalid[107]) fault=true; pc=(((s[106]|s[107]){op}0u)?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        BranchSccZero { target } | BranchSccNonzero { target } => {
            let condition = if matches!(d.instruction, BranchSccZero { .. }) {
                "!scc"
            } else {
                "scc"
            };
            writeln!(
                out,
                "if(!scc_known) fault=true; pc=({condition}?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        MoveB32 { dst, src } => match src {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let expression = emit_dpp_read(out, &source, &old, i)?;
                emit_vwrite(out, dst, &expression);
            }
            other => emit_vwrite(out, dst, &read_source(other)?),
        },
        VectorUnary { op, dst, src } => match src {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let expression = emit_dpp_read(out, &source, &old, i)?;
                let lowered = crate::unary_expression(op.lowering(), &format!("({expression})"));
                emit_vwrite(out, dst, &lowered);
            }
            other => {
                let source = read_source(other)?;
                let value = crate::unary_expression(op.lowering(), &format!("({source})"));
                emit_vwrite(out, dst, &value);
            }
        },
        VectorUnaryVop3 { op, dst, src } => {
            let source = vread(src);
            let value = crate::unary_expression(op.base().lowering(), &format!("({source})"));
            emit_vwrite(out, dst, &value);
        }
        VectorSwap { dst, src, .. } => {
            writeln!(
                out,
                "if(active) {{ uint a={}; uint b={}; v[{dst}]=b; v[{src}]=a; vvalid[{dst}]=true; vvalid[{src}]=true; }}",
                vread(dst),
                vread(src)
            )
            .unwrap();
        }
        VectorAlu { op, dst, src0, src1 } => match src0 {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let a = emit_dpp_read(out, &source, &old, i)?;
                let b = vread(src1);
                writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
                let value = vector_alu_expression(op, "a", "b")?;
                writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
            }
            other => {
                let a = read_source(other)?;
                let b = vread(src1);
                writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
                let value = vector_alu_expression(op, "a", "b")?;
                writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
            }
        },
        VectorAluVop3 { op, dst, src0, src1 } => {
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = vector_alu_expression(op.base(), "a", "b")?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorBinaryVop3 { op, dst, src0, src1 }
        | VectorBinaryMixedVop3 { op, dst, src0: VectorSource::Register(src0), src1: VectorSource::Register(src1) } => {
            let kind = match op {
                VectorBinaryVop3Op::MulLoU32 => VectorBinary::MulUnsigned,
                VectorBinaryVop3Op::MulHiU32 => VectorBinary::MulHiUnsigned,
                VectorBinaryVop3Op::MulHiI32 => VectorBinary::MulHiSigned,
            };
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = binary(kind, "a", "b").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorBinaryMixedVop3 { src0, src1, .. } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            return Err(format!(
                "mixed VOP3 binary source form is not lowered in this ABI ({a}, {b})"
            ));
        }
        VectorIntegerTernaryVop3 { op, dst, src0, src1, src2 }
        | VectorIntegerMixedVop3 { op, dst, src0: VectorSource::Register(src0), src1: VectorSource::Register(src1), src2: VectorSource::Register(src2) } => {
            let kind = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = ternary(kind, "a", "b", "c").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorIntegerMixedVop3 { .. } => {
            return Err("mixed integer ternary source form is not lowered in this ABI".into());
        }
        VectorFloatAluVop3 { op, dst, src0, src1, abs, neg, omod, clamp } => {
            let a = apply_float_modifiers(&read_source(src0)?, abs & 1, neg & 1);
            let b = apply_float_modifiers(&read_source(src1)?, abs & 2, neg & 2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let mut value = vector_alu_expression(op.base(), "a", "b")?;
            if omod != 0 {
                value = format!("({value} * {}f)", [0.0f32, 2.0, 4.0, 0.5][omod as usize]);
            }
            if clamp {
                value = format!("(isnan({value}) ? 0.0f : clamp({value}, 0.0f, 1.0f))");
            }
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorF16AluVop3 { op, dst, src0, src1 } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = vector_alu_expression(op.base(), "a", "b")?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorF16TernaryVop3 { op, dst, src0, src1, src2 } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            let c = read_source(src2)?;
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = ternary(op.lowering(), "a", "b", "c").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        // PHOENIX_V50_SHADER_RESOURCE_RECOVERY: honor active EXEC lanes.
        // PHOENIX_V51_MASK_RESOURCE: read both source halves before writing either.
        NativeMaskLogic{dst,src0,src1,op}=>{
            let pair=|r:u8|r%2==0&&matches!(r,0..=104|106|126);
            if !pair(dst)||!pair(src0)||!pair(src1){return Err("V53 invalid logic pair".into());}
            let (al,ah,bl,bh)=(sread(src0)?,sread(src0+1)?,sread(src1)?,sread(src1+1)?);
            // Snapshot all operands before any destination write (pairs may alias).
            writeln!(out,"uint logic_al={al},logic_ah={ah},logic_bl={bl},logic_bh={bh};").unwrap();
            let (lo,hi)=match op{
                0=>("logic_al & logic_bl","logic_ah & logic_bh"),
                1=>("logic_al | logic_bl","logic_ah | logic_bh"),
                2=>("logic_al ^ logic_bl","logic_ah ^ logic_bh"),
                3=>("logic_al & ~logic_bl","logic_ah & ~logic_bh"),
                _=>return Err("V53 invalid pair logic opcode".into()),
            };
            writeln!(out,"uint logic_lo={lo},logic_hi={hi}; scc=(logic_lo|logic_hi)!=0u; scc_known=true;").unwrap();
            emit_swrite(out,dst,"logic_lo")?;emit_swrite(out,dst+1,"logic_hi")?;
        }
        NativeMaskPair{dst,src,wqm}=>{
            let pair=|r:u8|r%2==0&&matches!(r,0..=104|106|126);
            if !pair(dst)||!pair(src){return Err("V51 invalid mask pair".into());}
            let lo=sread(src)?;let hi=sread(src+1)?;
            writeln!(out,"uint pair_lo={lo},pair_hi={hi};").unwrap();
            if wqm {
                out.push_str("pair_lo=((pair_lo|(pair_lo>>1u)|(pair_lo>>2u)|(pair_lo>>3u))&0x11111111u)*15u; pair_hi=((pair_hi|(pair_hi>>1u)|(pair_hi>>2u)|(pair_hi>>3u))&0x11111111u)*15u; scc=(pair_lo|pair_hi)!=0u; scc_known=true;\n");
            }
            // The existing wave loop faults if EXEC includes a lane absent
            // from the explicit packet; never fabricate helper-lane inputs.
            emit_swrite(out,dst,"pair_lo")?;emit_swrite(out,dst+1,"pair_hi")?;
        }
        NativeFloatTripleMixed{dst,sources,mode,abs,neg}=>{
            let a=apply_float_modifiers(&read_source(sources[0])?,abs&1,neg&1);
            let b=apply_float_modifiers(&read_source(sources[1])?,abs&2,neg&2);
            let c=apply_float_modifiers(&read_source(sources[2])?,abs&4,neg&4);
            let (a,b,c)=(format!("as_type<float>({a})"),format!("as_type<float>({b})"),format!("as_type<float>({c})"));
            let value=match mode{0=>format!("fmin(fmin({a},{b}),{c})"),1=>format!("fmax(fmax({a},{b}),{c})"),2=>format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),_=>return Err("V51 triple mode".into())};
            writeln!(out,"if(active) {{ v[{dst}]=as_type<uint>({value}); vvalid[{dst}]=true; }}").unwrap();
        }
        NativeFmaF32{dst,sources,abs,neg,omod,clamp}=>{
            let a=apply_float_modifiers(&read_source(sources[0])?,abs&1,neg&1);
            let b=apply_float_modifiers(&read_source(sources[1])?,abs&2,neg&2);
            let c=apply_float_modifiers(&read_source(sources[2])?,abs&4,neg&4);
            let mut e=format!("fma(as_type<float>({a}),as_type<float>({b}),as_type<float>({c}))");
            if omod!=0{e=format!("({e} * {}f)",[0.0f32,2.0,4.0,0.5][omod as usize]);}
            if clamp{e=format!("(isnan({e}) ? 0.0f : clamp({e}, 0.0f, 1.0f))");}
            writeln!(out,"if(active) {{ v[{dst}]=as_type<uint>({e}); vvalid[{dst}]=true; }}").unwrap();
        }
        VectorTernaryVop3 { op, dst, src0, src1, src2, abs, neg } => {
            let a = apply_float_modifiers(&read_source(src0)?, abs & 1, neg & 1);
            let b = apply_float_modifiers(&read_source(src1)?, abs & 2, neg & 2);
            let c = apply_float_modifiers(&read_source(src2)?, abs & 4, neg & 4);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let kind = op.lowering();
            let value = if matches!(kind, VectorTernary::Med3F32) {
                "xenora_med3_f32(a,b,c)".to_owned()
            } else {
                ternary(kind, "a", "b", "c").map_err(str::to_owned)?
            };
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedVop3 { op, dst, src0, src1, select } => {
            let packed = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = crate::packed_expression(packed, "a", "b", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedMadVop3 { op, dst, src0, src1, src2, select } => {
            let packed = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = crate::packed_mad_expression(packed, "a", "b", "c", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedDotVop3 { op, dst, src0, src1, src2 } => {
            let packed = op.lowering();
            let helper = crate::dot_helper_name(packed);
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            writeln!(out, "v[{dst}]=xenora_{helper}(a,b,c); vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedFloatVop3 { op, dst, src0, src1, low_neg, high_neg, select } => {
            let packed = op.lowering();
            let a = apply_packed_neg(&vread(src0), low_neg & 1, high_neg & 1);
            let b = apply_packed_neg(&vread(src1), low_neg & 2, high_neg & 2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = crate::packed_expression(packed, "a", "b", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedFloatTernaryVop3 { op, dst, src0, src1, src2, low_neg, high_neg, select } => {
            let packed = op.lowering();
            let a = apply_packed_neg(&vread(src0), low_neg & 1, high_neg & 1);
            let b = apply_packed_neg(&vread(src1), low_neg & 2, high_neg & 2);
            let c = apply_packed_neg(&vread(src2), low_neg & 4, high_neg & 4);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = crate::packed_mad_expression(packed, "a", "b", "c", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorCompare { op, src0, src1 } => {
            if is_64_bit_compare(op) {
                let a = read_pair_source(src0)?;
                let b = (vread(src1), vread(src1 + 1));
                let pass = compare_64(op, (&a.0, &a.1), (&b.0, &b.1))?;
                writeln!(
                    out,
                    "bool pass=false; if(active) {{ pass={pass}; }}"
                )
                .unwrap();
            } else {
                let a = read_source(src0)?;
                let b = vread(src1);
                let pass = phoenix_v32_compare(op, &a, &b).map_err(str::to_owned)?;
                writeln!(
                    out,
                    "bool pass=false; if(active) {{ uint a={a}; uint b={b}; pass={pass}; }}"
                )
                .unwrap();
            }
            emit_ballot(out, "active && pass", Ballot::Vcc);
        }
        VectorCompareVop3 { .. } | VectorCompareVop3Pair { .. } => {
            return Err(
                "VOP3 compare mask destinations are Wave32-only and are not lowered in this Wave64 ABI"
                    .into(),
            );
        }
        NativeCmpxEqU32Mixed{src0,src1}=>{
            let a=read_source(src0)?;let b=vread(src1);
            writeln!(out,"bool pass=false; if(active) {{ uint a={a}; uint b={b}; pass=(a==b); }}").unwrap();
            emit_ballot(out,"active && pass",Ballot::Exec);
        }
        NativeCmpxEqU32 { src } => {
            let a = vread(src);
            writeln!(out, "bool pass=false; if(active) pass=({a}==0u);").unwrap();
            emit_ballot(out, "active && pass", Ballot::Exec);
        }
        NativeCndmaskImmediate { dst, src0, src1 } => {
            let value = format!(
                "(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?0x{src1:08x}u:0x{src0:08x}u)"
            );
            out.push_str("if(active && (!svalid[106]||!svalid[107])) fault=true;\n");
            emit_vwrite(out, dst, &value);
        }
        // PHOENIX_V70_READFIRSTLANE: true lane-0 read into an SGPR (like
        // NativeReadLane below). Register sources go through the lane
        // scratch exchange (lane 0 of the full 64-lane wave, not a
        // half-wave); scalar/immediate sources are uniform by construction
        // and are written directly.
        NativeReadFirstLane { dst, src } => match src {
            VectorSource::Register(r) => {
                writeln!(
                    out,
                    "scratch[lane]=v[{r}]; scratch_valid[lane]=vvalid[{r}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(scratch_valid[0u]==0u) fault=true; uint value=scratch[0u]; threadgroup_barrier(mem_flags::mem_threadgroup);"
                )
                .unwrap();
                emit_swrite(out, dst, "value")?;
            }
            _ => {
                let value = read_source(src)?;
                emit_swrite(out, dst, &value)?;
            }
        },
        NativeReadLane { dst, src, lane: from } => {
            if from >= 64 {
                return Err("readlane source lane out of range".into());
            }
            writeln!(
                out,
                "scratch[lane]=v[{src}]; scratch_valid[lane]=vvalid[{src}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(scratch_valid[{from}u]==0u) fault=true; uint value=scratch[{from}u]; threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
            emit_swrite(out, dst, "value")?;
        }
        ScalarUnary { op, dst, src } => {
            if op.writes_exec() {
                if dst == 126 {
                    return Err("saveexec destination cannot be exec_lo".into());
                }
                let src = read_scalar(src)?;
                let (value, writes_value) = saveexec_value(op, &src);
                writeln!(
                    out,
                    "uint saved=s[126]; uint next={value}; s[126]=next; s[126]&=initial_lo; scc=(next!=0u); scc_known=true; svalid[126]=true;"
                )
                .unwrap();
                emit_swrite(out, dst, if writes_value { "next" } else { "saved" })?;
            } else {
                let src = read_scalar(src)?;
                let (value, scc) = scalar_unary_value(op, &src);
                emit_swrite(out, dst, &value)?;
                if let Some(scc) = scc {
                    writeln!(out, "scc={scc}; scc_known=true;").unwrap();
                }
            }
        }
        ScalarAlu { op, dst, src0, src1 } => {
            let a = read_scalar(src0)?;
            let b = read_scalar(src1)?;
            if op.reads_scc() {
                out.push_str("if(!scc_known) fault=true;\n");
            }
            writeln!(out, "uint a={a}; uint b={b};").unwrap();
            let (value, scc) = scalar_alu_value(op, "a", "b");
            emit_swrite(out, dst, &value)?;
            if let Some(scc) = scc {
                writeln!(out, "scc=({scc}); scc_known=true;").unwrap();
            }
        }
        ScalarCompare { op, src0, src1 } => {
            use ScalarCompareOp::*;
            if matches!(op, CmpEqU64 | CmpLgU64) {
                let a = read_pair_scalar(src0)?;
                let b = read_pair_scalar(src1)?;
                let test = scalar_compare_pair(op, (&a.0, &a.1), (&b.0, &b.1))?;
                writeln!(out, "scc=({test}); scc_known=true;").unwrap();
            } else {
                let a = read_scalar(src0)?;
                let b = read_scalar(src1)?;
                let test = scalar_compare(op, &a, &b)?;
                writeln!(out, "uint a={a}; uint b={b}; scc=({test}); scc_known=true;").unwrap();
            }
        }
        ScalarBitTest { op, src0, src1 } => {
            use ScalarBitTestOp::*;
            let bit = sread(src1)?;
            let value = match op {
                BitCmp0B32 | BitCmp1B32 => {
                    let word = sread(src0)?;
                    format!("((({word})>>(({bit})&31u))&1u)")
                }
                BitCmp0B64 | BitCmp1B64 => {
                    let lo = sread(src0)?;
                    let hi = sread(src0 + 1)?;
                    format!("((((ulong({hi})<<32ul)|ulong({lo}))>>(({bit})&63ul))&1ul)")
                }
            };
            let expect = if matches!(op, BitCmp1B32 | BitCmp1B64) {
                "1u"
            } else {
                "0u"
            };
            writeln!(out, "scc=({value})=={expect}; scc_known=true;").unwrap();
        }
        ScalarImmediate { op, dst, simm16 } => {
            let old = sread(dst)?;
            let (value, scc) = scalar_immediate_value(op, &old, simm16);
            if op == ScalarImmediateOp::CmovkI32 {
                out.push_str("if(!scc_known) fault=true;\n");
            }
            if let Some(value) = value {
                emit_swrite(out, dst, &value)?;
            }
            if let Some(scc) = scc {
                writeln!(out, "scc=({scc}); scc_known=true;").unwrap();
            }
        }
        ScalarImmediateCompare { op, src, simm16 } => {
            let value = sread(src)?;
            let test = scalar_immediate_compare(op, &value, simm16);
            writeln!(out, "uint a={value}; scc=({test}); scc_known=true;").unwrap();
        }
        ScalarBufferLoad {dst,resource,offset,soffset,dwords} => {
            let layout=runtime.ok_or("raw scalar load requires runtime ABI")?;
            if soffset.is_some() || offset%4!=0 || !matches!(dwords,1|2|4|8|16){return Err("V37.5 raw scalar load shape".into());}
            runtime_raw_load(out,layout,resource,dst,dwords,&format!("{offset}u"),true)?;
        }
        NativeBufferLoad3 {dst,address,resource} => {
            runtime_raw_load(out,runtime.ok_or("raw vector load requires runtime ABI")?,resource,dst,3,&vread(address),false)?;
        }
        NativeBufferLoad4Offset {dst,address,resource} => {
            runtime_raw_load(out,runtime.ok_or("raw vector load requires runtime ABI")?,resource,dst,4,&vread(address),false)?;
        }
        ScalarPointerLoad { dst, base, offset, dwords } => {
            if base % 2 != 0
                || base > 104
                || usize::from(dst) + usize::from(dwords) > 106
                || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                || offset % 4 != 0
            {
                return Err("invalid scalar load".into());
            }
            if abi.regions.is_empty() {
                return Err("scalar pointer has no immutable resource regions".into());
            }
            writeln!(
                out,
                "uint ptr_hi={}; uint ptr_lo={}; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-{offset}ul) fault=true; else {{ address+={offset}ul;",
                sread(base + 1)?,
                sread(base)?
            )
            .unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(
                out,
                "if((address&3ul)!=0ul || address>0xfffffffffffffffful-{bytes}ul) fault=true; else {{ bool found=false;"
            )
            .unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(
                    out,
                    "if(address>={}ul && address+{bytes}ul<={end}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",
                    r.address, r.address
                )
                .unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(
                        out,
                        "if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;"
                    )
                    .unwrap();
                }
                out.push_str("}\n");
            }
            out.push_str("if(!found) fault=true; }}\n");
        }
        NativeScalarPointerLoadReg { dst, base, offset, soffset, dwords } => {
            if base % 2 != 0
                || base > 104
                || usize::from(dst) + usize::from(dwords) > 106
                || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                || offset % 4 != 0
            {
                return Err("invalid scalar load".into());
            }
            if soffset>105 {return Err("V55 invalid SMEM offset register".into());}
            if abi.regions.is_empty() {
                return Err("scalar pointer has no immutable resource regions".into());
            }
            writeln!(
                out,
                "uint ptr_hi={}; uint ptr_lo={}; ulong delta=ulong({})+{offset}ul; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-delta) fault=true; else {{ address+=delta;",
                sread(base + 1)?,
                sread(base)?,
                sread(soffset)?
            )
            .unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(
                out,
                "if((address&3ul)!=0ul || address>0xfffffffffffffffful-{bytes}ul) fault=true; else {{ bool found=false;"
            )
            .unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(
                    out,
                    "if(address>={}ul && address+{bytes}ul<={end}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",
                    r.address, r.address
                )
                .unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(
                        out,
                        "if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;"
                    )
                    .unwrap();
                }
                out.push_str("}\n");
            }
            out.push_str("if(!found) fault=true; }}\n");
        }
        WaitScalarLoad | NativeWaitCounts { lgkm: 0, .. } => {
            out.push_str(
                "for(uint j=0u;j<106u;j++) if(pending[j]) {pending[j]=false;svalid[j]=true;}\n",
            );
        }
        WaitLoad | WaitStore | NativeWaitCounts { .. } => {}
        InterpolateMove {dst,parameter,attribute,component} => {
            let f=fragment.ok_or("interpolation requires explicit fragment ABI")?;
            if parameter!=2{return Err("V37.6 unsupported interpolation selector".into());}
            let i=f.interpolants.iter().position(|&x|x==(attribute,component)).ok_or("V37.6 missing interpolant")?;
            emit_vwrite(out,dst,&format!("input[{}u+gid*{}u+{i}u]",f.runtime.packet_words()?,f.interpolants.len()));
        }
        NativeCompressedExport {target:0,sources,done:true,valid_mask:true} if fragment.is_some() => {
            writeln!(out,"if(active) {{ if(exported) fault=true; uint p0={}; uint p1={}; position=as_type<uint4>(float4(float(as_type<half>(ushort(p0&65535u))),float(as_type<half>(ushort(p0>>16u))),float(as_type<half>(ushort(p1&65535u))),float(as_type<half>(ushort(p1>>16u))))); exported=true; }}",vread(sources[0]),vread(sources[1])).unwrap();
        }
        Export { target, sources } => match (target, abi.output) {
            (ExportTarget::RenderTarget{index:0,done:true},Output::Position) if fragment.is_some()=>{
                out.push_str("if(active) { if(exported) fault=true;\n");
                for (k,r) in sources.into_iter().enumerate(){writeln!(out,"position[{k}]={};",vread(r)).unwrap();}
                out.push_str("exported=true; }\n");
            }

            (ExportTarget::Position0, Output::Position) if fragment.is_none() => {
                out.push_str("if(active) { if(exported) fault=true;\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "position[{k}]={};", vread(r)).unwrap();
                }
                out.push_str("exported=true; }\n");
            }
            (ExportTarget::Position0, Output::Vertex { .. }) => {
                out.push_str("if(active) { if(exported) fault=true;\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "position[{k}]={};", vread(r)).unwrap();
                }
                out.push_str("exported=true; }\n");
            }
            (ExportTarget::Parameter(index), Output::Vertex { parameters })
                if index < parameters =>
            {
                out.push_str("if(active) {\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "parameter[{}u]={};", usize::from(index) * 4 + k, vread(r))
                        .unwrap();
                }
                writeln!(out, "exported_parameters|=1u<<{}u; }}", index).unwrap();
            }
            (target, _) => {
                return Err(format!("export target {target:?} is outside this output contract"));
            }
        },
        DataShareWrite { addr, data0, offset } => {
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, 4, &vread(data0))?;
        }
        DataShareWriteNarrow { addr, data0, offset, width } => {
            let bytes = match width {
                DataShareWriteWidth::Byte => 1,
                DataShareWriteWidth::Halfword => 2,
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, bytes, &vread(data0))?;
        }
        DataShareWriteD16High { addr, data0, offset, width } => {
            let (bytes, shift) = match width {
                DataShareWriteWidth::Byte => (1, 16),
                DataShareWriteWidth::Halfword => (2, 16),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, bytes, &format!("({}>>{shift}u)", vread(data0)))?;
        }
        DataShareWriteWide { addr, data0, offset, width } => {
            let dwords = width.dwords();
            for k in 0..dwords {
                let address = format!("(ulong({})+{}u)", vread(addr), offset + u16::from(k) * 4);
                emit_lds_store_body(out, &address, 4, &vread(data0 + k))?;
            }
            emit_lds_seal(out);
        }
        DataShareRead { dst, addr, offset } => {
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_load(out, dst, &address, 4, false)?;
        }
        DataShareReadNarrow { dst, addr, offset, width } => {
            let (bytes, sign) = match width {
                DataShareReadWidth::U8 => (1, false),
                DataShareReadWidth::I8 => (1, true),
                DataShareReadWidth::U16 => (2, false),
                DataShareReadWidth::I16 => (2, true),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_load(out, dst, &address, bytes, sign)?;
        }
        DataShareReadD16 { dst, addr, offset, width, high } => {
            let (bytes, sign) = match width {
                DataShareD16ReadWidth::U8 => (1, false),
                DataShareD16ReadWidth::I8 => (1, true),
                DataShareD16ReadWidth::U16 => (2, false),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            let shift = if high { 16 } else { 0 };
            writeln!(
                out,
                "if(active) {{ ulong ds_address={address}; uint value=0u; if((ds_address&{})!=0ul) fault=true; else if(ds_address<{LDS_BYTES}ul) {{ uint ds_first=uint(ds_address); for(uint b=0u;b<{bytes}u;b++) value|=uint(lds[ds_first+b])<<(b*8u); }}",
                if bytes == 1 { "0ul" } else { "1ul" }
            )
            .unwrap();
            if sign {
                match bytes {
                    1 => out.push_str(" value=uint(int(as_type<char>(uchar(value))));\n"),
                    _ => out.push_str(" value=uint(int(as_type<short>(ushort(value))));\n"),
                }
            }
            writeln!(
                out,
                " uint old={}; uint mask=0x{}u; v[{dst}]=(old&~mask)|((value<<{shift}u)&mask); vvalid[{dst}]=true; }}",
                vread(dst),
                if bytes == 1 { "0000ffff" } else { "ffff0000" }
            )
            .unwrap();
        }
        DataShareReadWide { dst, addr, offset, width } => {
            let dwords = width.dwords();
            for k in 0..dwords {
                let address = format!("(ulong({})+{}u)", vread(addr), offset + u16::from(k) * 4);
                emit_lds_load(out, dst + k, &address, 4, false)?;
            }
        }
        DataShareWrite2 { addr, data0, data1, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
            emit_lds_store_body(out, &first, 4, &vread(data0))?;
            let second = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
            writeln!(out, "if({first}!={second}) {{").unwrap();
            emit_lds_store_body(out, &second, 4, &vread(data1))?;
            out.push_str("}\n");
            emit_lds_seal(out);
        }
        DataShareRead2 { dst, addr, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
            emit_lds_load(out, dst, &first, 4, false)?;
            let second = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
            emit_lds_load(out, dst + 1, &second, 4, false)?;
        }
        DataShareWrite2Wide { addr, data0, data1, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset0));
            let second = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset1));
            emit_lds_store_body(out, &first, 4, &vread(data0))?;
            emit_lds_store_body(out, &format!("{first}+4ul"), 4, &vread(data0 + 1))?;
            writeln!(out, "if({first}!={second}) {{").unwrap();
            emit_lds_store_body(out, &second, 4, &vread(data1))?;
            emit_lds_store_body(out, &format!("{second}+4ul"), 4, &vread(data1 + 1))?;
            out.push_str("}\n");
            emit_lds_seal(out);
        }
        DataShareRead2Wide { dst, addr, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset0));
            let second = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset1));
            emit_lds_load(out, dst, &first, 4, false)?;
            emit_lds_load(out, dst + 1, &format!("{first}+4ul"), 4, false)?;
            emit_lds_load(out, dst + 2, &second, 4, false)?;
            emit_lds_load(out, dst + 3, &format!("{second}+4ul"), 4, false)?;
        }
        DataShareWriteAddTid { data0, offset } => {
            out.push_str("if(!svalid[124]) fault=true; uint m0=s[124];\n");
            let address = format!("(ulong(m0&0xffffu)+{offset}u+4ul*ulong(lane))");
            emit_lds_store(out, &address, 4, &vread(data0))?;
        }
        DataShareReadAddTid { dst, offset } => {
            out.push_str("if(!svalid[124]) fault=true; uint m0=s[124];\n");
            let address = format!("(ulong(m0&0xffffu)+{offset}u+4ul*ulong(lane))");
            emit_lds_load(out, dst, &address, 4, false)?;
        }
        DataShareSwizzle { dst, data, pattern } => {
            // Validate the pattern here so an unsupported mode is rejected at
            // compile time rather than in the shader.
            for lane in 0..64u32 {
                phoenix_v29_swizzle_lane(pattern, lane)?;
            }
            let target = swizzle_expression(pattern)?;
            emit_cross_lane(out, dst, data, &target)?;
        }
        DataSharePermute { dst, addr, data0, offset, scatter } => {
            // The selector is a 5-bit index inside one 32-lane half, matching
            // the independent reference. The payload of the highest active
            // sender wins when two lanes select the same destination.
            writeln!(
                out,
                "atomic_data[lane]=active?v[{data0}]:0u; atomic_address[lane]=(ulong(v[{addr}])+{offset}u); atomic_exec[lane]=active?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
            if scatter {
                out.push_str(
                    "if(lane==0u) { for(uint j=0u;j<64u;j++) { scratch[j]=0u; scratch_valid[j]=0u; } for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u) { uint sel=uint((atomic_address[s]>>2ul)&31ul); uint half=s&32u; scratch[half|sel]=atomic_data[s]; scratch_valid[half|sel]=1u; } } threadgroup_barrier(mem_flags::mem_threadgroup);",
                );
            } else {
                out.push_str(
                    "if(lane==0u) { for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u) { uint sel=uint((atomic_address[s]>>2ul)&31ul); uint half=s&32u; scratch[s]=atomic_data[half|sel]; scratch_valid[s]=1u; } } threadgroup_barrier(mem_flags::mem_threadgroup);",
                );
            }
            writeln!(
                out,
                "if(active) {{ v[{dst}]=scratch[lane]; vvalid[{dst}]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
        DataShareAtomicAdd { addr, data0, offset } => {
            emit_atomic(out, None, &vread(addr), &vread(data0), None, offset, "OLD+DATA")?;
        }
        DataShareAtomicAddReturn { dst, addr, data0, offset } => {
            emit_atomic(out, Some(dst), &vread(addr), &vread(data0), None, offset, "OLD+DATA")?;
        }
        DataShareAtomicAddF32 { dst, addr, data0, offset } => {
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset,
                "as_type<uint>(as_type<float>(OLD)+as_type<float>(DATA))")?;
        }
        DataShareAtomicBitwise { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareBitwiseOp::And => "OLD&DATA",
                DataShareBitwiseOp::Or => "OLD|DATA",
                DataShareBitwiseOp::Xor => "OLD^DATA",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicMinMax { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareMinMaxOp::MinI32 => "as_type<uint>(min(as_type<int>(OLD),as_type<int>(DATA)))",
                DataShareMinMaxOp::MaxI32 => "as_type<uint>(max(as_type<int>(OLD),as_type<int>(DATA)))",
                DataShareMinMaxOp::MinU32 => "min(OLD,DATA)",
                DataShareMinMaxOp::MaxU32 => "max(OLD,DATA)",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicArithmetic { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareArithmeticOp::Sub => "OLD-DATA",
                DataShareArithmeticOp::Rsub => "DATA-OLD",
                DataShareArithmeticOp::Inc => "OLD>=DATA?0u:OLD+1u",
                DataShareArithmeticOp::Dec => "OLD==0u?DATA:OLD-1u",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicExchange { op, dst, addr, data0, data1, offset } => {
            let second = match op {
                DataShareExchangeOp::Exchange => "0u".to_owned(),
                _ => {
                    let data1 = data1.ok_or("exchange atomic needs two data operands")?;
                    vread(data1)
                }
            };
            let update = match op {
                DataShareExchangeOp::MaskedOr => "(OLD&~DATA)|DATA2",
                DataShareExchangeOp::CompareStore => "(OLD==DATA)?DATA2:OLD",
                // The reference compares the two bit patterns as floats and
                // accepts either equal values or two signed zeros. A NaN on
                // either side never stores.
                DataShareExchangeOp::CompareStoreF32 => {
                    "((as_type<float>(OLD)==as_type<float>(OLD)) && (as_type<float>(DATA)==as_type<float>(DATA)) && ((OLD==DATA)||(((OLD|DATA)&0x7fffffffu)==0u)))?DATA2:OLD"
                }
                DataShareExchangeOp::Exchange => "DATA",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), Some(&second), offset, update)?;
        }
        DataShareAtomicExchange2 { dst, addr, data0, data1, offset0, offset1, stride } => {
            emit_pair_atomic(out, dst, addr, data0, data1, offset0, offset1, stride)?;
        }
        Barrier => {
            out.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
        }
        other => {
            return Err(format!(
                "unsupported decoded instruction at {:#x}: {other:?}",
                d.offset
            ));
        }
    }
    writeln!(out, "pc={next}u; break; }}").unwrap();
    Ok(())
}

fn apply_float_modifiers(source: &str, abs_bit: u8, neg_bit: u8) -> String {
    let mut value = format!("({source})");
    if abs_bit != 0 {
        value = format!("as_type<uint>(fabs(as_type<float>({value})))");
    }
    if neg_bit != 0 {
        value = format!("as_type<uint>(-as_type<float>({value}))");
    }
    value
}

fn apply_packed_neg(source: &str, low_neg: u8, high_neg: u8) -> String {
    if low_neg == 0 && high_neg == 0 {
        return format!("({source})");
    }
    let low = format!("(({source})&0xffffu)");
    let high = format!("((({source})>>16u)&0xffffu)");
    let low = if low_neg != 0 {
        format!("({low}^0x8000u)")
    } else {
        low
    };
    let high = if high_neg != 0 {
        format!("({high}^0x8000u)")
    } else {
        high
    };
    format!("({low}|({high}<<16u))")
}

fn read_pair_source(source: VectorSource) -> Result<(String, String), String> {
    match source {
        VectorSource::Register(r) => Ok((vread(r), vread(r + 1))),
        VectorSource::Scalar(r) => Ok((sread(r)?, sread(r + 1)?)),
        VectorSource::Immediate(x) => Ok((
            format!("0x{x:08x}u"),
            format!("0x{:08x}u", if (x as i32) < 0 { u32::MAX } else { 0 }),
        )),
        VectorSource::Dpp(_) => Err("64-bit DPP source is not supported".into()),
    }
}

fn read_pair_scalar(source: ScalarSource) -> Result<(String, String), String> {
    match source {
        ScalarSource::Register(r) => Ok((sread(r)?, sread(r + 1)?)),
        ScalarSource::Immediate(x) => Ok((
            format!("0x{x:08x}u"),
            format!("0x{:08x}u", if (x as i32) < 0 { u32::MAX } else { 0 }),
        )),
    }
}

fn swizzle_expression(pattern: u16) -> Result<String, String> {
    match pattern {
        0..=0x7fff => Ok(format!(
            "((lane&32u)|((((lane&31u)&{}u)|{}u)^{}u))",
            pattern & 31,
            (pattern >> 5) & 31,
            (pattern >> 10) & 31
        )),
        0x8000..=0xbfff => Ok(format!(
            "((lane&60u)|(({}u>>(2u*(lane&3u)))&3u))",
            pattern & 255
        )),
        _ => Err("unsupported DS swizzle mode".into()),
    }
}

/// Apply one serialized dword LDS atomic.
///
/// Every active lane publishes its address and operands, lane 0 applies the
/// updates in lane order, then each lane collects its own previous value.
/// Misaligned addresses fault in the owning lane; out-of-range word indices
/// return zero without a write, matching `xenora_ref::apply_lds_atomic`.
/// `update` uses `OLD`, `DATA` and `DATA2` as placeholders.
fn emit_atomic(
    out: &mut String,
    dst: Option<u8>,
    addr: &str,
    data0: &str,
    data1: Option<&str>,
    offset: u16,
    update: &str,
) -> Result<(), String> {
    let second = data1.unwrap_or("0u");
    writeln!(
        out,
        "atomic_address[lane]=(ulong({addr})+{offset}u); atomic_data[lane]={data0}; atomic_data2[lane]={second}; atomic_exec[lane]=active?1u:0u; if(active && (atomic_address[lane]&3ul)!=0ul) fault=true; threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    let value = update
        .replace("DATA2", "atomic_data2[s]")
        .replace("DATA", "atomic_data[s]")
        .replace("OLD", "old");
    writeln!(
        out,
        "if(lane==0u) {{ for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u && (atomic_address[s]&3ul)==0ul) {{ uint old=0u; if(atomic_address[s]<{LDS_BYTES}ul) {{ uint ds_address=uint(atomic_address[s]); old=uint(lds[ds_address])|(uint(lds[ds_address+1u])<<8u)|(uint(lds[ds_address+2u])<<16u)|(uint(lds[ds_address+3u])<<24u); uint value={value}; for(uint b=0u;b<4u;b++) lds[ds_address+b]=uchar((value>>(b*8u))&0xffu); }} atomic_return[s]=old; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    if let Some(dst) = dst {
        writeln!(
            out,
            "if(active) {{ v[{dst}]=atomic_return[lane]; vvalid[{dst}]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
        )
        .unwrap();
    }
    Ok(())
}

/// `ds_atomic_cmp_swap`/`ds_append`-style pair exchange. Both dwords are
/// published as one lane-ordered transaction, so a lane that swaps with
/// itself sees its own prior value for both halves.
fn emit_pair_atomic(
    out: &mut String,
    dst: u8,
    addr: u8,
    data0: u8,
    data1: u8,
    offset0: u8,
    offset1: u8,
    stride: DataSharePairStride,
) -> Result<(), String> {
    let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
    let second = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
    writeln!(
        out,
        "atomic_address[lane]={first}; atomic_address2[lane]={second}; atomic_data[lane]={}; atomic_data2[lane]={}; atomic_exec[lane]=active?1u:0u; if(active && (((atomic_address[lane]&3ul)!=0ul)||((atomic_address2[lane]&3ul)!=0ul))) fault=true; threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) {{ for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u && (atomic_address[s]&3ul)==0ul && (atomic_address2[s]&3ul)==0ul) {{ uint a=uint(atomic_address[s]); uint b=uint(atomic_address2[s]); uint old=0u,old2=0u; if(atomic_address[s]<{LDS_BYTES}ul) {{ old=uint(lds[a])|(uint(lds[a+1u])<<8u)|(uint(lds[a+2u])<<16u)|(uint(lds[a+3u])<<24u); uint value=atomic_data[s]; for(uint k=0u;k<4u;k++) lds[a+k]=uchar((value>>(k*8u))&0xffu); }} if(b!=a && atomic_address2[s]<{LDS_BYTES}ul) {{ old2=uint(lds[b])|(uint(lds[b+1u])<<8u)|(uint(lds[b+2u])<<16u)|(uint(lds[b+3u])<<24u); uint value=atomic_data2[s]; for(uint k=0u;k<4u;k++) lds[b+k]=uchar((value>>(k*8u))&0xffu); }} atomic_return[s]=old; atomic_return2[s]=old2; }} }} threadgroup_barrier(mem_flags::mem_threadgroup); if(active) {{ v[{dst}]=atomic_return[lane]; v[{dst}+1u]=atomic_return2[lane]; vvalid[{dst}]=true; vvalid[{dst}+1u]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);",
        vread(data0),
        vread(data1)
    )
    .unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// Kernel assembly
// ---------------------------------------------------------------------------

const HEADER: &str = r#"#include <metal_stdlib>
using namespace metal;
inline uint rdv(thread uint* v,thread bool* valid,uint r,thread bool& fault) {
    if(!valid[r]) {fault=true;return 0u;} return v[r];
}
inline uint rds(thread uint* s,thread bool* valid,thread bool* pending,uint r,thread bool& fault) {
    if(!valid[r]||pending[r]) {fault=true;return 0u;} return s[r];
}
inline uint xenora_brev(uint v) {
    v = ((v >> 1u) & 0x55555555u) | ((v & 0x55555555u) << 1u);
    v = ((v >> 2u) & 0x33333333u) | ((v & 0x33333333u) << 2u);
    v = ((v >> 4u) & 0x0f0f0f0fu) | ((v & 0x0f0f0f0fu) << 4u);
    v = ((v >> 8u) & 0x00ff00ffu) | ((v & 0x00ff00ffu) << 8u);
    return (v >> 16u) | (v << 16u);
}
inline uint xenora_bfe_u32(uint a, uint b) {
    uint offset = b & 31u;
    uint width = (b >> 16u) & 0x7fu;
    uint shifted = a >> offset;
    if (width == 0u) { return 0u; }
    if (width >= 32u) { return shifted; }
    return shifted & ((1u << width) - 1u);
}
inline uint xenora_bfe_i32(uint a, uint b) {
    uint offset = b & 31u;
    uint width = (b >> 16u) & 0x7fu;
    uint shifted = as_type<uint>(as_type<int>(a) >> offset);
    if (width == 0u) { return 0u; }
    if (width >= 32u) { return shifted; }
    uint unused = 32u - width;
    return as_type<uint>((as_type<int>(shifted << unused)) >> unused);
}
"#;

pub fn compile(code: &[u8], abi: &Abi) -> Result<String, String> {
    if code.is_empty() || code.len() > MAX_CODE || code.len() % 4 != 0 {
        return Err("invalid native code extent".into());
    }
    let nodes =
        xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|e| format!("native decode: {e:?}"))?;
    compile_decoded(&nodes, abi)
}

pub fn compile_decoded(nodes: &[DecodedInstruction], abi: &Abi) -> Result<String, String> {
    compile_decoded_impl(nodes,abi,None,None)
}
fn compile_decoded_impl(nodes: &[DecodedInstruction], abi: &Abi, runtime:Option<&RuntimeWaveAbi>, fragment:Option<&FragmentWaveAbi>) -> Result<String, String> {
    abi.validate()?;
    check_nodes(nodes)?;
    if fragment.is_none() && abi.output != Output::Register(0)
        && matches!(abi.output, Output::Position | Output::Vertex { .. })
        && !nodes.iter().any(|d| {
            matches!(
                d.instruction,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    ..
                }
            )
        })
    {
        return Err("vertex position export missing".into());
    }
    let mut body = String::new();
    for i in 0..nodes.len() {
        emit_instruction(&mut body, nodes, i, abi, runtime, fragment)?;
    }
    let helpers = phoenix_v32_helpers(&body);
    let mut out = String::from(HEADER);
    out.push_str(crate::PACKED_SAT_HELPERS);
    out.push_str(crate::DOT_HELPERS);
    out.push_str(&helpers);
    if runtime.is_none() {
    for (i, r) in abi.regions.iter().enumerate() {
        write!(out, "constant uint region{i}[{}]={{", r.words.len()).unwrap();
        for (j, word) in r.words.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            write!(out, "0x{word:08x}u").unwrap();
        }
        out.push_str("};\n");
    }
    }
    let parameter_declaration = match abi.output {
        Output::Vertex { parameters } => {
            format!("uint parameter[{}]={{0u}};", (usize::from(parameters) * 4).max(1))
        }
        _ => String::new(),
    };
    writeln!(
        out,
        r#"kernel void phoenix_v36_wave(device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]], uint gid [[thread_position_in_grid]],
    uint lane [[thread_index_in_threadgroup]], uint width [[threads_per_threadgroup]]) {{
    #pragma clang fp contract(off)
    #pragma clang fp reassociate(off)
    if(width!=64u) return;
    threadgroup uint scratch[64]; threadgroup uint scratch_valid[64];
    threadgroup uint dpp[64]; threadgroup uint dpp_valid[64];
    threadgroup uchar lds[{LDS_BYTES}]; threadgroup uint lds_stamp[{LDS_BYTES}];
    threadgroup ulong ds_address[64]; threadgroup uint ds_payload[64];
    threadgroup uint ds_bytes[64]; threadgroup uint ds_exec[64]; threadgroup uint ds_conflict;
    threadgroup ulong atomic_address[64]; threadgroup ulong atomic_address2[64];
    threadgroup uint atomic_data[64]; threadgroup uint atomic_data2[64];
    threadgroup uint atomic_data0[64]; threadgroup uint atomic_return[64];
    threadgroup uint atomic_return2[64]; threadgroup uint atomic_exec[64];
    threadgroup uint atomic_slot[64]; threadgroup uint ds_seq;
    uint v[256]={{0u}}; bool vvalid[256]={{false}};
    uint s[128]={{0u}}; bool svalid[128]={{false}}; bool pending[128]={{false}};
    uint4 position=uint4(0u); bool exported=false; uint exported_parameters=0u;
    {parameter_declaration}
    bool fault=false,finished=false,scc=false,scc_known=false;
    uint pc=0u;
    for(uint j=lane;j<{LDS_BYTES}u;j+=64u) {{ lds[j]=uchar(0u); lds_stamp[j]=0xffffffffu; }}
    if(lane==0u) ds_seq=0u;
    threadgroup_barrier(mem_flags::mem_threadgroup);
"#
    )
    .unwrap();
    writeln!(
        out,
        "uint base=gid-lane; uint initial_lo=0u,initial_hi=0u; for(uint j=0u;j<32u;j++) {{ if(base+j<{}u) initial_lo|=1u<<j; if(base+j+32u<{}u) initial_hi|=1u<<j; }}",
        abi.invocations, abi.invocations
    )
    .unwrap();
    out.push_str("s[126]=initial_lo;s[127]=initial_hi;svalid[126]=true;svalid[127]=true;\n");
    if let Some(layout)=runtime{
        for (j,&r) in layout.vgprs.iter().enumerate(){
            writeln!(out,"v[{r}]=input[gid*{}u+{j}u];vvalid[{r}]=true;",layout.vgprs.len()).unwrap();
        }
        for i in 0..abi.regions.len(){
            writeln!(out,"device const uint* region{i}=input+{}u;",layout.region_offset(i)).unwrap();
        }
    }else{
    writeln!(out, "v[{}]=input[gid];vvalid[{}]=true;", abi.input, abi.input).unwrap();
    }
    if let Some(r) = abi.lane {
        writeln!(out, "v[{r}]=lane;vvalid[{r}]=true;").unwrap();
    }
    if let Some(r) = abi.vertex_id {
        writeln!(out, "v[{r}]=gid;vvalid[{r}]=true;").unwrap();
    }
    if let Some(layout)=runtime{
        for (i,&(r,_)) in abi.scalar_words.iter().enumerate(){
            writeln!(out,"s[{r}]=input[{}u];svalid[{r}]=true;",layout.scalar_offset()+i).unwrap();
        }
    }else{
    for &(r, x) in &abi.scalar_words {
        writeln!(out, "s[{r}]=0x{x:08x}u;svalid[{r}]=true;").unwrap();
    }
    }
    writeln!(
        out,
        "for(uint fuel=0u;fuel<{}u&&!finished;fuel++) {{",
        abi.max_steps
    )
    .unwrap();
    out.push_str(
        "if((s[126]&~initial_lo)!=0u || (s[127]&~initial_hi)!=0u) fault=true; s[126]&=initial_lo;s[127]&=initial_hi; bool active=((s[126u+(lane>>5u)]>>(lane&31u))&1u)!=0u; switch(pc) {\n",
    );
    out.push_str(&body);
    out.push_str("default: fault=true;finished=true;break; } }\n");
    out.push_str(
        "if(!finished) fault=true; for(uint j=0u;j<106u;j++) if(pending[j]) fault=true;\n",
    );
    match abi.output {
        Output::Register(r) => {
            writeln!(out, "if(gid<{}u && !vvalid[{r}]) fault=true;", abi.invocations)
                .unwrap();
        }
        Output::Position => {
            writeln!(
                out,
                "if(gid<{}u && (!exported || !all(isfinite(as_type<float4>(position))))) fault=true;",
                abi.invocations
            )
            .unwrap();
        }
        Output::Vertex { parameters } => {
            let mask = (1u32 << parameters) - 1;
            writeln!(
                out,
                "if(gid<{}u && (!exported || (exported_parameters&0x{mask:08x}u)!=0x{mask:08x}u || !all(isfinite(as_type<float4>(position))))) fault=true;",
                abi.invocations
            )
            .unwrap();
        }
    }
    out.push_str(
        "scratch[lane]=fault?1u:0u;threadgroup_barrier(mem_flags::mem_threadgroup); bool failed=false;for(uint j=0u;j<64u;j++) failed|=scratch[j]!=0u;\n",
    );
    match abi.output {
        Output::Register(r) => {
            writeln!(
                out,
                "output[gid*4u]=v[{r}]; output[gid*4u+1u]=failed?1u:0u; output[gid*4u+2u]=s[126];output[gid*4u+3u]=s[127];"
            )
            .unwrap();
        }
        Output::Position => {
            out.push_str(
                "for(uint j=0u;j<4u;j++) output[gid*4u+j]=failed?0x7fc00000u:position[j];\n",
            );
        }
        Output::Vertex { parameters } => {
            writeln!(
                out,
                "uint stride={}u; for(uint j=0u;j<4u;j++) output[gid*stride+j]=failed?0x7fc00000u:position[j];",
                4 + 4 * usize::from(parameters)
            )
            .unwrap();
            writeln!(
                out,
                "for(uint j=0u;j<{}u;j++) output[gid*stride+4u+j]=failed?0u:parameter[j];",
                usize::from(parameters) * 4
            )
            .unwrap();
        }
    }
    out.push_str("}\n");
    Ok(out)
}

// ---------------------------------------------------------------------------
// Host readback
// ---------------------------------------------------------------------------

pub fn read_register_output(words: &[u32], abi: &Abi) -> Result<Vec<u32>, String> {
    if !matches!(abi.output, Output::Register(_))
        || words.len() != abi.padded_invocations()? * 4
    {
        return Err("wrong output shape".into());
    }
    if words.chunks_exact(4).any(|x| x[1] != 0) {
        return Err("wave execution fault".into());
    }
    Ok(words
        .chunks_exact(4)
        .take(abi.invocations as usize)
        .map(|x| x[0])
        .collect())
}

pub fn read_positions(words: &[u32], abi: &Abi) -> Result<Vec<[f32; 4]>, String> {
    if !matches!(abi.output, Output::Position | Output::Vertex { .. }) {
        return Err("wrong position output mode".into());
    }
    let stride = abi.words_per_invocation();
    if words.len() != abi.padded_invocations()? * stride {
        return Err("wrong position output shape".into());
    }
    let mut positions = Vec::with_capacity(abi.invocations as usize);
    for x in words
        .chunks_exact(stride)
        .take(abi.invocations as usize)
    {
        let p = std::array::from_fn(|i| f32::from_bits(x[i]));
        if !p.iter().all(|value| value.is_finite()) {
            return Err("invalid vertex export or execution fault".into());
        }
        positions.push(p);
    }
    Ok(positions)
}

pub fn read_parameters(words: &[u32], abi: &Abi) -> Result<Vec<Vec<[f32; 4]>>, String> {
    let Output::Vertex { parameters } = abi.output else {
        return Err("parameter read requires a vertex output".into());
    };
    let stride = abi.words_per_invocation();
    if words.len() != abi.padded_invocations()? * stride {
        return Err("wrong parameter output shape".into());
    }
    let mut result = Vec::with_capacity(abi.invocations as usize);
    for x in words
        .chunks_exact(stride)
        .take(abi.invocations as usize)
    {
        if !x[..4].iter().all(|word| f32::from_bits(*word).is_finite()) {
            return Err("invalid vertex export or execution fault".into());
        }
        let mut slot = Vec::with_capacity(usize::from(parameters));
        for p in 0..usize::from(parameters) {
            slot.push(std::array::from_fn(|i| f32::from_bits(x[4 + p * 4 + i])));
        }
        result.push(slot);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(offset: usize, instruction: Instruction) -> DecodedInstruction {
        DecodedInstruction {
            offset,
            byte_len: 4,
            instruction,
        }
    }

    #[test]
    fn phoenix_v36_exec_mask_and_saveexec() {
        use ScalarSource::Register as S;
        use VectorSource::Immediate;
        let mut abi = Abi::register(128, 8, 8);
        abi.lane = Some(4);
        let nodes = [
            d(0, Instruction::NativeCmpxEqU32 { src: 4 }),
            d(4, Instruction::ScalarUnary {
                op: ScalarUnaryOp::AndSaveExecB32,
                dst: 0,
                src: S(126),
            }),
            d(8, Instruction::MoveB32 { dst: 8, src: Immediate(19) }),
            d(12, Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 126,
                src: S(0),
            }),
            d(16, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&nodes, &abi).unwrap();
        assert!(msl.contains("uint saved=s[126]"));
        assert!(msl.contains("s[126]&=initial_lo"));
        assert!(msl.contains("scratch[lane]=(active && pass)?1u:0u"));
        assert!(msl.contains("phoenix_v36_wave"));
    }

    #[test]
    fn phoenix_v36_dpp_and_lds_codegen() {
        let abi = Abi::register(64, 0, 0);
        let dpp = DppSource {
            register: 8,
            kind: DppKind::Dpp16 {
                control: Dpp16Control::QuadPerm([3, 2, 1, 0]),
                fetch_inactive: false,
                bound_control: true,
                row_mask: 0xf,
                bank_mask: 0xf,
            },
        };
        let nodes = [
            d(0, Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0x11223344) }),
            d(4, Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst: 9,
                src0: VectorSource::Dpp(dpp),
                src1: 8,
            }),
            d(8, Instruction::DataShareWrite { addr: 8, data0: 9, offset: 0 }),
            d(12, Instruction::DataShareRead { dst: 10, addr: 8, offset: 0 }),
            d(16, Instruction::EndProgram),
        ];
        for lane in 0..64 {
            assert!(phoenix_v29_swizzle_lane(0x041f, lane).is_ok());
        }
        let msl = compile_decoded(&nodes, &abi).unwrap();
        assert!(msl.contains("dpp[lane]=v[8]"));
        assert!(msl.contains("1u<<(lane/16u)"));
        assert!(msl.contains("dpp_valid[sel]==0u"));
        // The store is applied by the owning thread in lane order so that
        // per-byte conflict detection cannot race.
        assert!(msl.contains("lds[byte]=uchar((ds_payload[s]>>(b*8u))&0xffu)"));
        assert!(msl.contains("lds_stamp[byte]==ds_seq"));
        assert!(msl.contains("if(ds_conflict!=0u) fault=true;"));
    }

    #[test]
    fn phoenix_v36_branch_validation() {
        let abi = Abi::register(64, 0, 0);
        let nodes = [
            d(0, Instruction::Branch { target: 8 }),
            d(4, Instruction::EndProgram),
            d(8, Instruction::EndProgram),
        ];
        assert!(compile_decoded(&nodes, &abi).is_ok());
        let bad = [
            d(0, Instruction::Branch { target: 6 }),
            d(4, Instruction::EndProgram),
        ];
        assert!(compile_decoded(&bad, &abi).is_err());
    }

    #[test]
    fn phoenix_v36_vertex_output_shape() {
        let abi = Abi::vertex(65, 0, 2);
        assert_eq!(abi.padded_invocations().unwrap(), 128);
        assert_eq!(abi.words_per_invocation(), 12);
        let total = abi.padded_invocations().unwrap() * abi.words_per_invocation();
        let mut words = vec![0u32; total];
        for chunk in words.chunks_exact_mut(12) {
            chunk[0] = 1.0f32.to_bits();
            chunk[1] = 2.0f32.to_bits();
            chunk[2] = 3.0f32.to_bits();
            chunk[3] = 1.0f32.to_bits();
        }
        let positions = read_positions(&words, &abi).unwrap();
        assert_eq!(positions.len(), 65);
        assert_eq!(positions[0], [1.0, 2.0, 3.0, 1.0]);
        let parameters = read_parameters(&words, &abi).unwrap();
        assert_eq!(parameters.len(), 65);
        assert_eq!(parameters[0].len(), 2);
        words[0] = 0x7fc00000;
        assert!(read_positions(&words, &abi).is_err());
    }

    #[test]
    fn phoenix_v36_scalar_lowering_examples() {
        use ScalarAluOp::*;
        let (value, scc) = scalar_alu_value(AddU32, "a", "b");
        assert!(value.contains("a+b"));
        assert!(scc.unwrap().contains("ulong"));
        let (value, _) = scalar_alu_value(BfmB32, "a", "b");
        assert!(value.contains("1u<<"));
        let (value, scc) = scalar_unary_value(ScalarUnaryOp::Ff1I32B32, "x");
        assert!(value.contains("ctz"));
        assert!(scc.is_none());
        assert!(scalar_compare(ScalarCompareOp::CmpLtI32, "a", "b")
            .unwrap()
            .contains("as_type<int>"));
    }
}


// PHOENIX_V37_5_WAVE_RUNTIME
/// Explicit immutable raw byte-addressed buffer contract. The caller must
/// establish that this descriptor has raw, unformatted offset-only semantics.
/// Its four exact SGPR words are checked at execution, not inferred from VA.
/// This is deliberately not a general AMD typed/structured descriptor decoder.
#[derive(Clone, Debug)]
pub struct RuntimeRawBuffer {
    pub descriptor: [u32;4],
    pub region: usize,
}

/// Layout for runtime Wave64 inputs. `base.scalar_words` supplies register
/// identities; `base.regions` supplies address and size, not contents. Values
/// are provided to packet() on each dispatch. The layout is part of the PSO.
#[derive(Clone, Debug)]
pub struct RuntimeWaveAbi {
    pub base: Abi,
    pub vgprs: Vec<u8>,
    pub raw_buffers: Vec<RuntimeRawBuffer>,
}
impl RuntimeWaveAbi {
    pub fn validate(&self)->Result<(),String>{
        self.base.validate()?;
        if self.vgprs.is_empty() || self.vgprs.len()>32 || !self.vgprs.contains(&self.base.input) || self.raw_buffers.len()>32 || self.base.regions.len()>32 {
            return Err("V37.5 invalid runtime layout count".into());
        }
        let mut seen=[false;256];
        for &r in &self.vgprs {
            if std::mem::replace(&mut seen[usize::from(r)],true) || self.base.lane==Some(r) || self.base.vertex_id==Some(r) {
                return Err("V37.5 overlapping VGPR inputs".into());
            }
        }
        for (i,b) in self.raw_buffers.iter().enumerate(){
            let r=self.base.regions.get(b.region).ok_or("V37.5 raw region index")?;
            let addr=u64::from(b.descriptor[0]) | (u64::from(b.descriptor[1]&0xffff)<<32);
            if addr!=r.address || addr==0 || self.raw_buffers[..i].iter().any(|old|old.descriptor==b.descriptor) {
                return Err("V37.5 raw descriptor address or duplicate".into());
            }
        }
        Ok(())
    }
    fn scalar_offset(&self)->usize {
        self.base.invocations.div_ceil(64) as usize * 64 * self.vgprs.len()
    }
    fn region_offset(&self,i:usize)->usize {
        self.scalar_offset()+self.base.scalar_words.len()+self.base.regions[..i].iter().map(|r|r.words.len()).sum::<usize>()
    }
    pub fn packet_words(&self)->Result<usize,String>{
        self.validate()?;
        Ok(self.region_offset(self.base.regions.len()))
    }
    /// Row-major per-invocation VGPRs, uniform SGPRs, then immutable regions.
    /// Inactive tail lanes have initialized zero input; the existing EXEC
    /// mask still controls their execution. No data enters generated MSL.
    pub fn packet(&self,vgpr_words:&[u32],scalar_words:&[u32],regions:&[&[u32]])->Result<Vec<u32>,String>{
        let total=self.packet_words()?;
        if vgpr_words.len()!=self.base.invocations as usize*self.vgprs.len() || scalar_words.len()!=self.base.scalar_words.len() || regions.len()!=self.base.regions.len() || regions.iter().zip(&self.base.regions).any(|(data,r)|data.len()!=r.words.len()) {
            return Err("V37.5 runtime packet shape".into());
        }
        let mut result=Vec::new();result.try_reserve_exact(total).map_err(|_|"V37.5 packet allocation")?;
        result.extend_from_slice(vgpr_words);result.resize(self.scalar_offset(),0);
        result.extend_from_slice(scalar_words);
        for r in regions{result.extend_from_slice(r);}
        debug_assert_eq!(result.len(),total);Ok(result)
    }
}

/// Convert a packed four-channel vertex attribute to the exact four VGPR
/// bit patterns. Bounds and byte order are explicit; no implicit float cast
/// for integer formats. Supports the public DXGI 28/30/31/32 formats.
pub fn runtime_packed_rgba8(bytes:&[u8],index:usize,stride:usize,offset:usize,format:u32)->Result<[u32;4],String>{
    if stride==0 || offset.checked_add(4).is_none_or(|end|end>stride){return Err("V37.5 vertex attribute stride".into());}
    let at=index.checked_mul(stride).and_then(|n|n.checked_add(offset)).ok_or("V37.5 vertex offset")?;
    let end=at.checked_add(4).ok_or("V37.5 vertex extent")?;
    let rgba:[u8;4]=bytes.get(at..end).ok_or("V37.5 vertex bounds")?.try_into().unwrap();
    Ok(match format {
        28=>rgba.map(|x|(f32::from(x)/255.0).to_bits()),
        30=>rgba.map(u32::from),
        31=>rgba.map(|x|(f32::from(x as i8)/127.0).max(-1.0).to_bits()),
        32=>rgba.map(|x|i32::from(x as i8) as u32),
        _=>return Err("V37.5 unsupported packed vertex format".into()),
    })
}

pub fn compile_runtime(code:&[u8],abi:&RuntimeWaveAbi)->Result<String,String>{
    if code.is_empty() || code.len()>MAX_CODE || code.len()%4!=0{return Err("invalid native code extent".into());}
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|e|format!("native decode: {e:?}"))?;
    compile_runtime_decoded(&nodes,abi)
}
pub fn compile_runtime_decoded(nodes:&[DecodedInstruction],abi:&RuntimeWaveAbi)->Result<String,String>{
    abi.validate()?;
    compile_decoded_impl(nodes,&abi.base,Some(abi),None)
}

// The exact descriptor words are matched before accessing a region. This
// supports only explicitly verified raw buffer loads, and refuses typed,
// swizzled, index/stride or out-of-bounds semantics rather than guessing.
fn runtime_raw_load(out:&mut String,abi:&RuntimeWaveAbi,resource:u8,dst:u8,dwords:u8,offset:&str,scalar:bool)->Result<(),String>{
    if resource%4!=0 || resource>100 || abi.raw_buffers.is_empty() || !matches!(dwords,1|2|3|4|8|16) || usize::from(dst)+usize::from(dwords)>(if scalar{106}else{256}){return Err("V37.5 raw load ABI".into());}
    if !scalar{out.push_str("if(active) {\n");}
    writeln!(out,"{{ uint raw_offset={offset}; bool raw_found=false;").unwrap();
    for b in &abi.raw_buffers{
        let r=&abi.base.regions[b.region];
        let checks=(0..4u8).map(|j|Ok(format!("{}==0x{:08x}u",sread(resource+j)?,b.descriptor[usize::from(j)]))).collect::<Result<Vec<_>,String>>()?.join(" && ");
        let size=r.words.len()*4;let width=usize::from(dwords)*4;
        writeln!(out,"if({checks}) {{ raw_found=true;").unwrap();
        if size<width{out.push_str("fault=true;\n");}
        else{
            writeln!(out,"if((raw_offset&3u)!=0u || raw_offset>{}u) fault=true; else {{ uint raw_word=raw_offset/4u;",size-width).unwrap();
            for j in 0..dwords{
                let reg=dst+j;
                if scalar{writeln!(out,"if(pending[{reg}]) fault=true; s[{reg}]=region{}[raw_word+{j}u]; svalid[{reg}]=false; pending[{reg}]=true;",b.region).unwrap();}
                else{writeln!(out,"v[{reg}]=region{}[raw_word+{j}u]; vvalid[{reg}]=true;",b.region).unwrap();}
            }
            out.push_str("}\n");
        }
        out.push_str("}\n");
    }
    out.push_str("if(!raw_found) fault=true; }\n");
    if !scalar{out.push_str("}\n");}
    Ok(())
}


#[cfg(test)]
#[test]
fn phoenix_v37_5_runtime_packet_and_packed_attributes(){
    let mut base=Abi::register(65,0,3);base.scalar_words=vec![(8,0),(9,0)];
    base.regions=vec![Region{address:0x1000,words:vec![0;4]},Region{address:0x2000,words:vec![0;2]}];
    let mut a=RuntimeWaveAbi{base,vgprs:vec![0,1,2,3],raw_buffers:vec![]};
    let input=vec![123;65*4];let p=a.packet(&input,&[1,2],&[&[5,6,7,8],&[9,10]]).unwrap();
    assert_eq!(p.len(),128*4+2+6);assert!(p[65*4..128*4].iter().all(|&x|x==0));assert_eq!(&p[512..],&[1,2,5,6,7,8,9,10]);
    assert!(a.packet(&input,&[1],&[&[5,6,7,8],&[9,10]]).is_err());
    assert!(a.packet(&input,&[1,2],&[&[5,6,7],&[9,10]]).is_err());
    a.vgprs.push(0);assert!(a.validate().is_err());
    let data=[0,127,128,255];
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,30).unwrap(),[0,127,128,255]);
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,32).unwrap(),[0,127,(-128i32)as u32,(-1i32)as u32]);
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,31).unwrap()[2],(-1.0f32).to_bits());
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,28).unwrap()[3],1.0f32.to_bits());
    assert!(runtime_packed_rgba8(&data,1,4,0,28).is_err());assert!(runtime_packed_rgba8(&data,0,4,1,28).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v37_5_runtime_code_has_no_payload_literals(){
    let mut base=Abi::register(64,0,0);
    base.scalar_words=vec![(8,0xdeadbeef),(9,0)];base.regions=vec![Region{address:0x1000,words:vec![0xcafebabe;4]}];
    let a=RuntimeWaveAbi{base,vgprs:vec![0,1],raw_buffers:vec![]};
    let nodes=[DecodedInstruction{offset:0,byte_len:4,instruction:Instruction::EndProgram}];
    let msl=compile_runtime_decoded(&nodes,&a).unwrap();assert!(!msl.contains("0xdeadbeef"));assert!(!msl.contains("0xcafebabe"));assert!(msl.contains("v[1]=input[gid*2u+1u]"));assert!(msl.contains("region0=input+130u"));
}


// PHOENIX_V37_6_FRAGMENT_BINDINGS
/// Evaluate a complete, explicitly ordered 64-lane fragment wave. The caller
/// supplies already interpolated inputs. This does not invent coverage,
/// helper lanes, derivatives, discard, implicit LOD or rasterization.
/// Position output storage is reused internally as four float color words;
/// this is a separate public ABI, never a vertex position or a presented frame.
#[derive(Clone, Debug)]
pub struct FragmentWaveAbi {
    pub runtime: RuntimeWaveAbi,
    /// Unique (parameter, component) pairs, in packet-column order.
    pub interpolants: Vec<(u8,u8)>,
}
impl FragmentWaveAbi {
    pub fn validate(&self)->Result<(),String>{
        self.runtime.validate()?;
        let a=&self.runtime.base;
        if a.output!=Output::Position || a.invocations%64!=0 || a.vertex_id.is_some() || self.interpolants.len()>32 {
            return Err("V37.6 requires full explicitly ordered fragment waves and four-word color storage".into());
        }
        for (i,&(p,c)) in self.interpolants.iter().enumerate(){
            if p>=8||c>=4||self.interpolants[..i].contains(&(p,c)){return Err("V37.6 invalid/duplicate interpolant".into());}
        }
        Ok(())
    }
    // PHOENIX_V38_AUTHORED_INTEGRATION
    fn interpolant_word_count(&self) -> Result<usize, String> {
        (self.runtime.base.invocations as usize)
            .checked_mul(self.interpolants.len())
            .ok_or_else(|| "V38 interpolant word count overflow".into())
    }

    pub fn packet_words(&self) -> Result<usize, String> {
        self.validate()?;
        self.runtime.packet_words()?.checked_add(self.interpolant_word_count()?)
            .ok_or_else(|| "V38 fragment packet overflow".into())
    }

    pub fn packet(&self, vgprs: &[u32], sgprs: &[u32], regions: &[&[u32]], interpolated: &[f32]) -> Result<Vec<u32>, String> {
        let packet = self.runtime.packet(vgprs, sgprs, regions)?;
        self.packet_from_runtime(packet, interpolated)
    }

    /// Extend an already assembled runtime packet. This is a transport helper,
    /// not a rasterizer: interpolation and ordering must be supplied by caller.
    pub fn packet_from_runtime(&self, mut packet: Vec<u32>, interpolated: &[f32]) -> Result<Vec<u32>, String> {
        let total = self.packet_words()?;
        if packet.len() != self.runtime.packet_words()? {
            return Err("V38 runtime packet extent mismatch".into());
        }
        if interpolated.len() != self.interpolant_word_count()? || interpolated.iter().any(|v| !v.is_finite()) {
            return Err("V38 interpolant extent/nonfinite value".into());
        }
        let extra = total.checked_sub(packet.len()).ok_or("V38 packet extent underflow")?;
        packet.try_reserve_exact(extra).map_err(|_| "V38 fragment packet allocation")?;
        packet.extend(interpolated.iter().map(|v| v.to_bits()));
        Ok(packet)
    }
    pub fn read_colors(&self,words:&[u32])->Result<Vec<[f32;4]>,String>{
        self.validate()?;
        if words.len()!=self.runtime.base.invocations as usize*4{return Err("V37.6 color readback extent".into());}
        words.chunks_exact(4).map(|x|{
            let rgba=std::array::from_fn(|i|f32::from_bits(x[i]));
            if rgba.iter().any(|v|!v.is_finite()){Err("V37.6 fragment execution fault or nonfinite color".into())}else{Ok(rgba)}
        }).collect()
    }
}
pub fn compile_fragment_runtime(code:&[u8],abi:&FragmentWaveAbi)->Result<String,String>{
    if code.is_empty()||code.len()>MAX_CODE||code.len()%4!=0{return Err("V37.6 invalid code extent".into());}
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|e|format!("native decode: {e:?}"))?;
    compile_fragment_runtime_decoded(&nodes,abi)
}
pub fn compile_fragment_runtime_decoded(nodes:&[DecodedInstruction],abi:&FragmentWaveAbi)->Result<String,String>{
    abi.validate()?;
    if !nodes.iter().any(|d|matches!(d.instruction,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},..}|Instruction::NativeCompressedExport{target:0,done:true,valid_mask:true,..})){
        return Err("V37.6 fragment MRT0 export missing".into());
    }
    compile_decoded_impl(nodes,&abi.runtime.base,Some(&abi.runtime),Some(abi))
}

#[cfg(test)]
#[test]
fn phoenix_v37_6_fragment_codegen_and_packet(){
    let a=FragmentWaveAbi{runtime:RuntimeWaveAbi{base:Abi::position(64,0),vgprs:vec![0],raw_buffers:vec![]},interpolants:vec![(0,0),(0,1)]};
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::InterpolateMove{dst:8,parameter:2,attribute:0,component:0}),node(4,Instruction::InterpolateMove{dst:9,parameter:2,attribute:0,component:1}),node(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,9,8,9]}),node(12,Instruction::EndProgram)];
    let msl=compile_fragment_runtime_decoded(&nodes,&a).unwrap();assert!(msl.contains("input[64u+gid*2u+0u]"));assert!(msl.contains("exported=true"));
    let p=a.packet(&[0;64],&[],&[],&[0.25;128]).unwrap();assert_eq!(p.len(),192);assert_eq!(p[64],0.25f32.to_bits());
    assert!(a.packet(&[0;64],&[],&[],&[0.25;127]).is_err());
    let mut bad=a.clone();bad.interpolants.pop();assert!(compile_fragment_runtime_decoded(&nodes,&bad).is_err());
    assert!(compile_runtime_decoded(&nodes,&a.runtime).is_err());
    let mut bad=a.clone();bad.runtime.base.invocations=63;assert!(bad.validate().is_err());
    assert!(a.read_colors(&[0x7fc00000;256]).is_err());
}


#[cfg(test)]
#[test]
fn phoenix_v38_fragment_packet_transport() {
    let a = FragmentWaveAbi {
        runtime: RuntimeWaveAbi { base: Abi::position(64, 0), vgprs: vec![0], raw_buffers: vec![] },
        interpolants: vec![(0, 0), (0, 1)],
    };
    let v = [0u32; 64];
    let data: Vec<f32> = (0..64).flat_map(|i| [i as f32 / 64.0, 0.25]).collect();
    let prefix = a.runtime.packet(&v, &[], &[]).unwrap();
    let result = a.packet_from_runtime(prefix.clone(), &data).unwrap();
    assert_eq!(result, a.packet(&v, &[], &[], &data).unwrap());
    assert_eq!(&result[..prefix.len()], prefix.as_slice());
    assert_eq!(result.len(), a.packet_words().unwrap());
    for (i, value) in data.iter().enumerate() {
        assert_eq!(result[prefix.len() + i], value.to_bits());
    }
    assert!(a.packet_from_runtime(prefix[..63].to_vec(), &data).is_err());
    let mut long = prefix.clone(); long.push(0);
    assert!(a.packet_from_runtime(long, &data).is_err());
    assert!(a.packet_from_runtime(prefix.clone(), &data[..127]).is_err());
    let mut invalid = data.clone(); invalid[13] = f32::INFINITY;
    assert!(a.packet_from_runtime(prefix.clone(), &invalid).is_err());
    let mut duplicated = a.clone(); duplicated.interpolants[1] = (0, 0);
    assert!(duplicated.packet_from_runtime(prefix.clone(), &data).is_err());
    let mut no_interpolation = a.clone(); no_interpolation.interpolants.clear();
    assert_eq!(no_interpolation.packet_from_runtime(prefix.clone(), &[]).unwrap(), prefix);
    assert!(a.read_colors(&[0; 255]).is_err());
    assert!(a.read_colors(&[f32::INFINITY.to_bits(); 256]).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v55_wave_dynamic_load_and_cmpx(){
    let mut abi=Abi::register(64,0,0);
    abi.scalar_words=vec![(8,0x1000),(9,0),(2,4)];
    abi.regions=vec![Region{address:0x1000,words:vec![11,22,33,44]}];
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::NativeScalarPointerLoadReg{dst:12,base:8,offset:0,soffset:2,dwords:1}),
        d(4,Instruction::WaitScalarLoad),
        d(8,Instruction::NativeCmpxEqU32Mixed{src0:VectorSource::Scalar(12),src1:0}),
        d(12,Instruction::EndProgram),
    ];
    let msl=compile_decoded(&nodes,&abi).unwrap();
    assert!(msl.contains("ulong delta=ulong("));
    assert!(msl.contains("pass=(a==b)"));
    assert!(msl.contains("address+=delta"));
}
