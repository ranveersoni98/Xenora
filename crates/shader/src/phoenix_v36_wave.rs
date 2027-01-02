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
//! * synchronised cross-lane exchange (see Exactness audit below);
//! * immutable scalar resource regions through `s_load_dword*`.
//!
//! What this is not:
//!
//! * Fragment waves require explicit interpolants. They do not model helper lanes,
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
//!
//! ## Cross-lane exactness audit (Wave64 on 32-lane Apple GPUs)
//!
//! The kernel is launched as one 64-thread Metal threadgroup per logical
//! wave and `thread_index_in_threadgroup` is the logical lane (0..63), so no
//! cross-lane operation uses a hardware 32-lane shuffle. Every exchange
//! publishes all 64 lanes into threadgroup memory, synchronises with
//! `threadgroup_barrier`, and reads the selected lane from either half of
//! the wave. That is the synchronised two-half emulation, not a naive
//! per-half shuffle; a lane at or above 32 is therefore never truncated.
//!
//! | Operation | Path | Status |
//! | --- | --- | --- |
//! | Ballot to VCC/EXEC (vector compares, `cmpx`) | `emit_ballot`: 64-lane publish, both mask halves assembled | exact |
//! | `v_readlane_b32` (`NativeReadLane`, lane 0..63 immediate) | 64-lane scratch publish + barrier | exact; faults on an uninitialized source lane |
//! | `v_readfirstlane_b32`, VGPR source | scratch publish, lowest EXEC-active lane read (lane 0 when EXEC is empty) | exact |
//! | `v_readfirstlane_b32`, SGPR/immediate source | uniform write (SGPRs are wave-uniform here) | exact |
//! | `ds_swizzle_b32` bit/quad patterns (0x0000..0xbfff) | 64-lane scratch publish; source stays in the destination's 32-lane half per the ISA pattern algebra; inactive source reads zero, active-uninitialized faults | exact |
//! | `ds_swizzle_b32` rotate/bit-reverse patterns (0xc000..) | refused at compile time | gated: precise dropped-with-reason diagnostic |
//! | `ds_bpermute_b32` gather / `ds_permute_b32` scatter | lane-ordered serialisation over all 64 lanes; 5-bit in-half selector; inactive sender contributes zero; active sender with uninitialized data/address faults | exact |
//! | DPP16/DPP8 fetch from another lane | 64-lane threadgroup publish + barrier; fetch-inactive clear reads zero from an inactive source, set reads its VGPR; masked-out and (bound_ctrl clear) out-of-range destinations suppress the write | exact |
//! | DPP16 bound_ctrl set with an out-of-range row shift | substituted value unspecified by the ISA guide extraction (docs/shaders/rdna2-preparation.md) | gated: precise dropped-with-reason diagnostic |
//! | 64-bit DPP source (vector compare) | refused at compile time | gated: precise dropped-with-reason diagnostic |
//! | VCC-sourced select/add-carry/subtract-borrow | per-lane bit from the correct mask half; invalid VCC pair faults | exact |
//! | LDS reductions (DS atomics, ballot-derived masks) | atomics serialised in lane order by lane 0 over threads 0..63; ballot above | exact |
//! | `v_mbcnt_*`, VOP3 cndmask/carry mask forms | not lowered by this ABI | gated: unsupported-instruction diagnostic at compile time |
//!
//! Nothing in the table silently substitutes a value from the wrong half,
//! drops the far half, or invents a carry/select result: a form is either
//! lowered by the synchronised exchange above or refused at compile time
//! with a diagnostic naming the operation and the reason.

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
    binary, phoenix_v29_swizzle_lane, phoenix_v32_compare, phoenix_v32_helpers, ternary,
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

include!("phoenix_v36_wave_parts/part01_check_read_scalar.rs");

include!("phoenix_v36_wave_parts/part02_vector_dpp_lds.rs");

include!("phoenix_v36_wave_parts/part03_emit_instruction.rs");

include!("phoenix_v36_wave_parts/part04_emit_helpers_atomic.rs");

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
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|e| format!("native decode: {e:?}"))?;
    compile_decoded(&nodes, abi)
}

pub fn compile_decoded(nodes: &[DecodedInstruction], abi: &Abi) -> Result<String, String> {
    compile_decoded_impl(nodes, abi, None, None)
}
fn compile_decoded_impl(
    nodes: &[DecodedInstruction],
    abi: &Abi,
    runtime: Option<&RuntimeWaveAbi>,
    fragment: Option<(&FragmentWaveAbi, u8)>,
) -> Result<String, String> {
    abi.validate()?;
    check_nodes(nodes)?;
    if fragment.is_none()
        && abi.output != Output::Register(0)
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
    let color_mask = fragment.map_or(0, |(_, mask)| mask);
    let color_count = color_mask.count_ones();
    let parameter_declaration = match abi.output {
        Output::Position if fragment.is_some() => format!(
            "uint4 colors[{}]={{}}; uint written_colors=0u;",
            color_count
        ),
        Output::Vertex { parameters } => {
            format!(
                "uint parameter[{}]={{0u}};",
                (usize::from(parameters) * 4).max(1)
            )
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
    threadgroup uint2 first_lane[2]; uint exchange=0u;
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
    if let Some(layout) = runtime {
        for (j, &r) in layout.vgprs.iter().enumerate() {
            writeln!(
                out,
                "v[{r}]=input[gid*{}u+{j}u];vvalid[{r}]=true;",
                layout.vgprs.len()
            )
            .unwrap();
        }
        for i in 0..abi.regions.len() {
            writeln!(
                out,
                "device const uint* region{i}=input+{}u;",
                layout.region_offset(i)
            )
            .unwrap();
        }
    } else {
        writeln!(
            out,
            "v[{}]=input[gid];vvalid[{}]=true;",
            abi.input, abi.input
        )
        .unwrap();
    }
    if let Some(r) = abi.lane {
        writeln!(out, "v[{r}]=lane;vvalid[{r}]=true;").unwrap();
    }
    if let Some(r) = abi.vertex_id {
        writeln!(out, "v[{r}]=gid;vvalid[{r}]=true;").unwrap();
    }
    if let Some(layout) = runtime {
        for (i, &(r, _)) in abi.scalar_words.iter().enumerate() {
            writeln!(
                out,
                "s[{r}]=input[{}u];svalid[{r}]=true;",
                layout.scalar_offset() + i
            )
            .unwrap();
        }
    } else {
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
            writeln!(
                out,
                "if(gid<{}u && !vvalid[{r}]) fault=true;",
                abi.invocations
            )
            .unwrap();
        }
        Output::Position if fragment.is_some() => {
            let mask = color_mask;
            writeln!(out, "if(!exported || written_colors!={mask}u) fault=true;").unwrap();
            writeln!(out, "for(uint t=0u;t<{}u;t++) if(!all(isfinite(as_type<float4>(colors[t])))) fault=true;", mask.count_ones()).unwrap();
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
        Output::Position if fragment.is_some() => {
            let count = color_count;
            writeln!(out,"for(uint t=0u;t<{count}u;t++) for(uint j=0u;j<4u;j++) output[(gid*{count}u+t)*4u+j]=failed?0x7fc00000u:colors[t][j];").unwrap();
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
    if !matches!(abi.output, Output::Position | Output::Vertex { .. }) {
        return Err("wrong position output mode".into());
    }
    let stride = abi.words_per_invocation();
    if words.len() != abi.padded_invocations()? * stride {
        return Err("wrong position output shape".into());
    }
    let mut positions = Vec::with_capacity(abi.invocations as usize);
    for x in words.chunks_exact(stride).take(abi.invocations as usize) {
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
    for x in words.chunks_exact(stride).take(abi.invocations as usize) {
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
            d(
                4,
                Instruction::ScalarUnary {
                    op: ScalarUnaryOp::AndSaveExecB32,
                    dst: 0,
                    src: S(126),
                },
            ),
            d(
                8,
                Instruction::MoveB32 {
                    dst: 8,
                    src: Immediate(19),
                },
            ),
            d(
                12,
                Instruction::ScalarUnary {
                    op: ScalarUnaryOp::MovB32,
                    dst: 126,
                    src: S(0),
                },
            ),
            d(16, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&nodes, &abi).unwrap();
        assert!(msl.contains("uint saved=s[126]"));
        assert!(msl.contains("s[126]&=initial_lo"));
        assert!(msl.contains("scratch[lane]=(active && pass)?1u:0u"));
        assert!(msl.contains("phoenix_v36_wave"));
    }

    #[test]
    fn phoenix_v36_readfirstlane_reads_the_lowest_exec_active_lane() {
        let abi = Abi::register(64, 0, 0);
        let nodes = [
            d(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x11223344),
                },
            ),
            d(
                4,
                Instruction::NativeReadFirstLane {
                    dst: 0,
                    src: VectorSource::Register(8),
                },
            ),
            d(8, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&nodes, &abi).unwrap();
        // Both EXEC words participate, low first, and only an empty mask
        // picks lane zero unconditionally. The validity bit travels with v8.
        assert!(msl.contains("s[126]!=0u?ctz(s[126]):(s[127]!=0u?32u+ctz(s[127]):0u)"));
        assert!(msl.contains("if(lane==first) first_lane[exchange]=uint2(v[8],uint(vvalid[8]))"));
        let handoff = msl
            .split_once("uint first=")
            .unwrap()
            .1
            .split_once("exchange^=1u")
            .unwrap()
            .0;
        assert_eq!(handoff.matches("threadgroup_barrier").count(), 1);
        assert!(handoff.contains(
            "uint2 pair=first_lane[exchange]; if(pair.y==0u) fault=true; uint value=pair.x"
        ));
        assert!(!msl.contains("if(scratch_valid[0u]==0u) fault=true; uint value=scratch[0u]"));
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
            d(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x11223344),
                },
            ),
            d(
                4,
                Instruction::VectorAlu {
                    op: VectorAluOp::AddNcU32,
                    dst: 9,
                    src0: VectorSource::Dpp(dpp),
                    src1: 8,
                },
            ),
            d(
                8,
                Instruction::DataShareWrite {
                    addr: 8,
                    data0: 9,
                    offset: 0,
                },
            ),
            d(
                12,
                Instruction::DataShareRead {
                    dst: 10,
                    addr: 8,
                    offset: 0,
                },
            ),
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
        assert!(
            scalar_compare(ScalarCompareOp::CmpLtI32, "a", "b")
                .unwrap()
                .contains("as_type<int>")
        );
    }

    #[test]
    fn phoenix_v36_wave64_exactness_gates_and_faults() {
        let abi = Abi::register(64, 0, 0);
        let dpp16 = |control, bound_control| DppSource {
            register: 8,
            kind: DppKind::Dpp16 {
                control,
                fetch_inactive: false,
                bound_control,
                row_mask: 0xf,
                bank_mask: 0xf,
            },
        };
        let move_dpp = |source| {
            [
                d(
                    0,
                    Instruction::MoveB32 {
                        dst: 8,
                        src: VectorSource::Dpp(source),
                    },
                ),
                d(4, Instruction::EndProgram),
            ]
        };
        // Bound_ctrl set on an out-of-range-capable row shift is refused
        // with a dropped-with-reason diagnostic, never approximated as zero.
        let err = compile_decoded(&move_dpp(dpp16(Dpp16Control::RowShiftLeft(1), true)), &abi)
            .unwrap_err();
        assert!(err.contains("bound_ctrl=1"), "{err}");
        assert!(err.contains("dropped-with-reason"), "{err}");
        // The same shift with bound_ctrl clear suppresses out-of-range
        // destination writes instead.
        let msl =
            compile_decoded(&move_dpp(dpp16(Dpp16Control::RowShiftLeft(1), false)), &abi).unwrap();
        assert!(msl.contains("bool dpp_suppress_0=false"));
        assert!(msl.contains("if(active && !dpp_suppress_0)"));
        assert!(msl.contains("if(on&&dpp_valid[sel]==0u) fault=true"));
        // A never-out-of-range control (quad permute) is admitted either way.
        assert!(
            compile_decoded(
                &move_dpp(dpp16(Dpp16Control::QuadPerm([3, 2, 1, 0]), true)),
                &abi
            )
            .is_ok()
        );
        // Rotate/bit-reverse swizzle patterns are gated with the pattern and
        // offset in the diagnostic.
        let swizzle = [
            d(
                0,
                Instruction::DataShareSwizzle {
                    dst: 9,
                    data: 8,
                    pattern: 0xc123,
                },
            ),
            d(4, Instruction::EndProgram),
        ];
        let err = compile_decoded(&swizzle, &abi).unwrap_err();
        assert!(err.contains("ds_swizzle_b32"), "{err}");
        assert!(err.contains("0xc123"), "{err}");
        assert!(err.contains("dropped-with-reason"), "{err}");
        // Admitted swizzle reads through the synchronised exchange and
        // gates the source lane on its EXEC half.
        let swizzle_ok = [
            d(
                0,
                Instruction::DataShareSwizzle {
                    dst: 9,
                    data: 8,
                    pattern: 0x041f,
                },
            ),
            d(4, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&swizzle_ok, &abi).unwrap();
        assert!(msl.contains("s[126u+(sel>>5u)]"));
        assert!(msl.contains("if(on&&scratch_valid[sel]==0u) fault=true;"));
        assert!(msl.contains("v[9]=on?scratch[sel]:0u"));
        // ds_bpermute senders fault on uninitialized data/address VGPRs.
        let permute = [
            d(
                0,
                Instruction::DataSharePermute {
                    dst: 9,
                    addr: 10,
                    data0: 8,
                    offset: 0,
                    scatter: false,
                },
            ),
            d(4, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&permute, &abi).unwrap();
        assert!(msl.contains("if(active&&!vvalid[8]) fault=true;"));
        assert!(msl.contains("if(active&&!vvalid[10]) fault=true;"));
        // A VCC-sourced carry op faults on an invalid VCC pair instead of
        // silently dropping the carry.
        let carry = [
            d(
                0,
                Instruction::VectorAlu {
                    op: VectorAluOp::AddCoCiU32,
                    dst: 9,
                    src0: VectorSource::Register(8),
                    src1: 8,
                },
            ),
            d(4, Instruction::EndProgram),
        ];
        let msl = compile_decoded(&carry, &abi).unwrap();
        assert!(msl.contains("(fault=true,(a+b))"), "{msl}");
    }
}

include!("phoenix_v36_wave_parts/part05_runtime.rs");

include!("phoenix_v36_wave_parts/part06_fragment.rs");
