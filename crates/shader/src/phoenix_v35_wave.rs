// SPDX-License-Identifier: GPL-3.0-or-later
//! Decoded gfx1030 wave execution under an explicit prepass ABI. All physical
//! lanes follow the scalar PC; EXEC gates vector writes, never group barriers.
//! This is not a fragment-wave implementation or an inferred console ABI.
use std::fmt::Write as _;
pub use xenora_decoder::{
    Architecture, DecodedInstruction, ExportTarget, Instruction, ScalarAluOp, ScalarCompareOp,
    ScalarSource, ScalarUnaryOp, VectorAluOp, VectorCompareOp, VectorSource,
};

pub const ENTRY: &str = "phoenix_v35_wave";
const MAX_CODE: usize = 4096;
const MAX_STEPS: u32 = 4096;
const MAX_WORDS: usize = 4096;
const MAX_INVOCATIONS: u32 = 65536;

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
    pub fn padded_invocations(&self) -> Result<usize, String> {
        self.validate()?;
        Ok(self.invocations.div_ceil(64) as usize * 64)
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.invocations == 0
            || self.invocations > MAX_INVOCATIONS
            || self.max_steps == 0
            || self.max_steps > MAX_STEPS
        {
            return Err("invalid dispatch or fuel".into());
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

/// No arbitrary bytes become MSL. Only checked, typed decoder operations are
/// translated; all branches must land on a real instruction boundary.
fn vread(r: u8) -> String {
    format!("rdv(v,vvalid,{r}u,fault)")
}
fn sread(r: u8) -> Result<String, String> {
    if !matches!(r, 0..=107 | 124 | 126 | 127) {
        return Err(format!("unsupported SGPR {r}"));
    }
    Ok(format!("rds(s,svalid,pending,{r}u,fault)"))
}
fn vector(s: VectorSource) -> Result<String, String> {
    match s {
        VectorSource::Register(r) => Ok(vread(r)),
        VectorSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
        VectorSource::Scalar(r) => sread(r),
        _ => Err("DPP requires its own lane contract".into()),
    }
}
fn scalar(s: ScalarSource) -> Result<String, String> {
    match s {
        ScalarSource::Register(r) => sread(r),
        ScalarSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
    }
}
fn vwrite(out: &mut String, dst: u8, expr: &str) {
    writeln!(
        out,
        "if(active) {{ uint value={expr}; v[{dst}]=value; vvalid[{dst}]=true; }}"
    )
    .unwrap();
}
fn swrite(out: &mut String, dst: u8, expr: &str) -> Result<(), String> {
    if !matches!(dst, 0..=107 | 124 | 126 | 127) {
        return Err("unsupported scalar destination".into());
    }
    writeln!(
        out,
        "if(pending[{dst}]) fault=true; s[{dst}]={expr}; svalid[{dst}]=true;"
    )
    .unwrap();
    Ok(())
}

fn vector_binary(op: VectorAluOp, a: &str, b: &str) -> Result<String, String> {
    use VectorAluOp::*;
    Ok(match op {
        AddNcU32 => format!("{a}+{b}"),
        SubNcU32 => format!("{a}-{b}"),
        SubrevNcU32 => format!("{b}-{a}"),
        AndB32 => format!("{a}&{b}"),
        OrB32 => format!("{a}|{b}"),
        XorB32 => format!("{a}^{b}"),
        XnorB32 => format!("~({a}^{b})"),
        LshlrevB32 => format!("{b}<<({a}&31u)"),
        LshrrevB32 => format!("{b}>>({a}&31u)"),
        AshrrevI32 => format!("as_type<uint>(as_type<int>({b})>>({a}&31u))"),
        MinI32 => format!("as_type<uint>(min(as_type<int>({a}),as_type<int>({b})))"),
        MaxI32 => format!("as_type<uint>(max(as_type<int>({a}),as_type<int>({b})))"),
        MinU32 => format!("min({a},{b})"),
        MaxU32 => format!("max({a},{b})"),
        AddF32 => format!("as_type<uint>(as_type<float>({a})+as_type<float>({b}))"),
        SubF32 => format!("as_type<uint>(as_type<float>({a})-as_type<float>({b}))"),
        SubrevF32 => format!("as_type<uint>(as_type<float>({b})-as_type<float>({a}))"),
        MulF32 => format!("as_type<uint>(as_type<float>({a})*as_type<float>({b}))"),
        _ => return Err(format!("unsupported vector arithmetic {op:?}")),
    })
}
fn compare_vector(op: VectorCompareOp, a: &str, b: &str) -> Result<String, String> {
    use VectorCompareOp::*;
    let (signed, relation) = match op {
        CmpEqI32 | CmpEqU32 => (false, "=="),
        CmpNeI32 | CmpNeU32 => (false, "!="),
        CmpLtI32 => (true, "<"),
        CmpLeI32 => (true, "<="),
        CmpGtI32 => (true, ">"),
        CmpGeI32 => (true, ">="),
        CmpLtU32 => (false, "<"),
        CmpLeU32 => (false, "<="),
        CmpGtU32 => (false, ">"),
        CmpGeU32 => (false, ">="),
        CmpFI32 | CmpFU32 => return Ok("false".into()),
        CmpTI32 | CmpTU32 => return Ok("true".into()),
        _ => return Err(format!("unsupported comparison {op:?}")),
    };
    Ok(if signed {
        format!("as_type<int>({a}) {relation} as_type<int>({b})")
    } else {
        format!("{a} {relation} {b}")
    })
}
fn compare_scalar(op: ScalarCompareOp, a: &str, b: &str) -> Result<String, String> {
    use ScalarCompareOp::*;
    let (signed, relation) = match op {
        CmpEqI32 | CmpEqU32 => (false, "=="),
        CmpLgI32 | CmpLgU32 => (false, "!="),
        CmpLtI32 => (true, "<"),
        CmpLeI32 => (true, "<="),
        CmpGtI32 => (true, ">"),
        CmpGeI32 => (true, ">="),
        CmpLtU32 => (false, "<"),
        CmpLeU32 => (false, "<="),
        CmpGtU32 => (false, ">"),
        CmpGeU32 => (false, ">="),
        _ => return Err(format!("unsupported scalar comparison {op:?}")),
    };
    Ok(if signed {
        format!("as_type<int>({a}) {relation} as_type<int>({b})")
    } else {
        format!("{a} {relation} {b}")
    })
}
fn scalar_binary(op: ScalarAluOp, out: &mut String) -> Result<(), String> {
    use ScalarAluOp::*;
    // a/b have been captured before destination writes. All values are uniform.
    let (value, flag) = match op {
        AddU32 => ("a+b", "ulong(a)+ulong(b)>0xfffffffful"),
        SubU32 => ("a-b", "a<b"),
        AddI32 => ("a+b", "((~(a^b)&(a^(a+b)))>>31u)!=0u"),
        SubI32 => ("a-b", "(((a^b)&(a^(a-b)))>>31u)!=0u"),
        AndB32 => ("a&b", "result!=0u"),
        OrB32 => ("a|b", "result!=0u"),
        XorB32 => ("a^b", "result!=0u"),
        Andn2B32 => ("a&~b", "result!=0u"),
        Orn2B32 => ("a|~b", "result!=0u"),
        NandB32 => ("~(a&b)", "result!=0u"),
        NorB32 => ("~(a|b)", "result!=0u"),
        XnorB32 => ("~(a^b)", "result!=0u"),
        LshlB32 => ("a<<(b&31u)", "result!=0u"),
        LshrB32 => ("a>>(b&31u)", "result!=0u"),
        AshrI32 => ("as_type<uint>(as_type<int>(a)>>(b&31u))", "result!=0u"),
        CselectB32 => {
            out.push_str("if(!scc_known) fault=true; uint result=scc?a:b;\n");
            return Ok(());
        }
        _ => return Err(format!("unsupported scalar arithmetic {op:?}")),
    };
    writeln!(out, "uint result={value}; scc=({flag}); scc_known=true;").unwrap();
    Ok(())
}

/// Full group ballot. All invocations take this case together, even if EXEC=0.
fn ballot(out: &mut String, condition: &str, update_exec: bool) {
    writeln!(out,"scratch[lane]=({condition})?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint lo=0u,hi=0u; for(uint j=0u;j<32u;j++) {{ lo|=scratch[j]<<j; hi|=scratch[j+32u]<<j; }} threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
    if update_exec {
        out.push_str("s[126]=lo; s[127]=hi;\n");
    } else {
        out.push_str("s[106]=lo; s[107]=hi; svalid[106]=true; svalid[107]=true;\n");
    }
}
fn target(nodes: &[DecodedInstruction], offset: usize) -> Result<usize, String> {
    nodes
        .binary_search_by_key(&offset, |d| d.offset)
        .map_err(|_| format!("branch not on instruction boundary: {offset}"))
}
fn emit_instruction(
    out: &mut String,
    nodes: &[DecodedInstruction],
    i: usize,
    abi: &Abi,
) -> Result<(), String> {
    use Instruction::*;
    let d = nodes[i];
    let next = i + 1;
    writeln!(out, "case {i}u: {{").unwrap();
    match d.instruction {
        ScalarNop { .. } | VectorNop | InstructionPrefetch { .. } => {}
        EndProgram => {
            out.push_str("finished=true;\n");
        }
        Branch { target: t } => {
            writeln!(out, "pc={}u; break; }}", target(nodes, t)?).unwrap();
            return Ok(());
        }
        BranchExecZero { target: t } | BranchExecNonzero { target: t } => {
            let op = if matches!(d.instruction, BranchExecZero { .. }) {
                "=="
            } else {
                "!="
            };
            writeln!(
                out,
                "pc=((s[126]|s[127]){op}0u)?{}u:{next}u; break; }}",
                target(nodes, t)?
            )
            .unwrap();
            return Ok(());
        }
        BranchVccZero { target: t } | BranchVccNonzero { target: t } => {
            let op = if matches!(d.instruction, BranchVccZero { .. }) {
                "=="
            } else {
                "!="
            };
            writeln!(out,"if(!svalid[106]||!svalid[107]) fault=true; pc=((s[106]|s[107]){op}0u)?{}u:{next}u; break; }}",target(nodes,t)?).unwrap();
            return Ok(());
        }
        BranchSccZero { target: t } => {
            writeln!(
                out,
                "if(!scc_known) fault=true; pc=!scc?{}u:{next}u; break; }}",
                target(nodes, t)?
            )
            .unwrap();
            return Ok(());
        }
        MoveB32 { dst, src } => vwrite(out, dst, &vector(src)?),
        VectorAlu {
            op,
            dst,
            src0,
            src1,
        } => {
            let a = vector(src0)?;
            let b = vread(src1);
            // Read sources before writing the destination, including aliases.
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = if op == VectorAluOp::CndmaskB32 {
                out.push_str("if(!svalid[106]||!svalid[107]) fault=true;\n");
                "((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?b:a".into()
            } else {
                vector_binary(op, "a", "b")?
            };
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorCompare { op, src0, src1 } => {
            let a = vector(src0)?;
            let b = vread(src1);
            writeln!(
                out,
                "bool pass=false; if(active) {{ uint a={a};uint b={b};pass={}; }}",
                compare_vector(op, "a", "b")?
            )
            .unwrap();
            ballot(out, "active && pass", false);
        }
        NativeCmpxEqU32Mixed { src0, src1 } => {
            let a = vector(src0)?;
            let b = vread(src1);
            writeln!(
                out,
                "bool pass=false; if(active) {{ uint a={a}; uint b={b}; pass=(a==b); }}"
            )
            .unwrap();
            ballot(out, "active && pass", true);
        }
        NativeCmpxEqU32 { src } => {
            writeln!(
                out,
                "bool pass=false; if(active) pass=({}==0u);",
                vread(src)
            )
            .unwrap();
            ballot(out, "active && pass", true);
        }
        NativeCndmaskImmediate { dst, src0, src1 } => {
            out.push_str("if(active && (!svalid[106]||!svalid[107])) fault=true;\n");
            vwrite(
                out,
                dst,
                &format!("((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?{src1}u:{src0}u"),
            );
        }
        NativeReadLane {
            dst,
            src,
            lane: from,
        } => {
            if dst > 105 || from >= 64 {
                return Err("invalid readlane".into());
            }
            writeln!(out,"scratch[lane]=v[{src}]; scratch_valid[lane]=(vvalid[{src}] && (((lane<32u?initial_lo:initial_hi)>>(lane&31u))&1u)!=0u)?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(scratch_valid[{from}]==0u) fault=true; uint value=scratch[{from}]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
            swrite(out, dst, "value")?;
        }
        ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst,
            src,
        } => {
            let a = scalar(src)?;
            swrite(out, dst, &a)?;
        }
        ScalarUnary {
            op: ScalarUnaryOp::NotB32,
            dst,
            src,
        } => {
            if dst > 105 {
                return Err("invalid scalar NOT destination".into());
            }
            let a = scalar(src)?;
            swrite(out, dst, &format!("~({a})"))?;
            writeln!(out, "scc=s[{dst}]!=0u;scc_known=true;").unwrap();
        }
        ScalarAlu {
            op,
            dst,
            src0,
            src1,
        } => {
            if dst > 105 {
                return Err("scalar ALU destination outside ordinary SGPRs".into());
            }
            writeln!(out, "uint a={}; uint b={};", scalar(src0)?, scalar(src1)?).unwrap();
            scalar_binary(op, out)?;
            swrite(out, dst, "result")?;
        }
        ScalarCompare { op, src0, src1 } => {
            writeln!(
                out,
                "uint a={}; uint b={}; scc={};scc_known=true;",
                scalar(src0)?,
                scalar(src1)?,
                compare_scalar(op, "a", "b")?
            )
            .unwrap();
        }
        ScalarPointerLoad {
            dst,
            base,
            offset,
            dwords,
        } => {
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
            writeln!(out,"uint ptr_hi={}; uint ptr_lo={}; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-{}ul) fault=true; else {{ address+={}ul;",sread(base+1)?,sread(base)?,offset,offset).unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(out,"if((address&3ul)!=0ul || address>0xfffffffffffffffful-{}ul) fault=true; else {{ bool found=false;",bytes).unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(out,"if(address>={}ul && address+{}ul<={}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",r.address,bytes,end,r.address).unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(out,"if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;").unwrap();
                }
                out.push_str("}\n");
            }
            out.push_str("if(!found) fault=true; }}\n");
        }
        NativeScalarPointerLoadReg {
            dst,
            base,
            offset,
            soffset,
            dwords,
        } => {
            if base % 2 != 0
                || base > 104
                || usize::from(dst) + usize::from(dwords) > 106
                || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                || offset % 4 != 0
            {
                return Err("invalid scalar load".into());
            }
            if soffset > 105 {
                return Err("V55 invalid SMEM offset register".into());
            }
            if abi.regions.is_empty() {
                return Err("scalar pointer has no immutable resource regions".into());
            }
            writeln!(out,"uint ptr_hi={}; uint ptr_lo={}; ulong delta=ulong({})+{}ul; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-delta) fault=true; else {{ address+=delta;",sread(base+1)?,sread(base)?,sread(soffset)?,offset).unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(out,"if((address&3ul)!=0ul || address>0xfffffffffffffffful-{}ul) fault=true; else {{ bool found=false;",bytes).unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(out,"if(address>={}ul && address+{}ul<={}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",r.address,bytes,end,r.address).unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(out,"if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;").unwrap();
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
        // This ABI has no asynchronous vector stores or loads.
        WaitLoad | WaitStore => {}
        Export {
            target: ExportTarget::Position0,
            sources,
        } if abi.output == Output::Position => {
            out.push_str("if(active) { if(exported) fault=true;\n");
            for (k, r) in sources.into_iter().enumerate() {
                writeln!(out, "position[{k}]={};", vread(r)).unwrap();
            }
            out.push_str("exported=true; }\n");
        }
        _ => {
            return Err(format!(
                "unsupported decoded instruction at {:#x}: {:?}",
                d.offset, d.instruction
            ));
        }
    }
    writeln!(out, "pc={next}u; break; }}").unwrap();
    Ok(())
}

const HEADER: &str = r#"#include <metal_stdlib>
using namespace metal;
inline uint rdv(thread uint* v,thread bool* valid,uint r,thread bool& fault) {
    if(!valid[r]) {fault=true;return 0u;} return v[r];
}
inline uint rds(thread uint* s,thread bool* valid,thread bool* pending,uint r,thread bool& fault) {
    if(!valid[r]||pending[r]) {fault=true;return 0u;} return s[r];
}
"#;

pub fn compile(code: &[u8], abi: &Abi) -> Result<String, String> {
    if code.is_empty() || code.len() > MAX_CODE || code.len() % 4 != 0 {
        return Err("invalid native code extent".into());
    }
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|e| format!("native decode: {e:?}"))?;
    compile_decoded(&nodes, abi)
}

pub fn compile_decoded(nodes: &[DecodedInstruction], abi: &Abi) -> Result<String, String> {
    abi.validate()?;
    if nodes.is_empty() || nodes.len() > 1024 || nodes[0].offset != 0 {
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
        if let Some(t) = node.branch_target() {
            target(nodes, t)?;
        }
    }
    if abi.output == Output::Position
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
    let mut out = String::from(HEADER);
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
    out.push_str(
        r#"kernel void phoenix_v35_wave(device const uint* input [[buffer(0)]],
    device uint* output [[buffer(1)]], uint gid [[thread_position_in_grid]],
    uint lane [[thread_index_in_threadgroup]], uint width [[threads_per_threadgroup]]) {
    #pragma clang fp contract(off)
    #pragma clang fp reassociate(off)
    if(width!=64u) return;
    threadgroup uint scratch[64]; threadgroup uint scratch_valid[64];
    uint v[256]={0u}; bool vvalid[256]={false};
    uint s[128]={0u}; bool svalid[128]={false}; bool pending[128]={false};
    uint4 position=uint4(0u); bool exported=false;
    bool fault=false,finished=false,scc=false,scc_known=false;
    uint pc=0u;
"#,
    );
    writeln!(out,"uint base=gid-lane; uint initial_lo=0u,initial_hi=0u; for(uint j=0u;j<32u;j++) {{ if(base+j<{}u) initial_lo|=1u<<j; if(base+j+32u<{}u) initial_hi|=1u<<j; }}",abi.invocations,abi.invocations).unwrap();
    out.push_str("s[126]=initial_lo;s[127]=initial_hi;svalid[126]=true;svalid[127]=true;\n");
    writeln!(
        out,
        "v[{}]=input[gid];vvalid[{}]=true;",
        abi.input, abi.input
    )
    .unwrap();
    if let Some(r) = abi.lane {
        writeln!(out, "v[{r}]=lane;vvalid[{r}]=true;").unwrap();
    }
    if let Some(r) = abi.vertex_id {
        writeln!(out, "v[{r}]=gid;vvalid[{r}]=true;").unwrap();
    }
    for &(r, x) in &abi.scalar_words {
        writeln!(out, "s[{r}]=0x{x:08x}u;svalid[{r}]=true;").unwrap();
    }
    writeln!(
        out,
        "for(uint fuel=0u;fuel<{}u&&!finished;fuel++) {{",
        abi.max_steps
    )
    .unwrap();
    out.push_str("if((s[126]&~initial_lo)!=0u || (s[127]&~initial_hi)!=0u) fault=true; s[126]&=initial_lo;s[127]&=initial_hi; bool active=((s[126u+(lane>>5u)]>>(lane&31u))&1u)!=0u; switch(pc) {\n");
    for i in 0..nodes.len() {
        emit_instruction(&mut out, nodes, i, abi)?;
    }
    out.push_str("default: fault=true;finished=true;break; } }\nif(!finished) fault=true; for(uint j=0u;j<106u;j++) if(pending[j]) fault=true;\n");
    match abi.output {
        Output::Register(r) => {
            writeln!(
                out,
                "if(gid<{}u && !vvalid[{r}]) fault=true;",
                abi.invocations
            )
            .unwrap();
        }
        Output::Position => {
            writeln!(out,"if(gid<{}u && (!exported || !all(isfinite(as_type<float4>(position))))) fault=true;",abi.invocations).unwrap();
        }
    }
    out.push_str("scratch[lane]=fault?1u:0u;threadgroup_barrier(mem_flags::mem_threadgroup); bool failed=false;for(uint j=0u;j<64u;j++) failed|=scratch[j]!=0u;\n");
    match abi.output {
        Output::Register(r) => {
            writeln!(out,"output[gid*4u]=v[{r}]; output[gid*4u+1u]=failed?1u:0u; output[gid*4u+2u]=s[126];output[gid*4u+3u]=s[127];").unwrap();
        }
        Output::Position => {
            out.push_str(
                "for(uint j=0u;j<4u;j++) output[gid*4u+j]=failed?0x7fc00000u:position[j];\n",
            );
        }
    }
    out.push_str("}\n");
    Ok(out)
}

/// The host must inspect completion status before consuming output. No output
/// is published if any invocation in a wave fails or a resource is undefined.
pub fn read_register_output(words: &[u32], abi: &Abi) -> Result<Vec<u32>, String> {
    if !matches!(abi.output, Output::Register(_)) || words.len() != abi.padded_invocations()? * 4 {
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
    if abi.output != Output::Position || words.len() != abi.padded_invocations()? * 4 {
        return Err("wrong position output shape".into());
    }
    let mut positions = Vec::with_capacity(abi.invocations as usize);
    for x in words.chunks_exact(4).take(abi.invocations as usize) {
        let p = std::array::from_fn(|i| f32::from_bits(x[i]));
        if !p.iter().all(|x| x.is_finite()) {
            return Err("invalid vertex export or execution fault".into());
        }
        positions.push(p);
    }
    Ok(positions)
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
    fn phoenix_v35_cfg_and_exec() {
        let mut abi = Abi::register(128, 8, 8);
        abi.lane = Some(4);
        let nodes = [
            d(0, Instruction::NativeCmpxEqU32 { src: 4 }),
            d(4, Instruction::BranchExecZero { target: 12 }),
            d(
                8,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(19),
                },
            ),
            d(12, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&nodes, &abi).unwrap();
        assert!(msl.contains("s[126]=lo; s[127]=hi"));
        assert!(msl.contains("pc=((s[126]|s[127])==0u)?3u:2u"));
        assert!(msl.contains("if(active)"));
        let mut bad = nodes;
        bad[1].instruction = Instruction::Branch { target: 6 };
        assert!(compile_decoded(&bad, &abi).is_err());
    }
    #[test]
    fn phoenix_v35_input_output_validation() {
        let mut abi = Abi::register(65, 0, 0);
        assert_eq!(abi.padded_invocations().unwrap(), 128);
        assert!(read_register_output(&[0; 256], &abi).is_err());
        let mut result = vec![0; 512];
        result[1] = 1;
        assert!(read_register_output(&result, &abi).is_err());
        result[1] = 0;
        assert_eq!(read_register_output(&result, &abi).unwrap().len(), 65);
        abi.lane = Some(0);
        assert!(abi.validate().is_err());
        abi.lane = None;
        abi.regions = vec![
            Region {
                address: 16,
                words: vec![0; 4],
            },
            Region {
                address: 20,
                words: vec![0; 4],
            },
        ];
        assert!(abi.validate().is_err());
    }
    #[test]
    fn phoenix_v35_raw_decoder_and_export() {
        let mut abi = Abi::register(64, 0, 0);
        abi.output = Output::Position;
        let code: Vec<u8> = [
            0x7e020300u32,
            0x7e040300,
            0x7e060300,
            0xf80008cf,
            0x03020100,
            0xbf810000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        assert!(compile(&code, &abi).unwrap().contains("exported=true"));
        assert!(compile(&code[..12], &abi).is_err());
        let mut output = vec![0; 256];
        assert_eq!(read_positions(&output, &abi).unwrap().len(), 64);
        output[0] = 0x7fc00000;
        assert!(read_positions(&output, &abi).is_err());
    }
}
