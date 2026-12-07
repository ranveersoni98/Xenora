// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V36: bounded native Metal graphics compiler for the observed
//! Wave64 startup pipeline.
//!
//! The module is deliberately narrow. It translates the instruction families
//! exercised by the first captured guest vertex/pixel pair:
//!
//! * descriptor provenance from initial user SGPRs: the vertex shader copies a
//!   64-bit descriptor into a four-SGPR quad and then reads that resource
//!   through `s_buffer_load_dword` and `buffer_load_dwordx3/x4 ... offen`;
//! * uniform scalar arithmetic, compares and SCC branches;
//! * affine dynamic buffer addresses of the form `base + stride * vertex_id`;
//! * POS0 and PARAM0-7 exports;
//! * fragment interpolation of those parameters, `v_cvt_pkrtz_f16_f32` and a
//!   compressed two-source color export.
//!
//! Everything is emitted as Metal vertex/fragment functions, so the existing
//! `Rdna2Draw` production path can execute the result. The existing V36
//! Wave64 compute backend in [`crate::phoenix_v36_wave`] is untouched.
//!
//! What this is not:
//!
//! * It does not model VCC/EXEC, LDS, DPP, derivatives, discard or texture
//!   sampling. Those forms are rejected with a precise diagnostic.
//! * It does not decode the two non-address words of a buffer descriptor. Only
//!   the base address provenance is used: word 0 is the low address word and
//!   the low 16 bits of word 1 are the high address word, matching the
//!   publicly documented GFX10 buffer-descriptor layout. The other bits and
//!   words stay opaque guest data.
//! * It does not claim an Xbox ABI. The host binds the root resource the
//!   descriptor addresses and supplies the real extent; the emitted bounds
//!   checks use that extent. Nothing is truncated to a fixed window.
//!
//! Every emitted statement is derived from a checked decoder operation. No
//! arbitrary bytes become MSL and every branch target must name a real
//! instruction boundary.

use std::fmt::Write as _;

use xenora_decoder::{
    Architecture, DecodedInstruction, ExportTarget, Instruction, ScalarAluOp, ScalarCompareOp,
    ScalarSource, ScalarUnaryOp, VectorAluOp, VectorBinaryVop3Op, VectorSource,
};

use crate::phoenix_v36_wave::{
    scalar_alu_value, scalar_compare, scalar_unary_value,
};

/// Entry point of the translated vertex stage. Shared with the explicit-ABI
/// graphics compiler so the existing Metal pipeline preparation is reused.
pub const VERTEX_ENTRY: &str = crate::VERTEX_ENTRY_POINT;
/// Entry point of the translated pixel stage.
pub const PIXEL_ENTRY: &str = crate::PIXEL_ENTRY_POINT;

/// Maximum accepted program size, matching the other bounded compilers.
const MAX_CODE: usize = 8192;
/// Maximum scalar program steps while interpreting the uniform program on the
/// host for extent validation.
const MAX_STEPS: u32 = 4096;
/// Maximum number of parameters either stage may declare.
const MAX_PARAMETERS: u8 = 8;

/// How the host declares the pixel stage interpolation.
///
/// The captured pixel shader uses `v_interp_mov_f32` with selector 2 for a
/// PARAM0 varying. The mapping from that selector to Metal's
/// `center_perspective` interpolation is a host policy (evidence class U), not
/// a decoded hardware field, and is therefore stated explicitly by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interpolation {
    CenterPerspective,
}

/// Explicit host binding for the compiled pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Abi {
    /// Metal buffer index the root resource stream is bound to. The stream
    /// starts with two header words (resource byte extent and base vertex),
    /// followed by the resource bytes.
    pub root_slot: u8,
    pub interpolation: Interpolation,
}

impl Abi {
    pub const fn new(root_slot: u8) -> Self {
        Self {
            root_slot,
            interpolation: Interpolation::CenterPerspective,
        }
    }
}

/// Where the four-descriptor-word quad came from.
///
/// `low` and `high` are the initial user SGPRs that carry the 64-bit base
/// address. They are recorded only; their values are supplied by the guest at
/// draw time and are never invented by the compiler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    /// First SGPR of the four-word descriptor quad.
    pub sgpr: u8,
    /// Initial SGPR index of the low address word.
    pub low: u8,
    /// Initial SGPR index of the high address word (only bits 0-15 carry the
    /// address; higher bits are opaque descriptor flags).
    pub high: u8,
    /// Static `s_buffer_load_dword` byte offsets read through the descriptor.
    pub smem: Vec<u32>,
    /// Whether a dynamic `buffer_load_dwordx3/x4` uses the descriptor.
    pub dynamic: bool,
}

/// One affine dynamic buffer load: `base + stride * vertex_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicLoad {
    /// Program byte offset of the load, used to snapshot scalar state.
    pub offset: usize,
    /// SGPR holding the constant byte base at that point of the program.
    pub base_sgpr: u8,
    /// SGPR holding the per-vertex stride in bytes.
    pub stride_sgpr: u8,
    /// Accessed width in bytes.
    pub width: u32,
}

/// Per-stage analysis result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stage {
    pub descriptor: Option<Descriptor>,
    pub dynamic: Vec<DynamicLoad>,
    /// VGPR that receives the initial vertex index and is never written first.
    pub vertex_register: Option<u8>,
    /// Number of contiguous exported/interpolated PARAM slots.
    pub parameters: u8,
}

/// A compiled vertex/fragment pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compiled {
    pub msl: String,
    pub vertex: Stage,
    pub pixel: Stage,
}

/// Scalar provenance: either a literal or `initial_sgpr | mask` (or an
/// unmodified initial SGPR when `base` is recorded with a zero mask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prov {
    Const(u32),
    Scalar { base: u8, mask: u32 },
    Unknown,
}

impl Prov {
    fn or(self, mask: u32) -> Self {
        match self {
            Self::Const(value) => Self::Const(value | mask),
            Self::Scalar { base, mask: old } => Self::Scalar {
                base,
                mask: old | mask,
            },
            Self::Unknown => Self::Unknown,
        }
    }

}

fn scalar_source(source: ScalarSource) -> String {
    match source {
        ScalarSource::Register(register) => format!("s[{register}]"),
        ScalarSource::Immediate(value) => format!("0x{value:08x}u"),
    }
}

fn vector_source(source: VectorSource) -> Result<String, String> {
    match source {
        VectorSource::Register(register) => Ok(format!("v[{register}]")),
        VectorSource::Scalar(register) => Ok(format!("s[{register}]")),
        VectorSource::Immediate(value) => Ok(format!("0x{value:08x}u")),
        VectorSource::Dpp(_) => Err("graphics does not admit DPP sources".into()),
    }
}

fn decode(code: &[u8]) -> Result<Vec<DecodedInstruction>, String> {
    let mut code = code;
    if code.is_empty() || code.len() > MAX_CODE || !code.len().is_multiple_of(4) {
        return Err("invalid native code extent".into());
    }
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()) {
        code = &code[..code.len() - 4];
    }
    if code.is_empty() {
        return Err("padding-only program".into());
    }
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|error| format!("native decode: {error:?}"))?;
    if nodes.is_empty()
        || nodes.len() > 4096
        || nodes[0].offset != 0
        || !matches!(
            nodes.last().map(|d| d.instruction),
            Some(Instruction::EndProgram)
        )
    {
        return Err("program must be a contiguous instruction list ending in s_endpgm".into());
    }
    for pair in nodes.windows(2) {
        if pair[0].byte_len == 0
            || pair[0].offset.checked_add(usize::from(pair[0].byte_len)) != Some(pair[1].offset)
        {
            return Err("noncontiguous instruction list".into());
        }
    }
    Ok(nodes)
}

fn index_of(nodes: &[DecodedInstruction], offset: usize) -> Result<usize, String> {
    nodes
        .iter()
        .position(|d| d.offset == offset)
        .ok_or_else(|| format!("branch target {offset:#x} is not an instruction boundary"))
}

fn use_vgpr(written: &[bool; 256], source: VectorSource) -> Result<(), String> {
    if let VectorSource::Register(register) = source
        && !written[usize::from(register)]
    {
        return Err("instruction reads an uninitialized VGPR".into());
    }
    Ok(())
}

struct VertexAnalysis {
    stage: Stage,
}

fn analyse_vertex(nodes: &[DecodedInstruction], root_hint: Option<u8>) -> Result<VertexAnalysis, String> {
    let mut prov = [Prov::Unknown; 256];
    let mut written_sgpr = [false; 256];
    let mut affine = [Affine::Other; 256];
    let mut written_vgpr = [false; 256];
    let mut vertex_register: Option<u8> = None;
    let mut quad: Option<u8> = None;
    let mut smem = Vec::new();
    let mut dynamic = Vec::new();
    let mut parameters = 0u16;
    let mut saw_position = false;

    // A user SGPR that has not been written is read as itself.
    let read = |prov: &[Prov; 256], written: &[bool; 256], register: u8| -> Prov {
        if written[usize::from(register)] {
            prov[usize::from(register)]
        } else {
            Prov::Scalar {
                base: register,
                mask: 0,
            }
        }
    };
    let read_value = |prov: &[Prov; 256], written: &[bool; 256], source: ScalarSource| -> Prov {
        match source {
            ScalarSource::Immediate(value) => Prov::Const(value),
            ScalarSource::Register(register) => read(prov, written, register),
        }
    };
    let note_read = |written_vgpr: &[bool; 256],
                     vertex_register: &mut Option<u8>,
                     register: u8|
     -> Result<(), String> {
        if written_vgpr[usize::from(register)] {
            return Ok(());
        }
        match *vertex_register {
            None => {
                *vertex_register = Some(register);
                Ok(())
            }
            Some(existing) if existing == register => Ok(()),
            Some(_) => Err("graphics reads more than one uninitialized VGPR".into()),
        }
    };

    for d in nodes {
        match d.instruction {
            Instruction::VectorNop
            | Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. }
            | Instruction::WaitScalarLoad
            | Instruction::WaitLoad
            | Instruction::EndProgram => {}
            Instruction::ScalarUnary {
                op,
                dst,
                src,
            } => {
                let source = read_value(&prov, &written_sgpr, src);
                let (value, _) = scalar_unary_value(op, &scalar_source(src));
                let _ = value;
                prov[usize::from(dst)] = match op {
                    ScalarUnaryOp::MovB32 => source,
                    _ => Prov::Unknown,
                };
                written_sgpr[usize::from(dst)] = true;
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let a = read_value(&prov, &written_sgpr, src0);
                let b = read_value(&prov, &written_sgpr, src1);
                prov[usize::from(dst)] = match (op, a, b) {
                    (ScalarAluOp::OrB32, a, Prov::Const(mask)) => a.or(mask),
                    (ScalarAluOp::OrB32, Prov::Const(value), b) => b.or(value),
                    (ScalarAluOp::AndB32, a, b) => match (a, b) {
                        (Prov::Const(x), Prov::Const(y)) => Prov::Const(x & y),
                        _ => Prov::Unknown,
                    },
                    (ScalarAluOp::LshrB32, Prov::Const(x), Prov::Const(y)) => {
                        Prov::Const(x >> (y & 31))
                    }
                    (ScalarAluOp::LshlB32, Prov::Const(x), Prov::Const(y)) => {
                        Prov::Const(x << (y & 31))
                    }
                    (ScalarAluOp::AddU32, Prov::Const(x), Prov::Const(y)) => {
                        Prov::Const(x.wrapping_add(y))
                    }
                    (ScalarAluOp::SubU32, Prov::Const(x), Prov::Const(y)) => {
                        Prov::Const(x.wrapping_sub(y))
                    }
                    _ => Prov::Unknown,
                };
                written_sgpr[usize::from(dst)] = true;
            }
            Instruction::ScalarCompare { src0, src1, .. } => {
                let _ = read_value(&prov, &written_sgpr, src0);
                let _ = read_value(&prov, &written_sgpr, src1);
            }
            Instruction::ScalarPointerLoad { .. } => {
                return Err("graphics does not admit raw scalar pointer loads".into());
            }
            Instruction::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } => {
                if soffset.is_some() {
                    return Err("scalar buffer load with a dynamic soffset is not admitted".into());
                }
                if dwords != 1 {
                    return Err("only a single-dword scalar buffer load is admitted".into());
                }
                if offset % 4 != 0 {
                    return Err("scalar buffer load offset is not dword aligned".into());
                }
                record_quad(&mut quad, resource)?;
                if !smem.contains(&offset) {
                    smem.push(offset);
                }
                prov[usize::from(dst)] = Prov::Unknown;
                written_sgpr[usize::from(dst)] = true;
            }
            Instruction::MoveB32 { dst, src } => {
                if let VectorSource::Register(register) = src {
                    note_read(&written_vgpr, &mut vertex_register, register)?;
                }
                affine[usize::from(dst)] = Affine::Other;
                written_vgpr[usize::from(dst)] = true;
            }
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                if let VectorSource::Register(register) = src1 {
                    note_read(&written_vgpr, &mut vertex_register, register)?;
                }
                if let VectorSource::Register(register) = src0 {
                    note_read(&written_vgpr, &mut vertex_register, register)?;
                }
                affine[usize::from(dst)] = match (op, src0, src1, vertex_register) {
                    (
                        VectorBinaryVop3Op::MulLoU32,
                        VectorSource::Scalar(stride),
                        VectorSource::Register(register),
                        Some(vertex),
                    ) if register == vertex => Affine::Vertex { base: 0, stride },
                    (VectorBinaryVop3Op::MulLoU32, VectorSource::Register(register), VectorSource::Scalar(stride), Some(vertex))
                        if register == vertex =>
                    {
                        Affine::Vertex { base: 0, stride }
                    }
                    _ => Affine::Other,
                };
                written_vgpr[usize::from(dst)] = true;
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                use_vgpr(&written_vgpr, src0)?;
                if !written_vgpr[usize::from(src1)] {
                    return Err("vector ALU reads an uninitialized VGPR".into());
                }
                affine[usize::from(dst)] = match (op, src0, affine[usize::from(src1)]) {
                    (
                        VectorAluOp::AddNcU32,
                        VectorSource::Scalar(base),
                        Affine::Vertex { base: 0, stride },
                    ) => Affine::Vertex { base, stride },
                    _ => Affine::Other,
                };
                if !matches!(op, VectorAluOp::AddNcU32) {
                    return Err("vertex vector ALU operation is not admitted".into());
                }
                written_vgpr[usize::from(dst)] = true;
            }
            Instruction::NativeBufferLoad3 {
                dst,
                address,
                resource,
            } => {
                record_load(&mut dynamic, &affine, &written_vgpr, d.offset, address, 12)?;
                record_quad(&mut quad, resource)?;
                for register in dst..dst.saturating_add(3) {
                    affine[usize::from(register)] = Affine::Other;
                    written_vgpr[usize::from(register)] = true;
                }
            }
            Instruction::NativeBufferLoad4Offset {
                dst,
                address,
                resource,
            } => {
                record_load(&mut dynamic, &affine, &written_vgpr, d.offset, address, 16)?;
                record_quad(&mut quad, resource)?;
                for register in dst..dst.saturating_add(4) {
                    affine[usize::from(register)] = Affine::Other;
                    written_vgpr[usize::from(register)] = true;
                }
            }
            Instruction::Export { target, sources } => {
                for register in sources {
                    if !written_vgpr[usize::from(register)] {
                        return Err("export reads an uninitialized VGPR".into());
                    }
                }
                match target {
                    ExportTarget::Position0 => saw_position = true,
                    ExportTarget::Parameter(slot) if slot < MAX_PARAMETERS => {
                        parameters |= 1u16 << slot;
                    }
                    _ => return Err("graphics export target is not admitted".into()),
                }
            }
            Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } => {
                index_of(nodes, target)?;
            }
            Instruction::Branch { target } => {
                if target <= d.offset {
                    return Err("backward branches are not admitted".into());
                }
                index_of(nodes, target)?;
            }
            _ => {
                return Err(format!(
                    "vertex instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
    }
    if !saw_position {
        return Err("vertex stage has no POS0 export".into());
    }
    if parameters != 0 && parameters & (parameters + 1) != 0 {
        return Err("vertex parameter exports must be contiguous from PARAM0".into());
    }
    let descriptor = quad
        .map(|base| {
            let word = |index: u8| -> Prov {
                if written_sgpr[usize::from(index)] {
                    prov[usize::from(index)]
                } else {
                    Prov::Unknown
                }
            };
            let low = word(base);
            let high = word(base.wrapping_add(1));
            let opaque_low = word(base.wrapping_add(2));
            let opaque_high = word(base.wrapping_add(3));
            match (low, high) {
                (
                    Prov::Scalar {
                        base: low_sgpr,
                        mask: 0,
                    },
                    Prov::Scalar {
                        base: high_sgpr,
                        mask,
                    },
                ) if high_sgpr == low_sgpr.wrapping_add(1) && mask & 0xffff == 0 => {
                    if !matches!(opaque_low, Prov::Const(_)) || !matches!(opaque_high, Prov::Const(_))
                    {
                        return Err::<Descriptor, String>(
                            "descriptor non-address words are not constant in this program".into(),
                        );
                    }
                    Ok(Descriptor {
                        sgpr: base,
                        low: low_sgpr,
                        high: high_sgpr,
                        smem: smem.clone(),
                        dynamic: !dynamic.is_empty(),
                    })
                }
                _ => Err(
                    "descriptor base address is not formed from an initial user SGPR pair".into(),
                ),
            }
        })
        .transpose()?;
    if descriptor.is_none() && !dynamic.is_empty() {
        return Err("dynamic buffer load has no recorded descriptor".into());
    }
    if let (Some(descriptor), Some(root)) = (&descriptor, root_hint) {
        if descriptor.sgpr != root {
            return Err("descriptor quad disagrees with the pipeline root binding".into());
        }
    }
    Ok(VertexAnalysis {
        stage: Stage {
            descriptor,
            dynamic,
            vertex_register,
            parameters: parameters.count_ones() as u8,
        },
    })
}

fn record_quad(quad: &mut Option<u8>, resource: u8) -> Result<(), String> {
    if u16::from(resource) + 4 > 124 {
        return Err("descriptor quad exceeds the SGPR bank".into());
    }
    match quad {
        Some(existing) if *existing != resource => {
            Err("graphics program uses more than one descriptor quad".into())
        }
        Some(_) => Ok(()),
        None => {
            *quad = Some(resource);
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Affine {
    Vertex { base: u8, stride: u8 },
    Other,
}

fn record_load(
    dynamic: &mut Vec<DynamicLoad>,
    affine: &[Affine; 256],
    written: &[bool; 256],
    offset: usize,
    address: u8,
    width: u32,
) -> Result<(), String> {
    if !written[usize::from(address)] {
        return Err("buffer load address VGPR is uninitialized".into());
    }
    let Affine::Vertex { base, stride } = affine[usize::from(address)] else {
        return Err("dynamic buffer load address is not base + stride * vertex_id".into());
    };
    dynamic.push(DynamicLoad {
        offset,
        base_sgpr: base,
        stride_sgpr: stride,
        width,
    });
    Ok(())
}

fn analyse_pixel(nodes: &[DecodedInstruction]) -> Result<Stage, String> {
    let mut parameters = 0u16;
    let mut exported = None;
    let mut components = [false; 4];
    for d in nodes {
        match d.instruction {
            Instruction::VectorNop
            | Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. } => {}
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 124,
                ..
            } => {}
            Instruction::InterpolateMove {
                parameter,
                attribute,
                component,
                ..
            } => {
                if parameter != 2 {
                    return Err("pixel interpolation selector is not the declared policy".into());
                }
                if attribute >= MAX_PARAMETERS || component > 3 {
                    return Err("pixel interpolation attribute or component is out of range".into());
                }
                parameters |= 1u16 << attribute;
                components[usize::from(component)] = true;
            }
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                ..
            } => {}
            Instruction::NativeCompressedExport {
                target: 0,
                sources,
                done: true,
                valid_mask: true,
            } => {
                if sources[0] > 250 || sources[1] > 250 {
                    return Err("compressed export source exceeds the VGPR bank".into());
                }
                if exported.is_some() {
                    return Err("pixel stage exports more than one color target".into());
                }
                exported = Some(parameters);
            }
            Instruction::EndProgram => {
                if exported.is_none() {
                    return Err("pixel stage has no compressed MRT0 export".into());
                }
            }
            _ => {
                return Err(format!(
                    "pixel instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
    }
    let Some(attributes) = exported else {
        return Err("pixel stage has no compressed MRT0 export".into());
    };
    if attributes == 0 || !components.iter().any(|written| *written) {
        return Err("pixel stage does not interpolate a parameter component".into());
    }
    Ok(Stage {
        descriptor: None,
        dynamic: Vec::new(),
        vertex_register: None,
        parameters: attributes.count_ones() as u8,
    })
}

fn header(abi: &Abi, parameters: u8) -> String {
    let mut out = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    out.push_str(crate::PKRTZ_HELPERS);
    let mut fields = String::new();
    for slot in 0..parameters {
        let _ = writeln!(fields, "    float4 param{slot} [[center_perspective]];");
    }
    let _ = writeln!(
        out,
        "struct PhoenixV36Varying {{\n    float4 position [[position]];\n{fields}}};"
    );
    out.push_str("struct PhoenixV36Color { half4 color [[color(0)]]; };\n\n");
    out.push_str(
        r#"// Read one dword of the root resource. The stream starts with a header:
// [0] = resource byte extent, [1] = base vertex, [2...] = resource words.
static inline uint phoenix_v36_root_word(device const uint* root, uint offset, thread bool& fault) {
    uint extent = root[0];
    if ((offset & 3u) != 0u || offset > extent || extent - offset < 4u) { fault = true; return 0u; }
    return root[2u + (offset >> 2u)];
}

static inline uint4 phoenix_v36_root_dwords(device const uint* root, uint offset, uint count, thread bool& fault) {
    uint extent = root[0];
    if ((offset & 3u) != 0u || count == 0u || count > 4u || offset > extent || extent - offset < count * 4u) {
        fault = true; return uint4(0u);
    }
    uint first = 2u + (offset >> 2u);
    uint4 result = uint4(0u);
    result.x = root[first];
    if (count > 1u) { result.y = root[first + 1u]; }
    if (count > 2u) { result.z = root[first + 2u]; }
    if (count > 3u) { result.w = root[first + 3u]; }
    return result;
}

"#,
    );
    let _ = abi;
    out
}

fn next_offset(nodes: &[DecodedInstruction], index: usize) -> u32 {
    nodes
        .get(index + 1)
        .map(|d| d.offset as u32)
        .unwrap_or(u32::MAX)
}

fn emit_scalar(body: &mut String, instruction: Instruction) -> Result<(), String> {
    match instruction {
        Instruction::ScalarUnary { op, dst, src } => {
            let (value, set) = scalar_unary_value(op, &scalar_source(src));
            let _ = writeln!(body, "s[{dst}]={value};");
            if let Some(set) = set {
                let _ = writeln!(body, "scc={set};");
            }
        }
        Instruction::ScalarAlu {
            op,
            dst,
            src0,
            src1,
        } => {
            let (value, set) = scalar_alu_value(
                op,
                &scalar_source(src0),
                &scalar_source(src1),
            );
            let _ = writeln!(body, "s[{dst}]={value};");
            if let Some(set) = set {
                let _ = writeln!(body, "scc={set};");
            }
        }
        Instruction::ScalarCompare { op, src0, src1 } => {
            let expression =
                scalar_compare(op, &scalar_source(src0), &scalar_source(src1))?;
            let _ = writeln!(body, "scc={expression};");
        }
        _ => unreachable!("checked by the stage analysis"),
    }
    Ok(())
}

fn emit_vertex(nodes: &[DecodedInstruction]) -> Result<String, String> {
    let mut body = String::new();
    for (index, d) in nodes.iter().enumerate() {
        let next = next_offset(nodes, index);
        let _ = writeln!(body, "case {}u:", d.offset);
        match d.instruction {
            Instruction::VectorNop
            | Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. }
            | Instruction::WaitScalarLoad
            | Instruction::WaitLoad => {}
            Instruction::ScalarUnary { .. }
            | Instruction::ScalarAlu { .. }
            | Instruction::ScalarCompare { .. } => emit_scalar(&mut body, d.instruction)?,
            Instruction::ScalarBufferLoad { dst, offset, .. } => {
                let _ = writeln!(
                    body,
                    "s[{dst}]=phoenix_v36_root_word(root, {offset}u, fault);"
                );
            }
            Instruction::MoveB32 { dst, src } => {
                let _ = writeln!(body, "v[{dst}]={};", vector_source(src)?);
            }
            Instruction::VectorBinaryMixedVop3 {
                op: VectorBinaryVop3Op::MulLoU32,
                dst,
                src0,
                src1,
            } => {
                let _ = writeln!(
                    body,
                    "v[{dst}]=(uint)({})*(uint)({});",
                    vector_source(src0)?,
                    vector_source(src1)?
                );
            }
            Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst,
                src0,
                src1,
            } => {
                let _ = writeln!(
                    body,
                    "v[{dst}]=(uint)({})+v[{src1}];",
                    vector_source(src0)?
                );
            }
            Instruction::NativeBufferLoad3 {
                dst,
                address,
                ..
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint4 t=phoenix_v36_root_dwords(root, v[{address}], 3u, fault); v[{dst}]=t.x; v[{}]=t.y; v[{}]=t.z; }}",
                    dst.wrapping_add(1),
                    dst.wrapping_add(2)
                );
            }
            Instruction::NativeBufferLoad4Offset {
                dst,
                address,
                ..
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint4 t=phoenix_v36_root_dwords(root, v[{address}], 4u, fault); v[{dst}]=t.x; v[{}]=t.y; v[{}]=t.z; v[{}]=t.w; }}",
                    dst.wrapping_add(1),
                    dst.wrapping_add(2),
                    dst.wrapping_add(3)
                );
            }
            Instruction::BranchSccNonzero { target } => {
                let _ = writeln!(body, "pc=scc?{target}u:{next}u;");
                continue;
            }
            Instruction::BranchSccZero { target } => {
                let _ = writeln!(body, "pc=scc?{next}u:{target}u;");
                continue;
            }
            Instruction::Branch { target } => {
                let _ = writeln!(body, "pc={target}u;");
                continue;
            }
            Instruction::Export { target, sources } => {
                let [x, y, z, w] =
                    sources.map(|register| format!("as_type<float>(v[{register}])"));
                match target {
                    ExportTarget::Position0 => {
                        let _ = writeln!(body, "out.position=float4({x},{y},{z},{w});");
                    }
                    ExportTarget::Parameter(slot) => {
                        let _ = writeln!(body, "out.param{slot}=float4({x},{y},{z},{w});");
                    }
                    _ => return Err("vertex export target is not admitted".into()),
                }
            }
            Instruction::EndProgram => {
                let _ = writeln!(body, "finished=true;");
                continue;
            }
            _ => {
                return Err(format!(
                    "vertex instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
        let _ = writeln!(body, "pc={next}u;");
    }
    Ok(body)
}

fn emit_pixel(nodes: &[DecodedInstruction]) -> Result<String, String> {
    let mut body = String::new();
    for (index, d) in nodes.iter().enumerate() {
        let next = next_offset(nodes, index);
        let _ = writeln!(body, "case {}u:", d.offset);
        match d.instruction {
            Instruction::VectorNop
            | Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. }
            | Instruction::ScalarUnary { .. } => {}
            Instruction::InterpolateMove {
                dst,
                attribute,
                component,
                ..
            } => {
                let _ = writeln!(
                    body,
                    "v[{dst}]=as_type<uint>(in.param{attribute}[{component}]);"
                );
            }
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                dst,
                src0,
                src1,
            } => {
                let _ = writeln!(
                    body,
                    "v[{dst}]=xenora_pkrtz_f16({}, v[{src1}]);",
                    vector_source(src0)?
                );
            }
            Instruction::NativeCompressedExport {
                target: 0,
                sources,
                done: true,
                valid_mask: true,
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint p0=v[{}]; uint p1=v[{}]; out.color=half4(as_type<half>(ushort(p0&0xffffu)), as_type<half>(ushort(p0>>16u)), as_type<half>(ushort(p1&0xffffu)), as_type<half>(ushort(p1>>16u))); }}",
                    sources[0], sources[1]
                );
                let _ = writeln!(body, "finished=true;");
                continue;
            }
            Instruction::EndProgram => {
                let _ = writeln!(body, "finished=true;");
                continue;
            }
            _ => {
                return Err(format!(
                    "pixel instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
        let _ = writeln!(body, "pc={next}u;");
    }
    Ok(body)
}

/// Compile the captured Wave64 vertex/pixel pair into a Metal vertex and
/// fragment function. The result is bound to the root resource stream at
/// [`Abi::root_slot`] and uses [`VERTEX_ENTRY`]/[`PIXEL_ENTRY`].
pub fn compile(vertex: &[u8], pixel: &[u8], abi: &Abi) -> Result<Compiled, String> {
    let vertex_nodes = decode(vertex)?;
    let pixel_nodes = decode(pixel)?;
    let vertex_analysis = analyse_vertex(&vertex_nodes, None)?;
    let pixel = analyse_pixel(&pixel_nodes)?;
    if vertex_analysis.stage.parameters != pixel.parameters {
        return Err(
            "vertex PARAM exports and pixel attr interpolation must cover the same slots".into(),
        );
    }
    let mut vertex_body = emit_vertex(&vertex_nodes)?;
    let pixel_body = emit_pixel(&pixel_nodes)?;
    let helpers = crate::native_wave64::phoenix_v32_helpers(&vertex_body);
    let mut msl = header(abi, vertex_analysis.stage.parameters);
    msl.push_str(&helpers);
    let _ = writeln!(
        msl,
        "vertex PhoenixV36Varying {VERTEX_ENTRY}(device const uint* root [[buffer({})]], uint vid [[vertex_id]]) {{\n    uint v[256]={{0u}};\n    uint s[128]={{0u}};\n    bool scc=false,finished=false,fault=false;\n    PhoenixV36Varying out={{}};\n    v[{}]=vid+root[1u];\n    uint pc=0u;\n    for(uint fuel=0u;fuel<{MAX_STEPS}u&&!finished;fuel++) {{\n        switch(pc) {{\n",
        abi.root_slot,
        vertex_analysis.stage.vertex_register.unwrap_or(0)
    )
    .unwrap();
    vertex_body.push_str("        default: fault=true;finished=true;break;\n        }\n    }\n");
    msl.push_str(&vertex_body);
    msl.push_str(
        "    if(!finished||fault) out.position=float4(as_type<float>(0x7fc00000u));\n    return out;\n}\n\n",
    );
    let _ = writeln!(
        msl,
        "fragment PhoenixV36Color {PIXEL_ENTRY}(PhoenixV36Varying in [[stage_in]]) {{\n    uint v[256]={{0u}};\n    bool finished=false,fault=false;\n    PhoenixV36Color out={{}};\n    uint pc=0u;\n    for(uint fuel=0u;fuel<{MAX_STEPS}u&&!finished;fuel++) {{\n        switch(pc) {{\n"
    );
    msl.push_str(&pixel_body);
    msl.push_str("        default: fault=true;finished=true;break;\n        }\n    }\n");
    msl.push_str(
        "    if(!finished||fault) out.color=half4(1.0h,0.0h,1.0h,1.0h);\n    return out;\n}\n",
    );
    Ok(Compiled {
        msl,
        vertex: vertex_analysis.stage,
        pixel,
    })
}

/// Validate the dynamic access range of the vertex stage against the real
/// resource bytes the host is about to bind.
///
/// The uniform scalar program is evaluated on the host to obtain the base and
/// stride SGPR values at every recorded dynamic load site. This only rejects a
/// draw whose maximum byte offset cannot fit in the bound resource; it never
/// invents shader output.
pub fn validate_extents(
    vertex: &[u8],
    stage: &Stage,
    root: &[u8],
    vertex_count: u32,
    base_vertex: u32,
) -> Result<(), String> {
    if stage.dynamic.is_empty() {
        return Ok(());
    }
    if vertex_count == 0 || root.len() < 4 {
        return Err("invalid draw or root extent".into());
    }
    if let Some(descriptor) = &stage.descriptor {
        for &offset in &descriptor.smem {
            let end = usize::try_from(offset)
                .ok()
                .and_then(|offset| offset.checked_add(4))
                .ok_or("scalar offset overflow")?;
            if end > root.len() {
                return Err("scalar read exceeds the bound root resource".into());
            }
        }
    }
    let snapshots = scalar_snapshots(vertex, root)?;
    let last = u64::from(base_vertex)
        .checked_add(u64::from(vertex_count) - 1)
        .ok_or("vertex index overflow")?;
    for load in &stage.dynamic {
        let Some((_, values)) = snapshots.iter().find(|(offset, _)| *offset == load.offset) else {
            continue;
        };
        let base = values
            .get(usize::from(load.base_sgpr))
            .and_then(|value| *value)
            .ok_or("dynamic load base is not defined")?;
        let stride = values
            .get(usize::from(load.stride_sgpr))
            .and_then(|value| *value)
            .ok_or("dynamic load stride is not defined")?;
        let max = u64::from(base)
            .checked_add(
                u64::from(stride)
                    .checked_mul(last)
                    .ok_or("buffer offset overflow")?,
            )
            .and_then(|offset| offset.checked_add(u64::from(load.width)))
            .ok_or("buffer offset overflow")?;
        if max > root.len() as u64 {
            return Err(format!(
                "dynamic load reaches byte {max}, beyond the {} byte root resource",
                root.len()
            ));
        }
    }
    Ok(())
}

/// Evaluate the admitted uniform scalar program against the root bytes and
/// snapshot the SGPR bank when each dynamic buffer load executes.
fn scalar_snapshots(
    vertex: &[u8],
    root: &[u8],
) -> Result<Vec<(usize, Vec<Option<u32>>)>, String> {
    let nodes = decode(vertex)?;
    // `None` means the value is not derivable from the bound root resource.
    // That is expected for the descriptor address words, which the host
    // resolves from the root binding instead of from shader arithmetic.
    let mut s: Vec<Option<u32>> = vec![None; 256];
    let mut scc: Option<bool> = None;
    let mut pc = 0usize;
    let mut snapshots = Vec::new();
    for _ in 0..MAX_STEPS {
        let node = nodes.get(pc).ok_or("scalar program counter is out of range")?;
        let value = |s: &Vec<Option<u32>>, source: ScalarSource| -> Option<u32> {
            match source {
                ScalarSource::Immediate(value) => Some(value),
                ScalarSource::Register(register) => s[usize::from(register)],
            }
        };
        match node.instruction {
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst,
                src,
            } => {
                s[usize::from(dst)] = value(&s, src);
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let result = match (value(&s, src0), value(&s, src1)) {
                    (Some(a), Some(b)) => Some(scalar_alu_u32(op, a, b)?),
                    _ => None,
                };
                s[usize::from(dst)] = result;
                scc = result.map(|value| value != 0);
            }
            Instruction::ScalarCompare { op, src0, src1 } => {
                scc = match (value(&s, src0), value(&s, src1)) {
                    (Some(a), Some(b)) => Some(scalar_compare_u32(op, a, b)?),
                    _ => None,
                };
            }
            Instruction::ScalarBufferLoad {
                dst,
                offset,
                soffset: None,
                dwords: 1,
                ..
            } => {
                let at = usize::try_from(offset).map_err(|_| "scalar offset")?;
                let bytes = root
                    .get(at..at.checked_add(4).ok_or("scalar offset")?)
                    .ok_or("scalar read exceeds the bound root resource")?;
                s[usize::from(dst)] =
                    Some(u32::from_le_bytes(bytes.try_into().map_err(|_| "scalar read")?));
            }
            Instruction::Branch { target } => {
                pc = index_of(&nodes, target)?;
                continue;
            }
            Instruction::BranchSccNonzero { target } => {
                pc = match scc {
                    Some(true) => index_of(&nodes, target)?,
                    Some(false) => pc + 1,
                    None => return Err("scalar branch condition is not derivable".into()),
                };
                continue;
            }
            Instruction::BranchSccZero { target } => {
                pc = match scc {
                    Some(true) => pc + 1,
                    Some(false) => index_of(&nodes, target)?,
                    None => return Err("scalar branch condition is not derivable".into()),
                };
                continue;
            }
            Instruction::EndProgram => {
                // Uniform scalar branches may skip a recorded load site for
                // this resource content. Those sites perform no access, so
                // only executions that actually happened are validated.
                return Ok(snapshots);
            }
            Instruction::VectorNop
            | Instruction::ScalarNop { .. }
            | Instruction::InstructionPrefetch { .. }
            | Instruction::WaitScalarLoad
            | Instruction::WaitLoad
            | Instruction::MoveB32 { .. }
            | Instruction::VectorBinaryMixedVop3 { .. }
            | Instruction::VectorAlu { .. }
            | Instruction::Export { .. } => {}
            Instruction::NativeBufferLoad3 { .. }
            | Instruction::NativeBufferLoad4Offset { .. } => {
                snapshots.push((node.offset, s.clone()));
            }
            _ => return Err("scalar interpreter met an unadmitted instruction".into()),
        }
        pc += 1;
    }
    Err("scalar program exceeded its fuel".into())
}

fn scalar_compare_supported(op: ScalarCompareOp) -> bool {
    matches!(
        op,
        ScalarCompareOp::CmpLgU32
            | ScalarCompareOp::CmpEqU32
            | ScalarCompareOp::CmpGtU32
            | ScalarCompareOp::CmpGeU32
            | ScalarCompareOp::CmpLtU32
            | ScalarCompareOp::CmpLeU32
    )
}

fn scalar_compare_u32(op: ScalarCompareOp, a: u32, b: u32) -> Result<bool, String> {
    if !scalar_compare_supported(op) {
        return Err("scalar compare outside the bounded subset".into());
    }
    Ok(match op {
        ScalarCompareOp::CmpLgU32 => a != b,
        ScalarCompareOp::CmpEqU32 => a == b,
        ScalarCompareOp::CmpGtU32 => a > b,
        ScalarCompareOp::CmpGeU32 => a >= b,
        ScalarCompareOp::CmpLtU32 => a < b,
        ScalarCompareOp::CmpLeU32 => a <= b,
        _ => unreachable!("checked above"),
    })
}

fn scalar_alu_u32(op: ScalarAluOp, a: u32, b: u32) -> Result<u32, String> {
    Ok(match op {
        ScalarAluOp::AndB32 => a & b,
        ScalarAluOp::OrB32 => a | b,
        ScalarAluOp::XorB32 => a ^ b,
        ScalarAluOp::AddU32 => a.wrapping_add(b),
        ScalarAluOp::SubU32 => a.wrapping_sub(b),
        ScalarAluOp::LshrB32 => a >> (b & 31),
        ScalarAluOp::LshlB32 => a << (b & 31),
        ScalarAluOp::AshrI32 => ((a as i32) >> (b & 31)) as u32,
        _ => return Err("scalar ALU operation outside the bounded subset".into()),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The captured startup vertex shader (236 bytes, Wave64), trailing
    /// `S_CODE_END` padding already removed.
    const OBSERVED_VERTEX_WORDS: &[u32] = &[
        0xd580267f, 0x03ff29a6, 0xec4460cd, 0xd58066ff, 0x03fe7986, 0xa1f911ea, 0xbfa00003,
        0xbe8303ff, 0x11014fac, 0xbe8203c1, 0xbe800308, 0x8801ff09, 0x00010000, 0x7e020280,
        0xf4200100, 0xfa000000, 0x7e040280, 0x7e060280, 0xbf8cc07f, 0x87058f04, 0xbf078305,
        0xbf85000a, 0x90058304, 0x90048704, 0x8705bc05, 0x8704ff04, 0x01fffffc, 0xd5690001,
        0x00020005, 0x4a020204, 0xe03c1000, 0x80000101, 0xf4200100, 0xfa00000c, 0x7e080280,
        0x7e0a0280, 0x7e0c0280, 0x7e0e0280, 0xbf8cc07f, 0x87058f04, 0xbf078405, 0xbf85000a,
        0x90058304, 0x90048704, 0x8705bc05, 0x8704ff04, 0x01fffffc, 0xd5690000, 0x00020005,
        0x4a000004, 0xe0381000, 0x80000400, 0x7e0002f2, 0xbf8c3f70, 0xf80008cf, 0x00030201,
        0xf800020f, 0x07060504, 0xbf810000,
    ];
    /// The captured startup pixel shader (76 bytes, Wave64).
    const OBSERVED_PIXEL_WORDS: &[u32] = &[
        0xd580c63d, 0x03fea5e3, 0xa200813c, 0xd5809ed5, 0x03ff13bd, 0xb8705127, 0xbfa00003,
        0xbefc030a, 0xc80a0002, 0xc80e0102, 0xc8120202, 0xc8160302, 0xbf800000, 0xbf800000,
        0x5e000702, 0x5e020b04, 0xf8001c0f, 0x00000100, 0xbf810000,
    ];

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn root_resource(tag: u32, size: usize) -> Vec<u8> {
        let mut root = vec![0u8; size];
        for offset in [0usize, 12] {
            root[offset..offset + 4].copy_from_slice(&tag.to_le_bytes());
        }
        root
    }

    #[test]
    fn observed_pipeline_compiles() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let compiled =
            compile(&vertex, &pixel, &Abi::new(0)).expect("captured pipeline compiles");
        let descriptor = compiled.vertex.descriptor.as_ref().expect("descriptor");
        assert_eq!((descriptor.low, descriptor.high), (8, 9));
        assert_eq!(descriptor.smem, vec![0, 12]);
        assert!(descriptor.dynamic);
        assert_eq!(compiled.vertex.vertex_register, Some(0));
        assert_eq!(compiled.vertex.parameters, 1);
        assert_eq!(compiled.pixel.parameters, 1);
        assert!(compiled.msl.contains("xenora_vertex"));
        assert!(compiled.msl.contains("xenora_pixel"));
        assert!(compiled.msl.contains("phoenix_v36_root_dwords"));
        assert!(!compiled.msl.contains("65536"));
    }

    #[test]
    fn extent_validation_uses_the_real_resource_length() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let compiled = compile(&vertex, &pixel, &Abi::new(0)).unwrap();
        // The type tag stores the layout variant in bits 0-3 and the stride in
        // bits 3-7. Tag 36 selects the second layout variant with a four-byte
        // stride, so both captured load sites execute.
        let root = root_resource(36, 256);
        validate_extents(&vertex, &compiled.vertex, &root, 3, 0).unwrap();
        assert!(
            validate_extents(&vertex, &compiled.vertex, &root, 66, 0).is_err(),
            "a draw past the resource extent must be rejected"
        );
        assert!(
            validate_extents(&vertex, &compiled.vertex, &root[..12], 3, 0).is_err(),
            "a truncated resource must be rejected"
        );
    }

    #[test]
    fn truncated_program_is_rejected() {
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        assert!(compile(&[], &pixel, &Abi::new(0)).is_err());
    }
}
