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
//! * fragment interpolation of those parameters, `v_cvt_pkrtz_f16_f32` and
//!   packed half or full float color exports to MRT0 through MRT7.
//! * output-space rectangle completion for rectangle lists
//!   ([`Topology::RectList`], see [`compile_with_topology`]): the emitted
//!   vertex entry runs the translated vertex shader three times for the
//!   three source vertices of a rectangle and synthesises the fourth
//!   corner from the vertex outputs, as the hardware does.
//!
//! Everything is emitted as Metal vertex/fragment functions, so the existing
//! `Rdna2Draw` production path can execute the result. The existing V36
//! Wave64 compute backend in [`crate::phoenix_v36_wave`] is untouched.
//!
//! What this is not:
//!
//! * It does not model VCC/EXEC, LDS, DPP, derivatives, discard or texture
//!   sampling. Those forms are rejected with a precise diagnostic.
//! * It decodes the base address and the `NUM_RECORDS` extent of a buffer
//!   descriptor. Word 0 is the low address word, the low 16 bits of word 1 are
//!   the high address word and word 2 is `NUM_RECORDS`, matching the publicly
//!   documented GFX10 buffer-descriptor layout. Loads are bounded by that
//!   extent as well as by the root resource: components outside the descriptor
//!   read as zero, like the hardware, while a read past the bound root packet
//!   itself faults. The unit of `NUM_RECORDS` follows the guide's stride and
//!   swizzle rule ([`descriptor_byte_extent`]). Every other descriptor bit
//!   stays opaque guest data.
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

use crate::phoenix_v36_wave::{scalar_alu_value, scalar_compare, scalar_unary_value};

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
/// Shared device atomic fault word; never publish a failed render.
pub const FAULT_SLOT: u8 = 30;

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
    /// starts with four header words (byte extent, base vertex, guest VA lo/hi),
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
    /// Bit i identifies an output to Metal color attachment i.
    pub color_targets: u8,
    /// Subset of color_targets exported as packed half pairs.
    pub compressed_targets: u8,
}

/// Pipeline primitive topology, as far as this translator consumes it.
///
/// Only the two triangle-family topologies admitted by the V36 pipeline are
/// represented. `RectList` is the console rectangle list: its pipeline
/// topology *type* value is 19 (the matching command-list topology is 17;
/// those are separate fields and must not be conflated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
    Triangle,
    RectList,
}

impl Topology {
    /// Map a `D3D12_PRIMITIVE_TOPOLOGY_TYPE` value. Returns `None` for every
    /// value this translator does not admit, including 17 (a command-list
    /// topology, not a pipeline topology type).
    pub const fn from_d3d12_topology_type(raw: u32) -> Option<Self> {
        match raw {
            3 => Some(Self::Triangle),
            19 => Some(Self::RectList),
            _ => None,
        }
    }
}

/// Number of triangle-list vertices the host must issue per rectangle when
/// the emitted rect wrapper is active: two triangles, six vertices.
pub const RECT_EXPANDED_VERTICES_PER_RECT: u32 = 6;
/// Number of source vertices per rectangle in a rectangle list.
pub const RECT_SOURCE_VERTICES_PER_RECT: u32 = 3;

/// Expanded (issued) vertex count for a rectangle-list draw with `source`
/// source vertices, or `None` if `source` is not a whole number of
/// rectangles or the result overflows.
pub const fn rect_expanded_vertex_count(source: u32) -> Option<u32> {
    if !source.is_multiple_of(RECT_SOURCE_VERTICES_PER_RECT) {
        return None;
    }
    let rects = source / RECT_SOURCE_VERTICES_PER_RECT;
    rects.checked_mul(RECT_EXPANDED_VERTICES_PER_RECT)
}

/// Source vertex count for an expanded rectangle-list draw, or `None` if
/// `expanded` is not a whole number of issued rectangles. Host extent
/// validation ([`validate_extents`]) takes this source count, not the
/// expanded count: the wrapper re-runs the vertex shader on source vertex
/// ids only.
pub const fn rect_source_vertex_count(expanded: u32) -> Option<u32> {
    if !expanded.is_multiple_of(RECT_EXPANDED_VERTICES_PER_RECT) {
        return None;
    }
    let rects = expanded / RECT_EXPANDED_VERTICES_PER_RECT;
    rects.checked_mul(RECT_SOURCE_VERTICES_PER_RECT)
}

/// A compiled vertex/fragment pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compiled {
    pub msl: String,
    pub vertex: Stage,
    pub pixel: Stage,
    /// Topology the MSL was emitted for.
    pub topology: Topology,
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
        ScalarSource::Register(register) => format!("phoenix_sread(s,svalid,{register}u,fault)"),
        ScalarSource::Immediate(value) => format!("0x{value:08x}u"),
    }
}

fn vector_source(source: VectorSource) -> Result<String, String> {
    match source {
        VectorSource::Register(register) => {
            Ok(format!("phoenix_vread(v,vvalid,{register}u,fault)"))
        }
        VectorSource::Scalar(register) => Ok(format!("phoenix_sread(s,svalid,{register}u,fault)")),
        VectorSource::Immediate(value) => Ok(format!("0x{value:08x}u")),
        VectorSource::Dpp(_) => Err("graphics does not admit DPP sources".into()),
    }
}

fn decode(code: &[u8]) -> Result<Vec<DecodedInstruction>, String> {
    if code.is_empty() || code.len() > MAX_CODE || !code.len().is_multiple_of(4) {
        return Err("invalid native code extent".into());
    }
    let code = crate::phoenix_v47_graphics_extent(code).map_err(str::to_owned)?;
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

fn analyse_vertex(
    nodes: &[DecodedInstruction],
    root_hint: Option<u8>,
) -> Result<VertexAnalysis, String> {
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
            Instruction::ScalarUnary { op, dst, src } => {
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
                    (
                        VectorBinaryVop3Op::MulLoU32,
                        VectorSource::Register(register),
                        VectorSource::Scalar(stride),
                        Some(vertex),
                    ) if register == vertex => Affine::Vertex { base: 0, stride },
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
                if dst > 253 {
                    return Err("buffer load VGPR span".into());
                }
                for register in usize::from(dst)..usize::from(dst) + 3 {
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
                if dst > 252 {
                    return Err("buffer load VGPR span".into());
                }
                for register in usize::from(dst)..usize::from(dst) + 4 {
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
                    if !matches!(opaque_low, Prov::Const(_))
                        || !matches!(opaque_high, Prov::Const(_))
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
            color_targets: 0,
            compressed_targets: 0,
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

/// LEGACY_NEUTRAL guard for a pixel-stage `v_mul_legacy_f32` whose constant
/// factor is `src0` (the only immediate-capable operand of `VectorAlu`).
/// ForjaVI #13 measured the unguarded plain-product patch at ~5% on M1 Max,
/// with `0 * inf/NaN` as its sole deviation from legacy semantics: that
/// deviation is unreachable when the constant is finite and non-zero, i.e.
/// its exponent (bits 23..30) is in `1..=254`. Exponent `0` (zero or
/// subnormal; Apple7-10 flush FP32 subnormals) and `0xff` (inf/NaN, where
/// the legacy rule must keep `0 * inf == 0`) keep the rejection.
/// <https://github.com/devkingsos/ForjaVI/issues/13>
fn legacy_mul_constant_is_plain_exact(src0: VectorSource) -> bool {
    matches!(
        src0,
        VectorSource::Immediate(bits) if (1..=254).contains(&((bits >> 23) & 0xff))
    )
}

/// Refuse a pixel vector-ALU read of a VGPR no earlier pixel instruction
/// wrote. The vertex stage already refuses this at compile time; the pixel
/// stage previously emitted MSL whose `phoenix_vread` validity check could
/// only fault (and discard the fragment) at run time, i.e. the pipeline was
/// accepted but belonged to a class that can never produce a color.
///
/// Lesson from ViceViewerVI's fxdb viewer: a pass stage slot naming a
/// missing program is refused as "none" (`-1`) rather than aliased to
/// whatever happens to be there, and out-of-range technique bounds throw
/// instead of opening (`Fxdb.Parse` in `src/Core/Fxdb.cs`).
/// <https://github.com/rpfexplorer/ViceViewerVI/blob/main/src/Core/Fxdb.cs>
fn pixel_reads_written(written: &[bool; 256], src0: VectorSource, src1: u8) -> Result<(), String> {
    if matches!(src0, VectorSource::Dpp(_)) {
        return Err("graphics does not admit DPP sources".into());
    }
    use_vgpr(written, src0)?;
    if !written[usize::from(src1)] {
        return Err("pixel vector ALU reads an uninitialized VGPR".into());
    }
    Ok(())
}

fn pixel_export_reads_written(written: &[bool; 256], source: u8) -> Result<(), String> {
    if !written[usize::from(source)] {
        return Err("pixel export reads an uninitialized VGPR".into());
    }
    Ok(())
}

fn analyse_pixel(nodes: &[DecodedInstruction]) -> Result<Stage, String> {
    let mut parameters = 0u16;
    let mut color_targets = 0u8;
    let mut compressed_targets = 0u8;
    let mut done_seen = false;
    let mut components = [false; 4];
    let mut written = [false; 256];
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
                dst,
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
                written[usize::from(dst)] = true;
            }
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                dst,
                src0,
                src1,
            } => {
                pixel_reads_written(&written, src0, src1)?;
                written[usize::from(dst)] = true;
            }
            Instruction::VectorAlu {
                op: VectorAluOp::MulLegacyF32,
                dst,
                src0,
                src1,
            } => {
                if !legacy_mul_constant_is_plain_exact(src0) {
                    return Err("legacy multiply without a finite non-zero constant factor \
                         is not admitted (LEGACY_NEUTRAL guard)"
                        .into());
                }
                pixel_reads_written(&written, src0, src1)?;
                written[usize::from(dst)] = true;
            }
            Instruction::NativeCompressedExport {
                target,
                sources,
                done,
                valid_mask: true,
            } => {
                if sources.iter().any(|&src| src > 250) {
                    return Err("compressed export source exceeds the VGPR bank".into());
                }
                for &source in &sources {
                    pixel_export_reads_written(&written, source)?;
                }
                record_color(&mut color_targets, &mut done_seen, target, done)?;
                compressed_targets |= 1 << target;
            }
            Instruction::Export {
                target: ExportTarget::RenderTarget { index, done },
                sources,
            } => {
                for &source in &sources {
                    pixel_export_reads_written(&written, source)?;
                }
                record_color(&mut color_targets, &mut done_seen, index, done)?;
            }
            Instruction::EndProgram if done_seen => {}
            Instruction::EndProgram => {
                return Err("pixel stage has no final DONE color export".into());
            }
            _ => {
                return Err(format!(
                    "pixel instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
    }
    let attributes = parameters;
    if attributes == 0
        || attributes & (attributes + 1) != 0
        || !components.iter().any(|written| *written)
    {
        return Err("pixel stage does not interpolate a parameter component".into());
    }
    Ok(Stage {
        descriptor: None,
        dynamic: Vec::new(),
        vertex_register: None,
        parameters: attributes.count_ones() as u8,
        color_targets,
        compressed_targets,
    })
}

fn record_color(mask: &mut u8, done_seen: &mut bool, index: u8, done: bool) -> Result<(), String> {
    if *done_seen || index >= 8 || *mask & (1 << index) != 0 {
        return Err("pixel export follows DONE, duplicates a target or exceeds MRT7".into());
    }
    *mask |= 1 << index;
    *done_seen = done;
    Ok(())
}

fn header(abi: &Abi, pixel: &Stage) -> String {
    let parameters = pixel.parameters;
    let mut out = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    let mut fields = String::new();
    for slot in 0..parameters {
        let _ = writeln!(fields, "    float4 param{slot} [[center_perspective]];");
    }
    let _ = writeln!(
        out,
        "struct PhoenixV36Varying {{\n    float4 position [[position]];\n{fields}}};"
    );
    out.push_str("struct PhoenixV36Color {\n");
    for i in 0..8 {
        if pixel.color_targets & (1 << i) != 0 {
            let ty = if pixel.compressed_targets & (1 << i) != 0 {
                "half4"
            } else {
                "float4"
            };
            let _ = writeln!(out, "    {ty} color{i} [[color({i})]];");
        }
    }
    out.push_str("};\n\n");
    out.push_str(
        r#"// Read one dword of the root resource. The stream starts with a header:
// [0] = byte extent, [1] = base vertex, [2:3] = guest VA, [4...] = resource words.
static inline uint phoenix_sread(thread uint* s, thread bool* valid, uint r, thread bool& fault) {
    if (r >= 106u || !valid[r]) { fault=true; return 0u; }
    return s[r];
}
static inline uint phoenix_vread(thread uint* v, thread bool* valid, uint r, thread bool& fault) {
    if (r >= 256u || !valid[r]) { fault=true; return 0u; }
    return v[r];
}
static inline bool phoenix_v36_in_range(uint extent, uint offset, uint bytes) {
    return offset <= extent && extent - offset >= bytes;
}
// The descriptor's NUM_RECORDS field bounds the bytes the guest may read. The
// unit is bytes when the stride is zero or swizzle is off, otherwise stride
// units (docs/shaders/rdna2-preparation.md); this mirrors descriptor_byte_extent.
static inline uint phoenix_descriptor(device const uint* root, thread uint* s, thread bool* valid, uint r, thread bool& fault) {
    if (r > 102u || !valid[r] || !valid[r+1u] || !valid[r+2u] || !valid[r+3u]) { fault=true; return 0u; }
    if (s[r] != root[2] || (s[r+1u] & 0xffffu) != (root[3] & 0xffffu)) fault=true;
    uint stride = (s[r+1u] >> 16) & 0xffffu;
    ulong extent = ulong(s[r+2u]);
    if (stride != 0u && (s[r+1u] >> 31) != 0u) { extent *= ulong(stride); }
    return extent > 0xfffffffful ? 0xffffffffu : uint(extent);
}
static inline uint phoenix_v36_root_word(device const uint* root, uint extent, uint offset, thread bool& fault) {
    uint root_extent = root[0];
    if ((offset & 3u) != 0u || offset > root_extent || root_extent - offset < 4u) { fault = true; return 0u; }
    if (!phoenix_v36_in_range(extent, offset, 4u)) { return 0u; }
    return root[4u + (offset >> 2u)];
}

static inline uint4 phoenix_v36_root_dwords(device const uint* root, uint extent, uint offset, uint count, thread bool& fault) {
    uint root_extent = root[0];
    if ((offset & 3u) != 0u || count == 0u || count > 4u || offset > root_extent || root_extent - offset < count * 4u) {
        fault = true; return uint4(0u);
    }
    uint first = 4u + (offset >> 2u);
    uint4 result = uint4(0u);
    if (phoenix_v36_in_range(extent, offset, 4u)) { result.x = root[first]; }
    if (count > 1u && phoenix_v36_in_range(extent, offset, 8u)) { result.y = root[first + 1u]; }
    if (count > 2u && phoenix_v36_in_range(extent, offset, 12u)) { result.z = root[first + 2u]; }
    if (count > 3u && phoenix_v36_in_range(extent, offset, 16u)) { result.w = root[first + 3u]; }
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
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            dst,
            src,
        } => {
            if dst > 105 {
                return Err("unsupported vertex scalar destination".into());
            }
            let _ = writeln!(body, "s[{dst}]={}; svalid[{dst}]=true;", scalar_source(src));
        }
        Instruction::ScalarAlu {
            op,
            dst,
            src0,
            src1,
        } => {
            if dst > 105 {
                return Err("unsupported vertex scalar destination".into());
            }
            scalar_alu_u32(op, 0, 0)?;
            let (value, set) = scalar_alu_value(op, "a", "b");
            let _ = writeln!(
                body,
                "{{ uint a={}; uint b={}; uint result={value};",
                scalar_source(src0),
                scalar_source(src1)
            );
            if let Some(set) = set {
                let _ = writeln!(body, "scc=({set}); scc_valid=true;");
            }
            let _ = writeln!(body, "s[{dst}]=result; svalid[{dst}]=true; }}");
        }
        Instruction::ScalarCompare { op, src0, src1 } => {
            if !scalar_compare_supported(op) {
                return Err("unsupported scalar comparison".into());
            }
            let expression = scalar_compare(op, "a", "b")?;
            let _ = writeln!(
                body,
                "{{ uint a={}; uint b={}; scc={expression}; scc_valid=true; }}",
                scalar_source(src0),
                scalar_source(src1)
            );
        }
        _ => return Err("unsupported scalar instruction".into()),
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
            Instruction::ScalarBufferLoad {
                dst,
                offset,
                resource,
                ..
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint extent=phoenix_descriptor(root,s,svalid,{resource}u,fault); s[{dst}]=phoenix_v36_root_word(root, extent, {offset}u, fault); svalid[{dst}]=true; }}"
                );
            }
            Instruction::MoveB32 { dst, src } => {
                let _ = writeln!(
                    body,
                    "v[{dst}]={}; vvalid[{dst}]=true;",
                    vector_source(src)?
                );
            }
            Instruction::VectorBinaryMixedVop3 {
                op: VectorBinaryVop3Op::MulLoU32,
                dst,
                src0,
                src1,
            } => {
                let _ = writeln!(
                    body,
                    "{{ ulong result=ulong({})*ulong({}); if(result>0xfffffffful) fault=true; v[{dst}]=uint(result); vvalid[{dst}]=true; }}",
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
                    "{{ ulong result=ulong({})+ulong(phoenix_vread(v,vvalid,{src1}u,fault)); if(result>0xfffffffful) fault=true; v[{dst}]=uint(result); vvalid[{dst}]=true; }}",
                    vector_source(src0)?
                );
            }
            Instruction::NativeBufferLoad3 {
                dst,
                address,
                resource,
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint extent=phoenix_descriptor(root,s,svalid,{resource}u,fault); uint4 t=phoenix_v36_root_dwords(root, extent, phoenix_vread(v,vvalid,{address}u,fault), 3u, fault); v[{dst}]=t.x; vvalid[{dst}]=true; v[{d1}]=t.y; vvalid[{d1}]=true; v[{d2}]=t.z; vvalid[{d2}]=true; }}",
                    d1 = usize::from(dst) + 1,
                    d2 = usize::from(dst) + 2
                );
            }
            Instruction::NativeBufferLoad4Offset {
                dst,
                address,
                resource,
            } => {
                let _ = writeln!(
                    body,
                    "{{ uint extent=phoenix_descriptor(root,s,svalid,{resource}u,fault); uint4 t=phoenix_v36_root_dwords(root, extent, phoenix_vread(v,vvalid,{address}u,fault), 4u, fault); v[{dst}]=t.x; vvalid[{dst}]=true; v[{d1}]=t.y; vvalid[{d1}]=true; v[{d2}]=t.z; vvalid[{d2}]=true; v[{d3}]=t.w; vvalid[{d3}]=true; }}",
                    d1 = usize::from(dst) + 1,
                    d2 = usize::from(dst) + 2,
                    d3 = usize::from(dst) + 3
                );
            }
            Instruction::BranchSccNonzero { target } => {
                let _ = writeln!(
                    body,
                    "if(!scc_valid) fault=true; pc=scc?{target}u:{next}u; break;"
                );
                continue;
            }
            Instruction::BranchSccZero { target } => {
                let _ = writeln!(
                    body,
                    "if(!scc_valid) fault=true; pc=scc?{next}u:{target}u; break;"
                );
                continue;
            }
            Instruction::Branch { target } => {
                let _ = writeln!(body, "pc={target}u; break;");
                continue;
            }
            Instruction::Export { target, sources } => {
                let [x, y, z, w] = sources.map(|register| {
                    format!("as_type<float>(phoenix_vread(v,vvalid,{register}u,fault))")
                });
                match target {
                    ExportTarget::Position0 => {
                        let _ = writeln!(
                            body,
                            "out.position=float4({x},{y},{z},{w}); position_written=true;"
                        );
                    }
                    ExportTarget::Parameter(slot) => {
                        let _ = writeln!(
                            body,
                            "out.param{slot}=float4({x},{y},{z},{w}); param_mask|=(1u<<{slot}u);"
                        );
                    }
                    _ => return Err("vertex export target is not admitted".into()),
                }
            }
            Instruction::EndProgram => {
                let _ = writeln!(body, "finished=true; break;");
                continue;
            }
            _ => {
                return Err(format!(
                    "vertex instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
        let _ = writeln!(body, "pc={next}u; break;");
    }
    Ok(body)
}

fn emit_pixel(nodes: &[DecodedInstruction]) -> Result<String, String> {
    let mut written = [false; 256];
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
                    "v[{dst}]=as_type<uint>(in.param{attribute}[{component}]); vvalid[{dst}]=true;"
                );
                written[usize::from(dst)] = true;
            }
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                dst,
                src0,
                src1,
            } => {
                pixel_reads_written(&written, src0, src1)?;
                let _ = writeln!(
                    body,
                    "v[{dst}]=xenora_pkrtz_f16({}, phoenix_vread(v,vvalid,{src1}u,fault)); vvalid[{dst}]=true;",
                    vector_source(src0)?
                );
                written[usize::from(dst)] = true;
            }
            Instruction::VectorAlu {
                op: VectorAluOp::MulLegacyF32,
                dst,
                src0,
                src1,
            } => {
                if !legacy_mul_constant_is_plain_exact(src0) {
                    return Err("legacy multiply without a finite non-zero constant factor \
                         is not admitted (LEGACY_NEUTRAL guard)"
                        .into());
                }
                pixel_reads_written(&written, src0, src1)?;
                let _ = writeln!(
                    body,
                    "v[{dst}]=as_type<uint>(as_type<float>({})*as_type<float>(phoenix_vread(v,vvalid,{src1}u,fault))); vvalid[{dst}]=true;",
                    vector_source(src0)?
                );
                written[usize::from(dst)] = true;
            }
            Instruction::NativeCompressedExport {
                target,
                sources,
                done: _,
                valid_mask: true,
            } => {
                for &source in &sources {
                    pixel_export_reads_written(&written, source)?;
                }
                let _ = writeln!(
                    body,
                    "{{ uint p0=phoenix_vread(v,vvalid,{}u,fault); uint p1=phoenix_vread(v,vvalid,{}u,fault); out.color{target}=half4(as_type<half>(ushort(p0&0xffffu)), as_type<half>(ushort(p0>>16u)), as_type<half>(ushort(p1&0xffffu)), as_type<half>(ushort(p1>>16u))); color_written|=(1u<<{target}u); }}",
                    sources[0], sources[1]
                );
            }
            Instruction::Export {
                target: ExportTarget::RenderTarget { index, .. },
                sources: [r, g, b, a],
            } => {
                for source in [r, g, b, a] {
                    pixel_export_reads_written(&written, source)?;
                }
                let _ = writeln!(
                    body,
                    "out.color{index}=as_type<float4>(uint4(phoenix_vread(v,vvalid,{r}u,fault),phoenix_vread(v,vvalid,{g}u,fault),phoenix_vread(v,vvalid,{b}u,fault),phoenix_vread(v,vvalid,{a}u,fault))); color_written|=(1u<<{index}u);"
                );
            }
            Instruction::EndProgram => {
                let _ = writeln!(body, "finished=true; break;");
                continue;
            }
            _ => {
                return Err(format!(
                    "pixel instruction is not admitted: {:?}",
                    d.instruction
                ));
            }
        }
        let _ = writeln!(body, "pc={next}u; break;");
    }
    Ok(body)
}

/// MSL helper completing one console rectangle from its three vertex-shader
/// outputs, returning the emitted vertex for `slot` (0..6).
///
/// Semantics follow the hardware rectangle completion (reference oracle:
/// the rectangle geometry stage in the larp shader emitter,
/// `crates/larp-shader/src/emit/rect.rs`):
///
/// * the triple is a rectangle only when all three positions share one
///   positive `w`, no two vertices coincide in `x`/`y`, and one vertex (the
///   corner) shares `x` with one of the others and `y` with the other; the
///   first such vertex in `src0, src1, src2` order is the corner;
/// * the fourth vertex is `a + b - corner` for the position and for every
///   float output. Every varying this translator emits is a `float4`
///   (`position` plus `param0..`), so every output is completed that way;
///   the oracle's flat/integer "take vertex 0" rule has no int-typed
///   output to apply to in this ABI;
/// * emitted slots, by corner: corner `src0`:
///   `(src0, src1, fourth) (src0, fourth, src2)`; corner `src1`:
///   `(src0, src1, src2) (src0, src2, fourth)`; corner `src2`:
///   `(src0, src1, src2) (src0, fourth, src1)`; no corner: the plain
///   triangle plus the degenerate `(src0, src0, src1)`, i.e. the second
///   triangle is empty and the triple stays the triangle it makes.
fn emit_rect_helper(parameters: u8) -> String {
    let mut fields = vec!["position".to_string()];
    for slot in 0..parameters {
        fields.push(format!("param{slot}"));
    }
    let completion = |a: &str, b: &str, corner: &str| -> String {
        let mut out = String::new();
        for field in &fields {
            let _ = writeln!(
                out,
                "        fourth.{field}=src{a}.{field}+src{b}.{field}-src{corner}.{field};"
            );
        }
        out
    };
    format!(
        concat!(
            "static inline PhoenixV36Varying phoenix_v36_rect_vertex(",
            "PhoenixV36Varying src0, PhoenixV36Varying src1, PhoenixV36Varying src2, uint slot) {{\n",
            "    bool plain=src0.position.w>0.0&&src1.position.w==src0.position.w&&src2.position.w==src0.position.w\n",
            "        &&!(src0.position.x==src1.position.x&&src0.position.y==src1.position.y)\n",
            "        &&!(src0.position.x==src2.position.x&&src0.position.y==src2.position.y)\n",
            "        &&!(src1.position.x==src2.position.x&&src1.position.y==src2.position.y);\n",
            "    bool corner0=plain&&((src0.position.x==src1.position.x&&src0.position.y==src2.position.y)||(src0.position.x==src2.position.x&&src0.position.y==src1.position.y));\n",
            "    bool corner1=plain&&!corner0&&((src1.position.x==src2.position.x&&src1.position.y==src0.position.y)||(src1.position.x==src0.position.x&&src1.position.y==src2.position.y));\n",
            "    bool corner2=plain&&!corner0&&!corner1&&((src2.position.x==src0.position.x&&src2.position.y==src1.position.y)||(src2.position.x==src1.position.x&&src2.position.y==src0.position.y));\n",
            "    PhoenixV36Varying fourth=src0;\n",
            "    if(corner0) {{\n{completion0}    }} else if(corner1) {{\n{completion1}    }} else if(corner2) {{\n{completion2}    }}\n",
            "    PhoenixV36Varying third=src2; if(corner0) third=fourth;\n",
            "    PhoenixV36Varying fifth=fourth; if(corner1) fifth=src2;\n",
            "    PhoenixV36Varying sixth=src1; if(corner0) sixth=src2; if(corner1) sixth=fourth;\n",
            "    if(slot==0u) return src0;\n",
            "    if(slot==1u) return src1;\n",
            "    if(slot==2u) return third;\n",
            "    if(slot==3u) return src0;\n",
            "    if(slot==4u) return fifth;\n",
            "    return sixth;\n",
            "}}\n"
        ),
        completion0 = completion("1", "2", "0"),
        completion1 = completion("2", "0", "1"),
        completion2 = completion("0", "1", "2"),
    )
}

/// Compile the captured Wave64 vertex/pixel pair into a Metal vertex and
/// fragment function. The result is bound to the root resource stream at
/// [`Abi::root_slot`] and uses [`VERTEX_ENTRY`]/[`PIXEL_ENTRY`].
///
/// This is the triangle-list entry point; see [`compile_with_topology`].
pub fn compile(vertex: &[u8], pixel: &[u8], abi: &Abi) -> Result<Compiled, String> {
    compile_with_topology(vertex, pixel, abi, Topology::Triangle)
}

/// Compile the captured Wave64 vertex/pixel pair for `topology`.
///
/// For [`Topology::RectList`] the emitted vertex entry is a wrapper around
/// the extracted vertex-shader helper: given the issued (expanded) vertex
/// id it computes `rect = vid / 6`, `slot = vid % 6`, runs the translated
/// vertex shader for the three source vertices `3*rect + {0,1,2}` and
/// completes the rectangle in output space (see the rect helper emission).
/// This is correct for vertex shaders that are not linear in their inputs,
/// unlike input-space expansion of the staged vertex bytes. Timeout guard
/// on the miss path: once a source vertex is invalid, the remaining source
/// runs are skipped (fault-invalid sentinels stand in for them). The helper
/// is side-effect free, so skipped runs could not change `ok`, the single
/// fault publish, or the degenerate output; not running them avoids burning
/// GPU time on draws that are already doomed (vodka-macos issue #2 shows
/// repeated failed command buffers escalating to a Metal GPU timeout).
///
/// Host wiring for the V36 vertex-pulling path selects this entry point
/// from the pipeline topology (type 19), issues non-indexed draws as a
/// triangle list with [`rect_expanded_vertex_count`] vertices per
/// rectangle-source count, and runs extent validation with the source
/// (pre-expansion) vertex count. Indexed RectList draws are not expanded
/// on that path and refuse explicitly.
pub fn compile_with_topology(
    vertex: &[u8],
    pixel: &[u8],
    abi: &Abi,
    topology: Topology,
) -> Result<Compiled, String> {
    let vertex_nodes = decode(vertex)?;
    let pixel_nodes = decode(pixel)?;
    compile_decoded_with_topology(&vertex_nodes, &pixel_nodes, abi, topology)
}

/// Compile an already decoded instruction stream (also used by authored tests).
pub fn compile_decoded(
    vertex_nodes: &[DecodedInstruction],
    pixel_nodes: &[DecodedInstruction],
    abi: &Abi,
) -> Result<Compiled, String> {
    compile_decoded_with_topology(vertex_nodes, pixel_nodes, abi, Topology::Triangle)
}

/// Compile an already decoded instruction stream for `topology`; see
/// [`compile_with_topology`].
pub fn compile_decoded_with_topology(
    vertex_nodes: &[DecodedInstruction],
    pixel_nodes: &[DecodedInstruction],
    abi: &Abi,
    topology: Topology,
) -> Result<Compiled, String> {
    if abi.root_slot >= FAULT_SLOT {
        return Err("root slot collides with graphics fault ABI".into());
    }
    for nodes in [vertex_nodes, pixel_nodes] {
        if nodes.is_empty()
            || nodes.len() > 4096
            || nodes[0].offset != 0
            || !matches!(
                nodes.last().map(|d| d.instruction),
                Some(Instruction::EndProgram)
            )
            || nodes.iter().any(|n| n.byte_len == 0)
            || nodes
                .windows(2)
                .any(|p| p[0].offset.checked_add(usize::from(p[0].byte_len)) != Some(p[1].offset))
        {
            return Err("invalid decoded graphics instruction stream".into());
        }
    }
    let vertex_analysis = analyse_vertex(vertex_nodes, None)?;
    let pixel = analyse_pixel(pixel_nodes)?;
    if vertex_analysis.stage.parameters != pixel.parameters {
        return Err(
            "vertex PARAM exports and pixel attr interpolation must cover the same slots".into(),
        );
    }
    let mut vertex_body = emit_vertex(vertex_nodes)?;
    let pixel_body = emit_pixel(pixel_nodes)?;
    let helpers =
        crate::native_wave64::phoenix_v32_helpers(&format!("{vertex_body}\n{pixel_body}"));
    let mut msl = header(abi, &pixel);
    msl.push_str(&helpers);
    let initial_sgprs = if let Some(desc) = &vertex_analysis.stage.descriptor {
        if desc.high > 105 {
            return Err("descriptor user SGPR pair outside ABI".into());
        }
        format!(
            "s[{lo}]=root[2]; svalid[{lo}]=true; s[{hi}]=root[3]; svalid[{hi}]=true;",
            lo = desc.low,
            hi = desc.high
        )
    } else {
        String::new()
    };
    let expected_params = (1u32 << vertex_analysis.stage.parameters) - 1;
    // The translated vertex shader becomes a helper taking the source
    // vertex id, so the triangle entry can call it once and the rect
    // wrapper three times. Its validity predicate and the fault publish
    // are unchanged from the previous inline entry.
    msl.push_str(
        "struct PhoenixV36VsResult {\n    PhoenixV36Varying out;\n    bool finished;\n    bool fault;\n    bool position_written;\n    uint param_mask;\n};\n",
    );
    let _ = writeln!(
        msl,
        "static inline bool phoenix_v36_vs_valid(PhoenixV36VsResult r) {{ return r.finished&&!r.fault&&r.position_written&&r.param_mask=={expected_params}u&&all(isfinite(r.out.position)); }}\n"
    );
    msl.push_str(
        "static inline PhoenixV36VsResult phoenix_v36_run_vertex(device const uint* root, ulong vid_source) {\n",
    );
    let vertex_register = vertex_analysis.stage.vertex_register.unwrap_or(0);
    let _ = writeln!(
        msl,
        "    uint v[256]={{0u}}; bool vvalid[256]={{false}};\n    uint s[128]={{0u}}; bool svalid[128]={{false}};\n    bool scc=false,scc_valid=false,finished=false,fault=false,position_written=false; uint param_mask=0u;\n    PhoenixV36Varying out={{}};\n    ulong guest_vertex=vid_source+ulong(root[1u]); if(guest_vertex>0xfffffffful) fault=true;\n    v[{vertex_register}]=uint(guest_vertex); vvalid[{vertex_register}]=true;\n    {initial_sgprs}\n    uint pc=0u;\n    for(uint fuel=0u;fuel<{MAX_STEPS}u&&!finished;fuel++) {{\n        switch(pc) {{\n"
    );
    vertex_body.push_str("        default: fault=true;finished=true;break;\n        }\n    }\n");
    msl.push_str(&vertex_body);
    msl.push_str(
        "    PhoenixV36VsResult result;\n    result.out=out; result.finished=finished; result.fault=fault; result.position_written=position_written; result.param_mask=param_mask;\n    return result;\n}\n",
    );
    if topology == Topology::RectList {
        msl.push_str(&emit_rect_helper(vertex_analysis.stage.parameters));
    }
    let _ = writeln!(
        msl,
        "vertex PhoenixV36Varying {VERTEX_ENTRY}(device const uint* root [[buffer({})]], device atomic_uint* status [[buffer({FAULT_SLOT})]], uint vid [[vertex_id]]) {{",
        abi.root_slot
    );
    match topology {
        Topology::Triangle => {
            msl.push_str(
                "    PhoenixV36VsResult r=phoenix_v36_run_vertex(root, ulong(vid));\n    PhoenixV36Varying out=r.out;\n",
            );
        }
        Topology::RectList => {
            msl.push_str(
                "    uint rect=vid/6u; uint slot=vid%6u;\n    ulong base=ulong(rect)*3ul;\n    PhoenixV36VsResult r0=phoenix_v36_run_vertex(root, base);\n    PhoenixV36VsResult r1=r0; r1.finished=false; r1.fault=true; r1.position_written=false; r1.param_mask=0u;\n    PhoenixV36VsResult r2=r1;\n    bool ok0=phoenix_v36_vs_valid(r0);\n    if(ok0) r1=phoenix_v36_run_vertex(root, base+1ul);\n    bool ok1=ok0&&phoenix_v36_vs_valid(r1);\n    if(ok1) r2=phoenix_v36_run_vertex(root, base+2ul);\n    PhoenixV36Varying out=phoenix_v36_rect_vertex(r0.out, r1.out, r2.out, slot);\n    bool ok=phoenix_v36_vs_valid(r0)&&phoenix_v36_vs_valid(r1)&&phoenix_v36_vs_valid(r2);\n",
            );
        }
    }
    let _ = writeln!(
        msl,
        "    if({}) {{ atomic_fetch_or_explicit(status,1u,memory_order_relaxed); out.position=float4(0.0,0.0,0.0,1.0); }}\n    return out;\n}}\n",
        if topology == Topology::RectList {
            "!ok||!all(isfinite(out.position))"
        } else {
            "!phoenix_v36_vs_valid(r)"
        }
    );
    let _ = writeln!(
        msl,
        "fragment PhoenixV36Color {PIXEL_ENTRY}(PhoenixV36Varying in [[stage_in]], device atomic_uint* status [[buffer({FAULT_SLOT})]]) {{\n    uint v[256]={{0u}}; bool vvalid[256]={{false}};\n    uint s[128]={{0u}}; bool svalid[128]={{false}};\n    bool finished=false,fault=false; uint color_written=0u;\n    PhoenixV36Color out={{}};\n    uint pc=0u;\n    for(uint fuel=0u;fuel<{MAX_STEPS}u&&!finished;fuel++) {{\n        switch(pc) {{\n"
    );
    msl.push_str(&pixel_body);
    msl.push_str("        default: fault=true;finished=true;break;\n        }\n    }\n");
    let _ = writeln!(
        msl,
        "    if(!finished||fault||color_written!={}u) {{ atomic_fetch_or_explicit(status,2u,memory_order_relaxed); discard_fragment(); }}\n    return out;\n}}",
        pixel.color_targets
    );
    Ok(Compiled {
        msl,
        vertex: vertex_analysis.stage,
        pixel,
        topology,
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
    validate_extents_with_address(vertex, stage, root, vertex_count, base_vertex, None)
}

pub fn validate_extents_with_address(
    vertex: &[u8],
    stage: &Stage,
    root: &[u8],
    vertex_count: u32,
    base_vertex: u32,
    address: Option<u64>,
) -> Result<(), String> {
    if stage.dynamic.is_empty() {
        return Err("no vertex-pulling accesses".into());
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
    let snapshots = scalar_snapshots(vertex, root, stage.descriptor.as_ref().zip(address))?;
    let last = u64::from(base_vertex)
        .checked_add(u64::from(vertex_count) - 1)
        .ok_or("vertex index overflow")?;
    if last > u64::from(u32::MAX) {
        return Err("vertex ID overflow".into());
    }
    for (offset, values) in &snapshots {
        let load = stage
            .dynamic
            .iter()
            .find(|load| load.offset == *offset)
            .ok_or("executed dynamic load has no provenance")?;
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
        if max > root.len() as u64 || max > u64::from(u32::MAX) + 1 {
            return Err(format!(
                "dynamic load reaches byte {max}, beyond the {} byte root resource",
                root.len()
            ));
        }
    }
    Ok(())
}

/// Byte extent a buffer descriptor's `NUM_RECORDS` field bounds its loads to.
///
/// The guide makes the unit of `NUM_RECORDS` depend on the stride and swizzle
/// state: bytes when the stride is zero or swizzle is disabled, otherwise
/// stride units (docs/shaders/rdna2-preparation.md). The generated Metal
/// helper `phoenix_descriptor` computes the same expression at run time.
fn descriptor_byte_extent(words: [u32; 4]) -> u64 {
    let stride = u64::from((words[1] >> 16) & 0xffff);
    let extent = u64::from(words[2]);
    if stride != 0 && words[1] >> 31 != 0 {
        extent.saturating_mul(stride)
    } else {
        extent
    }
}

/// Whether `bytes` beginning at `offset` lie inside the descriptor extent.
fn descriptor_in_range(extent: u64, offset: u64, bytes: u64) -> bool {
    offset <= extent && extent - offset >= bytes
}

/// The descriptor extent named by a descriptor quad in the SGPR bank, or
/// `None` when any of its four words is not derivable.
fn descriptor_extent_from_sgprs(s: &[Option<u32>], resource: u8) -> Option<u64> {
    let base = usize::from(resource);
    let words = [
        (*s.get(base)?)?,
        (*s.get(base + 1)?)?,
        (*s.get(base + 2)?)?,
        (*s.get(base + 3)?)?,
    ];
    Some(descriptor_byte_extent(words))
}

/// Evaluate the admitted uniform scalar program against the root bytes and
/// snapshot the SGPR bank when each dynamic buffer load executes.
fn scalar_snapshots(
    vertex: &[u8],
    root: &[u8],
    initial: Option<(&Descriptor, u64)>,
) -> Result<Vec<(usize, Vec<Option<u32>>)>, String> {
    let nodes = decode(vertex)?;
    scalar_snapshots_decoded(&nodes, root, initial)
}

/// [`scalar_snapshots`] over an already decoded stream.
fn scalar_snapshots_decoded(
    nodes: &[DecodedInstruction],
    root: &[u8],
    initial: Option<(&Descriptor, u64)>,
) -> Result<Vec<(usize, Vec<Option<u32>>)>, String> {
    // `None` means the value is not derivable from the bound root resource.
    // That is expected for the descriptor address words, which the host
    // resolves from the root binding instead of from shader arithmetic.
    let mut s: Vec<Option<u32>> = vec![None; 256];
    if let Some((d, address)) = initial {
        s[usize::from(d.low)] = Some(address as u32);
        s[usize::from(d.high)] = Some((address >> 32) as u32);
    }
    let mut scc: Option<bool> = None;
    let mut pc = 0usize;
    let mut snapshots = Vec::new();
    for _ in 0..MAX_STEPS {
        let node = nodes
            .get(pc)
            .ok_or("scalar program counter is out of range")?;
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
                let operands = (value(&s, src0), value(&s, src1));
                let (result, flag) = match operands {
                    (Some(a), Some(b)) => {
                        let result = scalar_alu_u32(op, a, b)?;
                        let flag = match op {
                            ScalarAluOp::AddU32 => a.overflowing_add(b).1,
                            ScalarAluOp::SubU32 => a.overflowing_sub(b).1,
                            _ => result != 0,
                        };
                        (Some(result), Some(flag))
                    }
                    _ => (None, None),
                };
                s[usize::from(dst)] = result;
                scc = flag;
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
                resource,
                soffset: None,
                dwords: 1,
            } => {
                let at = usize::try_from(offset).map_err(|_| "scalar offset")?;
                let bytes = root
                    .get(at..at.checked_add(4).ok_or("scalar offset")?)
                    .ok_or("scalar read exceeds the bound root resource")?;
                // Mirror the generated Metal bound: a component outside the
                // descriptor's NUM_RECORDS extent reads as zero. An extent the
                // host cannot derive keeps the root-only bound.
                let in_range = descriptor_extent_from_sgprs(&s, resource)
                    .is_none_or(|extent| descriptor_in_range(extent, at as u64, 4));
                s[usize::from(dst)] = Some(if in_range {
                    u32::from_le_bytes(bytes.try_into().map_err(|_| "scalar read")?)
                } else {
                    0
                });
            }
            Instruction::Branch { target } => {
                pc = index_of(nodes, target)?;
                continue;
            }
            Instruction::BranchSccNonzero { target } => {
                pc = match scc {
                    Some(true) => index_of(nodes, target)?,
                    Some(false) => pc + 1,
                    None => return Err("scalar branch condition is not derivable".into()),
                };
                continue;
            }
            Instruction::BranchSccZero { target } => {
                pc = match scc {
                    Some(true) => pc + 1,
                    Some(false) => index_of(nodes, target)?,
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
            Instruction::NativeBufferLoad3 { .. } | Instruction::NativeBufferLoad4Offset { .. } => {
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
    fn sparse_mixed_color_exports_preserve_attachment_indices() {
        let mut words = OBSERVED_PIXEL_WORDS[..16].to_vec();
        words.extend([0xf800144f, 0x00000100, 0xf800187f, 0x05040302, 0xbf810000]);
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let compile_words = |words: &[u32]| compile(&vertex, &bytes(words), &Abi::new(0));
        let compiled = compile_words(&words).unwrap();
        assert_eq!(compiled.pixel.color_targets, 0x90);
        assert_eq!(compiled.pixel.compressed_targets, 0x10);
        assert!(compiled.msl.contains("half4 color4 [[color(4)]]"));
        assert!(compiled.msl.contains("float4 color7 [[color(7)]]"));
        assert!(!compiled.msl.contains("[[color(0)]]"));
        assert!(compiled.msl.contains("out.color4=half4"));
        assert!(compiled.msl.contains("out.color7=as_type<float4>"));
        assert!(compiled.msl.contains("color_written!=144u"));
        for (first, last) in [
            (0xf8001c4f, 0xf800187f),
            (0xf800144f, 0xf800184f),
            (0xf800144f, 0xf800107f),
            (0xf800044f, 0xf800187f),
        ] {
            words[16] = first;
            words[18] = last;
            assert!(compile_words(&words).is_err());
        }
    }

    #[test]
    fn observed_pipeline_compiles() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let compiled = compile(&vertex, &pixel, &Abi::new(0)).expect("captured pipeline compiles");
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
    fn rect_list_wrapper_completes_in_output_space() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let compiled = compile_with_topology(&vertex, &pixel, &Abi::new(0), Topology::RectList)
            .expect("rect pipeline compiles");
        assert_eq!(compiled.topology, Topology::RectList);
        let msl = &compiled.msl;
        // Issued id -> rect/slot, three source runs of the extracted helper.
        assert!(msl.contains("uint rect=vid/6u; uint slot=vid%6u;"), "{msl}");
        assert!(msl.contains("phoenix_v36_run_vertex(root, base)"), "{msl}");
        assert!(
            msl.contains("phoenix_v36_run_vertex(root, base+1ul)"),
            "{msl}"
        );
        assert!(
            msl.contains("phoenix_v36_run_vertex(root, base+2ul)"),
            "{msl}"
        );
        assert!(
            msl.contains("phoenix_v36_rect_vertex(r0.out, r1.out, r2.out, slot)"),
            "{msl}"
        );
        // Plain triple: one positive shared w, no coincident pair.
        assert!(
            msl.contains("src1.position.w==src0.position.w&&src2.position.w==src0.position.w"),
            "{msl}"
        );
        assert!(msl.contains("src0.position.w>0.0"), "{msl}");
        // Corner detection: first vertex sharing x with one other and y
        // with the other, earlier corners excluded (oracle order).
        assert!(
            msl.contains(
                "bool corner0=plain&&((src0.position.x==src1.position.x&&src0.position.y==src2.position.y)||(src0.position.x==src2.position.x&&src0.position.y==src1.position.y));"
            ),
            "{msl}"
        );
        assert!(msl.contains("bool corner1=plain&&!corner0&&"), "{msl}");
        assert!(
            msl.contains("bool corner2=plain&&!corner0&&!corner1&&"),
            "{msl}"
        );
        // Fourth corner a+b-corner for the position and the float param.
        assert!(
            msl.contains("fourth.position=src1.position+src2.position-src0.position;"),
            "{msl}"
        );
        assert!(
            msl.contains("fourth.param0=src1.param0+src2.param0-src0.param0;"),
            "{msl}"
        );
        assert!(
            msl.contains("fourth.position=src2.position+src0.position-src1.position;"),
            "{msl}"
        );
        assert!(
            msl.contains("fourth.position=src0.position+src1.position-src2.position;"),
            "{msl}"
        );
        // Slot order per corner (oracle): corner0 (0,1,fourth)(0,fourth,2);
        // corner1 (0,1,2)(0,2,fourth); corner2 (0,1,2)(0,fourth,1);
        // no corner (0,1,2)(0,0,1) degenerate.
        assert!(
            msl.contains("PhoenixV36Varying third=src2; if(corner0) third=fourth;"),
            "{msl}"
        );
        assert!(
            msl.contains("PhoenixV36Varying fifth=fourth; if(corner1) fifth=src2;"),
            "{msl}"
        );
        assert!(
            msl.contains(
                "PhoenixV36Varying sixth=src1; if(corner0) sixth=src2; if(corner1) sixth=fourth;"
            ),
            "{msl}"
        );
        for line in [
            "if(slot==0u) return src0;",
            "if(slot==1u) return src1;",
            "if(slot==2u) return third;",
            "if(slot==3u) return src0;",
            "if(slot==4u) return fifth;",
            "return sixth;",
        ] {
            assert!(msl.contains(line), "missing {line} in {msl}");
        }
        // Source validity is required for every source vertex.
        assert!(
            msl.contains(
                "bool ok=phoenix_v36_vs_valid(r0)&&phoenix_v36_vs_valid(r1)&&phoenix_v36_vs_valid(r2);"
            ),
            "{msl}"
        );
        // Timeout guard: a failed source skips the remaining source runs;
        // fault-invalid sentinels keep `ok` false and the output degenerate.
        assert!(
            msl.contains("r1.finished=false; r1.fault=true; r1.position_written=false;"),
            "{msl}"
        );
        assert!(
            msl.contains("if(ok0) r1=phoenix_v36_run_vertex(root, base+1ul);"),
            "{msl}"
        );
        assert!(
            msl.contains("if(ok1) r2=phoenix_v36_run_vertex(root, base+2ul);"),
            "{msl}"
        );
    }

    #[test]
    fn triangle_entry_point_is_unchanged_by_rect_support() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let plain = compile(&vertex, &pixel, &Abi::new(0)).unwrap();
        let explicit =
            compile_with_topology(&vertex, &pixel, &Abi::new(0), Topology::Triangle).unwrap();
        assert_eq!(plain.topology, Topology::Triangle);
        assert_eq!(plain.msl, explicit.msl);
        assert!(
            !plain.msl.contains("phoenix_v36_rect_vertex"),
            "{}",
            plain.msl
        );
        assert!(!plain.msl.contains("vid/6u"), "{}", plain.msl);
        // The extracted helper takes the source vertex id as before.
        assert!(
            plain
                .msl
                .contains("phoenix_v36_run_vertex(root, ulong(vid))"),
            "{}",
            plain.msl
        );
        assert!(
            plain.msl.contains("phoenix_v36_vs_valid(r)"),
            "{}",
            plain.msl
        );
    }

    #[test]
    fn topology_raw_mapping_and_rect_counts() {
        assert_eq!(
            Topology::from_d3d12_topology_type(3),
            Some(Topology::Triangle)
        );
        assert_eq!(
            Topology::from_d3d12_topology_type(19),
            Some(Topology::RectList)
        );
        // 17 is the command-list rect topology, not a pipeline type.
        assert_eq!(Topology::from_d3d12_topology_type(17), None);
        assert_eq!(Topology::from_d3d12_topology_type(0), None);
        assert_eq!(rect_expanded_vertex_count(3), Some(6));
        assert_eq!(rect_expanded_vertex_count(0), Some(0));
        assert_eq!(rect_expanded_vertex_count(4), None);
        assert_eq!(rect_expanded_vertex_count(u32::MAX - 2), None);
        assert_eq!(rect_source_vertex_count(6), Some(3));
        assert_eq!(rect_source_vertex_count(12), Some(6));
        assert_eq!(rect_source_vertex_count(3), None);
    }

    #[test]
    fn legacy_mul_plain_only_with_finite_nonzero_constant() {
        // Guard truth table: exponent 1..=254 is plain-exact; 0 (zero or
        // subnormal) and 0xff (inf/NaN) are not.
        for (bits, plain) in [
            (0x3f80_0000u32, true), // 1.0
            (0xbf80_0000, true),    // -1.0
            (0x0080_0000, true),    // smallest normal, exponent 1
            (0x7f7f_ffff, true),    // largest finite, exponent 254
            (0x0000_0000, false),   // 0.0: legacy zero rule decides 0 * inf
            (0x8000_0000, false),   // -0.0
            (0x0000_0001, false),   // subnormal, exponent 0
            (0x7f80_0000, false),   // +inf, exponent 0xff
            (0x7fc0_0000, false),   // NaN
        ] {
            assert_eq!(
                legacy_mul_constant_is_plain_exact(VectorSource::Immediate(bits)),
                plain,
                "{bits:#010x}"
            );
        }
        assert!(!legacy_mul_constant_is_plain_exact(VectorSource::Register(
            0
        )));

        let pixel = |factor: VectorSource| {
            vec![
                Instruction::InterpolateMove {
                    dst: 0,
                    parameter: 2,
                    attribute: 0,
                    component: 0,
                },
                Instruction::VectorAlu {
                    op: VectorAluOp::MulLegacyF32,
                    dst: 1,
                    src0: factor,
                    src1: 0,
                },
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [1, 1, 1, 1],
                },
                Instruction::EndProgram,
            ]
            .into_iter()
            .enumerate()
            .map(|(i, instruction)| DecodedInstruction {
                offset: i * 4,
                byte_len: 4,
                instruction,
            })
            .collect::<Vec<_>>()
        };
        let accepted = pixel(VectorSource::Immediate(0x3f80_0000));
        analyse_pixel(&accepted).expect("guarded legacy multiply is admitted");
        let body = emit_pixel(&accepted).expect("guarded legacy multiply emits");
        assert!(
            body.contains("as_type<float>(0x3f800000u)*as_type<float>"),
            "{body}"
        );
        for factor in [
            VectorSource::Immediate(0x7f80_0000),
            VectorSource::Immediate(0),
            VectorSource::Register(0),
        ] {
            let rejected = pixel(factor);
            assert!(analyse_pixel(&rejected).is_err(), "{factor:?}");
            assert!(emit_pixel(&rejected).is_err(), "{factor:?}");
        }
    }

    #[test]
    fn pixel_read_of_unwritten_vgpr_is_refused() {
        // ViceViewerVI fxdb lesson (Fxdb.Parse): a slot naming a missing
        // program is refused as none, never aliased to unrelated state.
        // The pixel analogue: reading a VGPR no earlier instruction wrote
        // must be refused at compile time, not emitted as a fragment that
        // only faults/discards at run time.
        let nodes = |program: Vec<Instruction>| {
            program
                .into_iter()
                .enumerate()
                .map(|(i, instruction)| DecodedInstruction {
                    offset: i * 4,
                    byte_len: 4,
                    instruction,
                })
                .collect::<Vec<_>>()
        };
        let interp = Instruction::InterpolateMove {
            dst: 0,
            parameter: 2,
            attribute: 0,
            component: 0,
        };
        let export = |sources: [u8; 4]| Instruction::Export {
            target: ExportTarget::RenderTarget {
                index: 0,
                done: true,
            },
            sources,
        };
        // Accepted chain: interp writes v0, cvt reads v0/v0 and writes v1,
        // the plain export reads only v1.
        let accepted = nodes(vec![
            interp,
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                dst: 1,
                src0: VectorSource::Register(0),
                src1: 0,
            },
            export([1, 1, 1, 1]),
            Instruction::EndProgram,
        ]);
        analyse_pixel(&accepted).expect("written pixel chain is admitted");
        emit_pixel(&accepted).expect("written pixel chain emits");

        for rejected in [
            // cvt reads unwritten v9 as src1.
            nodes(vec![
                interp,
                Instruction::VectorAlu {
                    op: VectorAluOp::CvtPkrtzF16F32,
                    dst: 1,
                    src0: VectorSource::Register(0),
                    src1: 9,
                },
                export([1, 1, 1, 1]),
                Instruction::EndProgram,
            ]),
            // Legacy multiply with a plain-exact constant (guard passes)
            // still refuses an unwritten src1.
            nodes(vec![
                interp,
                Instruction::VectorAlu {
                    op: VectorAluOp::MulLegacyF32,
                    dst: 1,
                    src0: VectorSource::Immediate(0x3f80_0000),
                    src1: 9,
                },
                export([1, 1, 1, 1]),
                Instruction::EndProgram,
            ]),
            // Plain export reads unwritten v9.
            nodes(vec![interp, export([9, 0, 0, 0]), Instruction::EndProgram]),
            // Compressed export reads unwritten v9.
            nodes(vec![
                interp,
                Instruction::NativeCompressedExport {
                    target: 0,
                    sources: [0, 9],
                    done: true,
                    valid_mask: true,
                },
                Instruction::EndProgram,
            ]),
        ] {
            assert!(analyse_pixel(&rejected).is_err(), "{rejected:?}");
            assert!(emit_pixel(&rejected).is_err(), "{rejected:?}");
        }
    }

    #[test]
    fn truncated_program_is_rejected() {
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        assert!(compile(&[], &pixel, &Abi::new(0)).is_err());
    }

    fn node_stream(program: Vec<Instruction>) -> Vec<DecodedInstruction> {
        program
            .into_iter()
            .enumerate()
            .map(|(index, instruction)| DecodedInstruction {
                offset: index * 4,
                byte_len: 4,
                instruction,
            })
            .collect()
    }

    /// A vertex stream that loads a scalar through descriptor quad 0 and then
    /// performs one dynamic dwordx3 load, so the scalar bank is snapshotted.
    fn descriptor_load_stream(scalar_offset: u32, num_records: u32) -> Vec<DecodedInstruction> {
        use ScalarSource::{Immediate as I, Register as S};
        use VectorSource::{Register as V, Scalar as G};
        node_stream(vec![
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 0,
                src: S(8),
            },
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 1,
                src: S(9),
            },
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 2,
                src: I(num_records),
            },
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 3,
                src: I(0),
            },
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 5,
                src: I(1),
            },
            Instruction::ScalarBufferLoad {
                dst: 6,
                resource: 0,
                offset: scalar_offset,
                soffset: None,
                dwords: 1,
            },
            Instruction::VectorBinaryMixedVop3 {
                op: VectorBinaryVop3Op::MulLoU32,
                dst: 10,
                src0: G(5),
                src1: V(0),
            },
            Instruction::VectorAlu {
                op: VectorAluOp::AddNcU32,
                dst: 10,
                src0: G(6),
                src1: 10,
            },
            Instruction::NativeBufferLoad3 {
                dst: 11,
                address: 10,
                resource: 0,
            },
            Instruction::EndProgram,
        ])
    }

    /// The bound resource bytes (no packet header; the host validator reads
    /// the resource directly, the generated Metal packet prepends the header).
    fn descriptor_root() -> Vec<u8> {
        let mut root = vec![0u8; 64];
        root[0..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        root[4..8].copy_from_slice(&0x0bad_f00du32.to_le_bytes());
        root
    }

    fn descriptor_quad() -> Descriptor {
        Descriptor {
            sgpr: 0,
            low: 8,
            high: 9,
            smem: vec![0, 4],
            dynamic: true,
        }
    }

    fn scalar_word_at(stream: &[DecodedInstruction], word: u8) -> Option<u32> {
        let root = descriptor_root();
        let descriptor = descriptor_quad();
        let snapshots =
            scalar_snapshots_decoded(stream, &root, Some((&descriptor, 0x1234_5678))).unwrap();
        let (_, state) = snapshots
            .iter()
            .find(|(offset, _)| *offset == 32)
            .expect("dynamic load executes");
        state[usize::from(word)]
    }

    #[test]
    fn zero_descriptor_extent_zero_fills_buffer_loads() {
        // NUM_RECORDS (descriptor word 2) is zero, so every component is out
        // of range even though the root stream holds data at that offset.
        assert_eq!(scalar_word_at(&descriptor_load_stream(0, 0), 6), Some(0));
    }

    #[test]
    fn descriptor_extent_bounds_loads_at_the_last_component() {
        // Extent 4 bytes admits the first dword only: offset 0 reads the
        // root word, offset 4 is zero-filled.
        assert_eq!(
            scalar_word_at(&descriptor_load_stream(0, 4), 6),
            Some(0xdead_beef)
        );
        assert_eq!(scalar_word_at(&descriptor_load_stream(4, 4), 6), Some(0));
        assert_eq!(
            scalar_word_at(&descriptor_load_stream(4, 8), 6),
            Some(0x0bad_f00d)
        );
    }

    #[test]
    fn generated_loads_use_the_descriptor_extent() {
        let vertex = bytes(OBSERVED_VERTEX_WORDS);
        let pixel = bytes(OBSERVED_PIXEL_WORDS);
        let compiled = compile(&vertex, &pixel, &Abi::new(0)).unwrap();
        for line in [
            "static inline bool phoenix_v36_in_range(uint extent, uint offset, uint bytes) {",
            "if (stride != 0u && (s[r+1u] >> 31) != 0u) { extent *= ulong(stride); }",
            "if (!phoenix_v36_in_range(extent, offset, 4u)) { return 0u; }",
            "if (phoenix_v36_in_range(extent, offset, 4u)) { result.x = root[first]; }",
            "if (count > 1u && phoenix_v36_in_range(extent, offset, 8u)) { result.y = root[first + 1u]; }",
            "if (count > 2u && phoenix_v36_in_range(extent, offset, 12u)) { result.z = root[first + 2u]; }",
            "if (count > 3u && phoenix_v36_in_range(extent, offset, 16u)) { result.w = root[first + 3u]; }",
            "uint extent=phoenix_descriptor(root,s,svalid,0u,fault);",
            "phoenix_v36_root_word(root, extent, 0u, fault)",
            "phoenix_v36_root_dwords(root, extent, phoenix_vread(v,vvalid,",
        ] {
            assert!(
                compiled.msl.contains(line),
                "missing {line} in {}",
                compiled.msl
            );
        }
    }
}

/// ABI packet for a live root SRV. Padding is transport-only; the actual
/// mapped extent is visible to the generated bounds checks.
pub fn root_packet(bytes: &[u8], base_vertex: u32, guest_address: u64) -> Result<Vec<u8>, String> {
    let extent =
        u32::try_from(bytes.len()).map_err(|_| "root exceeds the 32-bit byte extent ABI")?;
    if extent == 0 || guest_address >> 48 != 0 || guest_address & 3 != 0 {
        return Err("invalid root resource address or extent".into());
    }
    let capacity = bytes.len().checked_add(19).ok_or("root packet overflow")? & !3;
    let mut out = Vec::new();
    out.try_reserve_exact(capacity)
        .map_err(|_| "root packet allocation")?;
    for word in [
        extent,
        base_vertex,
        guest_address as u32,
        (guest_address >> 32) as u32,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(bytes);
    out.resize(capacity, 0);
    Ok(out)
}
