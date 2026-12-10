// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write;

use xenora_decoder::{
    DecodedInstruction, ExportTarget, Instruction, InterpolationPhase, PackedSelect,
    VectorF16TernaryVop3Op, VectorF16Vop3Op, VectorPackedOp, VectorSource, VectorUnaryOp,
};

use super::{
    Architecture, Binary, CompileError, CompiledShader, Value, VectorBinary, VectorLowering,
    VectorUnary, decode_fixture, unary_expression, vector_expression,
};

/// Entry point of the translated vertex stage.
pub const VERTEX_ENTRY_POINT: &str = "xenora_vertex";
/// Entry point of the translated pixel stage.
pub const PIXEL_ENTRY_POINT: &str = "xenora_pixel";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Vertex,
    Pixel,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Pixel => "pixel",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Float4Input {
    Position,
    Color,
}

/// A 32-bit vertex attribute component format supported by the explicit
/// graphics ABI. Each decoded component occupies one VGPR; packed formats share one input word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexFormat {
    Float32,
    Float32x2,
    Float32x3,
    Float32x4,
    Uint32,
    Uint32x2,
    Uint32x3,
    Uint32x4,
    Unorm8x4,
    Uint8x4,
    Snorm8x4,
    Sint8x4,
}

impl VertexFormat {
    /// Number of 32-bit components the format fills.
    pub const fn components(self) -> u8 {
        match self {
            Self::Float32 | Self::Uint32 => 1,
            Self::Float32x2 | Self::Uint32x2 => 2,
            Self::Float32x3 | Self::Uint32x3 => 3,
            Self::Float32x4 | Self::Uint32x4 | Self::Unorm8x4 | Self::Uint8x4 | Self::Snorm8x4 | Self::Sint8x4 => 4,
        }
    }

    /// Size of the format in bytes.
    pub const fn byte_width(self) -> u32 {
        if self.is_packed_rgba8() { 4 } else { 4 * self.components() as u32 }
    }

    /// Packed RGBA8 formats occupy one dword, but initialize four VGPRs.
    pub const fn is_packed_rgba8(self) -> bool {
        matches!(self, Self::Unorm8x4 | Self::Uint8x4 | Self::Snorm8x4 | Self::Sint8x4)
    }

    /// Lower one packed component into the float-typed SSA representation
    /// used by this compiler. Integer components preserve their raw bits.
    /// `word` is an internal MSL expression for an aligned uint load.
    pub fn packed_rgba8_component_msl(self, word: &str, component: u8) -> Option<String> {
        if !self.is_packed_rgba8() || component >= 4 { return None; }
        let shift = u32::from(component) * 8;
        let byte = format!("(({word} >> {shift}u) & 255u)");
        let signed = format!("(as_type<int>({byte} << 24u) >> 24)");
        Some(match self {
            Self::Unorm8x4 => format!("(float({byte}) / 255.0f)"),
            Self::Uint8x4 => format!("as_type<float>({byte})"),
            Self::Snorm8x4 => format!("max(-1.0f, float({signed}) / 127.0f)"),
            Self::Sint8x4 => format!("as_type<float>({signed})"),
            _ => return None,
        })
    }
}

/// How often a vertex buffer advances for a draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputRate {
    PerVertex,
    PerInstance,
}

/// One bound vertex buffer in the explicit graphics ABI.
///
/// `slot` is the Metal vertex buffer index. The caller supplies the buffer
/// bytes for that slot at draw time; the translator does not assume a console
/// register assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBuffer {
    pub slot: u8,
    pub stride: u32,
    pub step_rate: InputRate,
}

/// One vertex attribute copied into consecutive vertex VGPRs at entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexAttribute {
    /// First destination VGPR.
    pub vgpr: u8,
    /// Vertex buffer slot that holds the attribute.
    pub buffer: u8,
    /// Byte offset inside one vertex record.
    pub offset: u32,
    pub format: VertexFormat,
}

/// A 32-bit scalar register initialized from a bound constant buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarConstant {
    pub sgpr: u8,
    /// Metal buffer slot of the constant buffer.
    pub slot: u8,
    /// Word index inside the constant buffer.
    pub word: u32,
}

/// A four-SGPR buffer descriptor used by `s_buffer_load_*`.
///
/// The translator does not interpret the descriptor's hardware fields. The
/// caller names the SGPR quad and the constant buffer that supplies the
/// addressed words, so an authored fixture or a validated console pipeline can
/// state the contract explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarBuffer {
    pub sgpr: u8,
    pub slot: u8,
}

/// A constant buffer bound to a Metal buffer slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstantBuffer {
    pub slot: u8,
    /// Declared size in bytes. Must be a nonzero multiple of four.
    pub size: u32,
}

/// Maps an image resource and sampler register pair to Metal texture and
/// sampler slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBinding {
    pub resource: u8,
    pub sampler: u8,
    pub texture: u8,
    pub sampler_index: u8,
}

/// Explicit, validated graphics stage ABI metadata.
///
/// The ABI states every input the translated shaders may read: vertex buffers,
/// initial SGPRs, scalar buffer descriptors and sampled textures. Empty
/// metadata initializes nothing, so a shader that reads an unlisted input is
/// rejected instead of being given an invented console register assignment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphicsAbi {
    pub vertex_buffers: Vec<VertexBuffer>,
    pub vertex_attributes: Vec<VertexAttribute>,
    pub constant_buffers: Vec<ConstantBuffer>,
    pub scalar_constants: Vec<ScalarConstant>,
    pub scalar_buffers: Vec<ScalarBuffer>,
    /// PHOENIX_V60_INDEXED_CBV: descriptor SGPRs with a typed 16-byte CBV index contract.
    /// The caller supplies a 64 KiB zero-extended snapshot of the live table CBV.
    pub indexed_cbvs: Vec<u8>,
    pub texture_bindings: Vec<TextureBinding>,
    /// PHOENIX_V70_DESC_LIFETIME: timed descriptor materialization map
    /// (destination SGPR, tag code, Metal slot). Static transfers encode
    /// their origin index (<64); dynamic transfers encode 64+per-destination
    /// sequence. The lifter rebinds a reused quad to the slot materialized
    /// at each tag instead of the first ABI entry for that SGPR.
    pub descriptor_origin_slots: Vec<(u8, u8, u8)>,
}

impl GraphicsAbi {
    /// The historical synthetic ABI: VGPR0-3 read one clip-space float4 from
    /// vertex buffer 0, VGPR4-7 read one float4 from buffer 1, and
    /// `image_sample_*` reads resource `s[0:7]` through sampler `s[8:11]`.
    pub fn synthetic() -> Self {
        Self {
            vertex_buffers: vec![
                VertexBuffer {
                    slot: 0,
                    stride: 16,
                    step_rate: InputRate::PerVertex,
                },
                VertexBuffer {
                    slot: 1,
                    stride: 16,
                    step_rate: InputRate::PerVertex,
                },
            ],
            vertex_attributes: vec![
                VertexAttribute {
                    vgpr: 0,
                    buffer: 0,
                    offset: 0,
                    format: VertexFormat::Float32x4,
                },
                VertexAttribute {
                    vgpr: 4,
                    buffer: 1,
                    offset: 0,
                    format: VertexFormat::Float32x4,
                },
            ],
            constant_buffers: Vec::new(),
            scalar_constants: Vec::new(),
            scalar_buffers: Vec::new(),
            indexed_cbvs: Vec::new(),
            descriptor_origin_slots: Vec::new(),
            texture_bindings: vec![TextureBinding {
                resource: 0,
                sampler: 8,
                texture: 0,
                sampler_index: 0,
            }],
        }
    }

    fn is_synthetic(&self) -> bool {
        self == &Self::synthetic()
    }
}

pub fn validate_graphics_abi(abi: &GraphicsAbi) -> Result<(), CompileError> {
    let fail = |reason| Err(CompileError::GraphicsAbi { reason });

    let mut slots = [false; 32];
    for buffer in &abi.constant_buffers {
        if usize::from(buffer.slot) >= slots.len() {
            return fail("constant buffer slot exceeds 31");
        }
        if slots[usize::from(buffer.slot)] {
            return fail("graphics ABI binding slots are not unique");
        }
        slots[usize::from(buffer.slot)] = true;
        if buffer.size == 0 || !buffer.size.is_multiple_of(4) {
            return fail("constant buffer size must be a nonzero multiple of four");
        }
    }
    for buffer in &abi.vertex_buffers {
        if usize::from(buffer.slot) >= slots.len() {
            return fail("vertex buffer slot exceeds 31");
        }
        if slots[usize::from(buffer.slot)] {
            return fail("graphics ABI binding slots are not unique");
        }
        slots[usize::from(buffer.slot)] = true;
        if buffer.stride == 0 || !buffer.stride.is_multiple_of(4) {
            return fail("vertex buffer stride must be a nonzero multiple of four");
        }
    }

    let mut filled = [false; 256];
    for attribute in &abi.vertex_attributes {
        let Some(buffer) = abi
            .vertex_buffers
            .iter()
            .find(|buffer| buffer.slot == attribute.buffer)
        else {
            return fail("vertex attribute names an undeclared vertex buffer");
        };
        if !attribute.offset.is_multiple_of(4) {
            return fail("vertex attribute offset must be a multiple of four");
        }
        let end = attribute
            .offset
            .checked_add(attribute.format.byte_width())
            .ok_or(CompileError::GraphicsAbi {
                reason: "vertex attribute range overflows",
            })?;
        if end > buffer.stride {
            return fail("vertex attribute reads past the declared stride");
        }
        for component in 0..attribute.format.components() {
            let register = usize::from(attribute.vgpr) + usize::from(component);
            if register >= filled.len() {
                return fail("vertex attribute writes past v255");
            }
            if filled[register] {
                return fail("vertex attribute VGPR ranges overlap");
            }
            filled[register] = true;
        }
    }

    let mut scalars = [false; 256];
    for constant in &abi.scalar_constants {
        let Some(buffer) = abi
            .constant_buffers
            .iter()
            .find(|buffer| buffer.slot == constant.slot)
        else {
            return fail("scalar constant names an undeclared constant buffer");
        };
        let end = constant
            .word
            .checked_mul(4)
            .and_then(|start| start.checked_add(4))
            .ok_or(CompileError::GraphicsAbi {
                reason: "scalar constant word overflows",
            })?;
        if end > buffer.size {
            return fail("scalar constant reads past the declared constant buffer");
        }
        if scalars[usize::from(constant.sgpr)] {
            return fail("scalar register is initialized more than once");
        }
        scalars[usize::from(constant.sgpr)] = true;
    }
    for buffer in &abi.scalar_buffers {
        let Some(constant) = abi
            .constant_buffers
            .iter()
            .find(|constant| constant.slot == buffer.slot)
        else {
            return fail("scalar buffer names an undeclared constant buffer");
        };
        if constant.size == 0 {
            return fail("scalar buffer constant buffer is empty");
        }
        if u16::from(buffer.sgpr) + 4 > 256 {
            return fail("scalar buffer descriptor exceeds s255");
        }
        // PHOENIX_V70_DESC_LIFETIME: the identical quad may be bound to
        // several slots for sequential rematerialization (timed tags
        // rebind it), but only when every entry participates in the timed
        // origin map. Partial overlaps and constant overlaps still reject.
        let duplicate = abi.scalar_buffers.iter().filter(|b| b.sgpr == buffer.sgpr).count() > 1;
        if duplicate
            && !abi.descriptor_origin_slots.iter().any(|(sgpr, _, slot)| *sgpr == buffer.sgpr && *slot == buffer.slot) {
            return fail("scalar buffer descriptor overlaps an initialized scalar");
        }
        for register in usize::from(buffer.sgpr)..usize::from(buffer.sgpr) + 4 {
            if scalars[register] {
                let from_constant = abi.scalar_constants.iter().any(|c| usize::from(c.sgpr) == register);
                // PHOENIX_V70_DESC_LIFETIME: overlaps between two timed
                // descriptor entries (identical or partially overlapping
                // quads from sequential rematerialization) are resolved by
                // timed tags; untimed overlaps still reject.
                let timed = |slot: u8| abi.descriptor_origin_slots.iter().any(|&(_, _, s)| s == slot);
                let other_timed = abi.scalar_buffers.iter().any(|b| {
                    b.slot != buffer.slot && usize::from(b.sgpr) <= register && register < usize::from(b.sgpr) + 4 && timed(b.slot)
                });
                // Constant overlap is sequential reuse when this entry is
                // timed (the tag rewrites the quad after entry constants
                // have been consumed; the lifter still rejects a constant
                // read after materialization through its unbound checks).
                if !timed(buffer.slot) && (from_constant || !duplicate && !other_timed) {
                    return fail("scalar buffer descriptor overlaps an initialized scalar");
                }
                if from_constant && !timed(buffer.slot) {
                    return fail("scalar buffer descriptor overlaps an initialized scalar");
                }
            }
            scalars[register] = true;
        }
    }

    for (i,&r) in abi.indexed_cbvs.iter().enumerate(){
        if r%4!=0||r>100||abi.indexed_cbvs[..i].contains(&r){return fail("V60 invalid indexed CBV register");}
        let Some(binding)=abi.scalar_buffers.iter().find(|b|b.sgpr==r) else{return fail("V60 indexed CBV has no scalar descriptor binding");};
        if !abi.constant_buffers.iter().any(|b|b.slot==binding.slot&&b.size==65536){return fail("V60 indexed CBV snapshot must be 64 KiB");}
    }
    for (index, binding) in abi.texture_bindings.iter().enumerate() {
        if binding.texture > 31 || binding.sampler_index > 31 {
            return fail("texture or sampler slot exceeds 31");
        }
        // PHOENIX_V70_DESC_LIFETIME: the same (resource, sampler) pair may
        // map to several texture slots for sequential SRV rematerialization;
        // timed tags resolve which slot is live at each sample.
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    // PHOENIX_V65_SCALAR_SSA: integer data, retained as raw dword SSA values.
    ScalarAlu(xenora_decoder::ScalarAluOp, Value, Value),
    DynamicCbvWord { slot:u8, byte_offset:Value, displacement:u32 },
    IndexedCbvLoad { slot:u8,index:Value,component:u8 },
    VertexInput(Float4Input, u8),
    /// A vertex attribute fetched from an explicit ABI vertex buffer.
    VertexAttribute {
        buffer: u8,
        stride: u32,
        offset: u32,
        format: VertexFormat,
        component: u8,
        step_rate: InputRate,
    },
    /// A scalar register initialized from a constant buffer.
    UniformConstant {
        slot: u8,
        word: u32,
    },
    /// A completed `s_buffer_load_*` word from an explicit scalar buffer.
    BufferLoad {
        slot: u8,
        word: u32,
    },
    Constant(u32),
    Interpolate(u8, u8),
    /// PHOENIX_V70_BARYCENTRIC: pixel VGPR0/1 hardware barycentric inputs
    /// (component 0 = I, 1 = J). Seeded at lift entry so direct reads of
    /// v0/v1 resolve instead of failing as uninitialized. Component order
    /// follows the in-repo VGPR0=I/VGPR1=J convention; numeric GPU
    /// verification against Metal barycentric_coord is a follow-up fixture.
    Barycentric(u8),
    ExportHalf(Value, bool),
    Binary(Binary, Value, Value),
    /// A VOP1 unary operation on the raw dword bits of one value. The result
    /// stays in a dword SSA slot and is reinterpreted with `as_type` by the
    /// operations that need a floating-point value.
    Unary(VectorUnary, Value),
    /// A VOP2 integer or bitwise operation on the raw dword bits of two
    /// values, kept in a dword SSA slot like `Unary`.
    IntegerBinary(VectorBinary, Value, Value),
    IntegerTernary(super::VectorTernary, Value, Value, Value),
    /// A VOP2 binary16 fused multiply-add whose addend is the old
    /// destination value.
    F16Fma(Value, Value, Value),
    F32Reciprocal(Value), // PHOENIX_V59_RCP
    F32Sqrt(Value), // PHOENIX_V70_SQRT
    F32Cos(Value), // V77-D: v_cos_f32 (radians)
    F32Sin(Value), // V77-D: v_sin_f32 (radians)
    /// PHOENIX_V71_OMOD: VOP3 CLAMP output modifier (applied after OMOD):
    /// clamp to [0,1] with NaN -> 0, matching AMD float clamp semantics.
    F32ClampUnit(Value),
    // PHOENIX_V59_LANE_MASK: full EXEC, lane-local predicate only.
    F32Predicate(xenora_decoder::VectorCompareOp,Value,Value),
    LaneSelect(Value,Value,Value),
    // V77-D loop support: a backward conditional branch lowers to a
    // structured MSL do-while. LoopPhi declares a mutable variable before
    // the loop (init value), LoopBegin opens the block, LoopUpdate assigns
    // carried values at the backedge, LoopBackedge breaks or repeats.
    LoopPhi { init: Value },
    LoopBegin,
    LoopUpdate { target: Value, source: Value },
    LoopBackedge { predicate: Value, continue_when_nonzero: bool },
    F32SourceModifier(Value,bool,bool), // PHOENIX_V62_MIXED_F32
    F32Fma(Value, Value, Value,u8,u8),
    F32Triple(Value, Value, Value,u8,u8,u8), // PHOENIX_V51_MASK_RESOURCE
 // PHOENIX_V50_SHADER_RESOURCE_RECOVERY
    /// A VOP3 three-source binary16 minimum.
    F16Min3(Value, Value, Value),
    /// A VOP3 three-source binary16 maximum.
    F16Max3(Value, Value, Value),
    /// A VOP3 three-source binary16 median.
    F16Med3(Value, Value, Value),
    /// A packed 16-bit integer operation with default selection and clamp
    /// fields; the third operand is the multiply-add addend when present.
    PackedInteger {
        op: VectorPackedOp,
        first: Value,
        second: Value,
        third: Option<Value>,
        select: PackedSelect,
    },
    /// A packed integer dot product with default fields.
    PackedDot(VectorPackedOp, Value, Value, Value),
    /// A packed binary16 operation on dword values with the default
    /// OP_SEL/OP_SEL_HI pairing, no clamp and no per-half negate.
    PackedF16 {
        op: VectorPackedOp,
        first: Value,
        second: Value,
        third: Option<Value>,
        low_neg: u8,
        high_neg: u8,
        select: PackedSelect,
    },
    Sample2d {
        lod: Option<Value>,
        u: Value,
        v: Value,
        texture_index: u8,
        sampler_index: u8,
    },
    // PHOENIX_V55_OPERANDS: implicit derivatives are evaluated by the fragment pipeline.
    Sample2dImplicit { u: Value, v: Value, texture_index: u8, sampler_index: u8 },
    // V77-D: NSA2 implicit-LOD sample of a 2D-array texture.
    Sample2dArray { u: Value, v: Value, array: Value, texture_index: u8, sampler_index: u8 },
    // PHOENIX_V70_IMAGE_LOAD: integer texel read (MIMG image_load), no
    // sampler or filtering; coordinates are raw texel indices.
    TexelLoad { u: Value, v: Value, slice: Option<Value>, texture_index: u8 },
    /// PHOENIX_V70_DIM5_ARRAY: TFE fail flag for a 2D-array texel load
    /// (1.0 when any coordinate is out of bounds, else 0.0).
    TexelLoadFail { u: Value, v: Value, slice: Value, texture_index: u8 },
    // PHOENIX_V70_EXEC_CMP: per-lane integer equality predicate (1.0/0.0),
    // the s_cmp/v_cmp EXEC-mask form consumed by BranchExecZero regions.
    IntEquality(Value, Value),
    SampleChannel {
        sample: Value,
        component: u8,
    },
}

struct Export {
    offset: usize,
    values: [Value; 4],
    /// Whether a color export carries the DONE flag. Position exports always
    /// carry it and parameter exports never do in the bounded contract.
    done: bool,
}

#[derive(Default)]
struct StageIr {
    values: Vec<(Option<usize>, Op)>,
    position: Option<Export>,
    parameters: [Option<Export>; 8],
    colors: [Option<Export>; 4],
    depth: Option<Export>,
}

impl StageIr {
    fn push(&mut self, offset: Option<usize>, op: Op) -> Value {
        let value = Value(self.values.len());
        self.values.push((offset, op));
        value
    }
}

/// Compiles a linked synthetic gfx1030 pipeline with one through four
/// contiguous RGBA8 color attachments.
///
/// Vertex VGPRs 0–3 receive one clip-space position from buffer 0 and VGPRs 4–7
/// receive one color from buffer 1. Each buffer contains one float4 per
/// vertex. Pixel VGPRs 0 and 1 are reserved for the I and J barycentric
/// coordinates. Adjacent interpolation pairs for PARAM0 lower to Metal's
/// center-perspective interpolation under this ABI. Vertex FP32 addition and
/// multiplication use separate operations and require the backend's safe and
/// precise Metal math modes.
pub fn compile_graphics(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
) -> Result<CompiledShader, CompileError> {
    compile_graphics_with_abi(architecture, vertex, pixel, &GraphicsAbi::synthetic())
}

/// Compiles a linked gfx1030 pipeline against explicit, validated ABI
/// metadata. The synthetic ABI used by [`compile_graphics`] is exactly
/// [`GraphicsAbi::synthetic`].
///
/// The ABI must name every input the stages read. The translator refuses
/// vertex VGPRs that no attribute initializes, SGPRs that no constant or
/// buffer binding initializes, and image samples whose resource/sampler pair
/// is not mapped to a Metal texture and sampler.
pub fn compile_graphics_with_abi(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    abi: &GraphicsAbi,
) -> Result<CompiledShader, CompileError> {
    compile_graphics_with_stage_abi(architecture, vertex, pixel, abi, abi)
}

// PHOENIX_V43_STAGE_ABI
/// Translate independently declared VS and PS scalar/resource namespaces.
/// Metal stream slots remain globally named: a shared slot denotes the same
/// backing bytes, never two stage-local buffers with different contents.
pub fn compile_graphics_with_stage_abi(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    vertex_abi: &GraphicsAbi,
    pixel_abi: &GraphicsAbi,
) -> Result<CompiledShader, CompileError> {
    validate_graphics_abi(vertex_abi)?;
    validate_graphics_abi(pixel_abi)?;
    for cb in &pixel_abi.constant_buffers {
        if vertex_abi.vertex_buffers.iter().any(|v| v.slot == cb.slot) ||
            vertex_abi.constant_buffers.iter().any(|v| v.slot == cb.slot && v.size != cb.size) {
            return Err(CompileError::GraphicsAbi { reason: "stage buffer slot collision" });
        }
    }
    let synthetic = vertex_abi.is_synthetic() && pixel_abi.is_synthetic();
    let compile_stage = |stage: Stage, bytes: &[u8], abi: &GraphicsAbi| {
        let result = decode_fixture(architecture, bytes).and_then(|decoded| {
            let lifted = lift(stage, &decoded, bytes.len(), abi, synthetic)?;
            Ok((decoded, lifted))
        });
        result.map_err(|error| CompileError::GraphicsStage {
            stage: stage.name(),
            error: Box::new(error),
        })
    };
    let (vertex_decoded, vertex) = compile_stage(Stage::Vertex, vertex, vertex_abi)?;
    let (pixel_decoded, pixel) = compile_stage(Stage::Pixel, pixel, pixel_abi)?;
    let position = vertex.position.as_ref().ok_or(CompileError::GraphicsLink {
        reason: "vertex stage requires a POS0 export",
    })?;
    let color_mask = pixel
        .colors
        .iter()
        .enumerate()
        .fold(0u8, |mask, (index, export)| {
            mask | u8::from(export.is_some()) << index
        });
    if color_mask & 1 == 0 {
        return Err(CompileError::GraphicsLink {
            reason: "pixel stage requires an MRT0 export",
        });
    }
    if color_mask & (color_mask + 1) != 0 {
        return Err(CompileError::GraphicsLink {
            reason: "pixel MRT exports must be contiguous from MRT0",
        });
    }
    let color_count = usize::from(color_mask.count_ones() as u8);
    let final_export_offset = pixel.colors[..color_count]
        .iter()
        .flatten()
        .chain(&pixel.depth)
        .map(|export| export.offset)
        .max()
        .expect("contiguous color export");
    for export in pixel.colors[..color_count]
        .iter()
        .flatten()
        .chain(&pixel.depth)
    {
        if export.done != (export.offset == final_export_offset) {
            return Err(CompileError::GraphicsLink {
                reason: "pixel DONE must be set only on the final MRT or MRTZ export",
            });
        }
    }
    let exported_parameters = vertex
        .parameters
        .iter()
        .enumerate()
        .fold(0u16, |mask, (index, export)| {
            mask | u16::from(export.is_some()) << index
        });
    let interpolated_attributes = pixel.values.iter().fold(0u16, |mask, (_, op)| match op {
        Op::Interpolate(attribute, _) => mask | (1 << attribute),
        _ => mask,
    });
    // PHOENIX_V70_LINKAGE: every interpolated attribute must be exported,
    // but the vertex stage may export parameters the pixel stage does not
    // consume (guest VS shaders export PARAM0-4 while a PS interpolates a
    // subset). Metal links stage_in fields by location; unmatched vertex
    // outputs are simply not read.
    if exported_parameters & interpolated_attributes != interpolated_attributes {
        return Err(CompileError::GraphicsLink {
            reason: "vertex PARAM0-7 exports do not cover pixel interpolation attributes",
        });
    }
    let interpolates = interpolated_attributes != 0;
    let uses_barycentric = pixel.values.iter().any(|(_, op)| matches!(op, Op::Barycentric(_)));

    let has_sampling = pixel
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Sample2d { .. } | Op::Sample2dImplicit { .. } | Op::Sample2dArray { .. } | Op::TexelLoad { .. }));

    let mut disassembly = String::new();
    for (name, instructions) in [("vertex", vertex_decoded), ("pixel", pixel_decoded)] {
        let _ = writeln!(disassembly, "{name}:");
        for instruction in instructions {
            let _ = writeln!(disassembly, "{instruction}");
        }
    }

    let mut ir = String::from("vertex:\n");
    let mut msl = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    let packed_f16 = uses_packed_f16(&vertex) || uses_packed_f16(&pixel);
    let integer_to_half = uses_integer_to_half(&vertex) || uses_integer_to_half(&pixel);
    let half_fract = uses_half_fract(&vertex) || uses_half_fract(&pixel);
    let half_binary = uses_half_binary(&vertex) || uses_half_binary(&pixel);
    if packed_f16 || integer_to_half || half_fract || half_binary {
        msl.push_str(super::F16_CLASSIFY_HELPERS);
        msl.push('\n');
    }
    if packed_f16 || half_binary {
        msl.push_str(super::F16_ARITHMETIC_HELPERS);
        msl.push('\n');
    }
    if uses_half_ldexp(&vertex) || uses_half_ldexp(&pixel) {
        msl.push_str(super::F16_LDEXP_HELPERS);
        msl.push('\n');
    }
    if uses_half_med3(&vertex) || uses_half_med3(&pixel) {
        msl.push_str(super::F16_MED3_HELPERS);
        msl.push('\n');
    }
    if packed_f16 {
        msl.push_str(super::F16_PACKED_HELPERS);
        msl.push('\n');
    }
    if integer_to_half {
        msl.push_str(super::F16_INTEGER_HELPERS);
        msl.push('\n');
    }
    if uses_half_conversion(&vertex) || uses_half_conversion(&pixel) {
        msl.push_str(super::F16_CONVERSION_HELPERS);
        msl.push('\n');
    }
    if uses_half_rounding(&vertex) || uses_half_rounding(&pixel) {
        msl.push_str(super::F16_ROUNDING_HELPERS);
        msl.push('\n');
    }
    if half_fract {
        msl.push_str(super::F16_FRACT_HELPERS);
        msl.push('\n');
    }
    if uses_f32_fract(&vertex) || uses_f32_fract(&pixel) {
        msl.push_str(super::F32_FRACT_HELPERS);
        msl.push('\n');
    }
    if uses_float_int(&vertex) || uses_float_int(&pixel) {
        msl.push_str(super::FLOAT_INT_HELPERS);
        msl.push('\n');
    }
    if [&vertex,&pixel].iter().any(|stage|stage.values.iter().any(|(_,op)|matches!(op,Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32,_,_)))){
        msl.push_str(super::PKRTZ_HELPERS);msl.push('\n');
    }
    if uses_dots(&vertex) || uses_dots(&pixel) {
        msl.push_str(super::DOT_HELPERS);
        msl.push('\n');
    }
    msl.push_str("struct VertexOutput {\n    float4 position [[position]];\n");
    for (index, export) in vertex.parameters.iter().enumerate() {
        if export.is_some() {
            let _ = writeln!(
                msl,
                "    float4 parameter{index} [[user(locn{index}), center_perspective]];"
            );
        }
    }
    let _ = write!(msl, "}};\n\n");
    if synthetic {
        let _ = write!(
            msl,
            "vertex VertexOutput {VERTEX_ENTRY_POINT}(\n    uint vertex_id [[vertex_id]],\n    device const float4* positions [[buffer(0)]],\n    device const float4* colors [[buffer(1)]]) {{\n"
        );
    } else {
        let mut params = vec![
            "uint vertex_id [[vertex_id]]".to_string(),
            "uint instance_id [[instance_id]]".to_string(),
        ];
        for buffer in &vertex_abi.vertex_buffers {
            if vertex_abi
                .vertex_attributes
                .iter()
                .any(|attribute| attribute.buffer == buffer.slot)
            {
                params.push(format!(
                    "device const uint* vertex_buffer{slot} [[buffer({slot})]]",
                    slot = buffer.slot
                ));
            }
        }
        for buffer in &vertex_abi.constant_buffers {
            params.push(format!(
                "constant uint* scalar_buffer{slot} [[buffer({slot})]]",
                slot = buffer.slot
            ));
        }
        let _ = writeln!(
            msl,
            "vertex VertexOutput {VERTEX_ENTRY_POINT}(\n    {}\n) {{",
            params.join(",\n    ")
        );
    }
    emit_values(&vertex, &mut ir, &mut msl);
    msl.push_str("    VertexOutput output;\n");
    emit_export(position, "pos0", "output.position", &mut ir, &mut msl);
    for (index, parameter) in vertex.parameters.iter().enumerate() {
        if let Some(parameter) = parameter {
            let target = format!("param{index}");
            let field = format!("output.parameter{index}");
            emit_export(parameter, &target, &field, &mut ir, &mut msl);
        }
    }
    msl.push_str("    return output;\n}\n\nstruct PixelOutput {\n");
    for index in 0..color_count {
        let _ = writeln!(msl, "    float4 color{index} [[color({index})]];");
    }
    if pixel.depth.is_some() {
        msl.push_str("    float depth [[depth(any)]];\n");
    }
    msl.push_str("};\n\n");
    let mut params = Vec::new();
    if interpolates {
        params.push("VertexOutput input [[stage_in]]".to_string());
    }
    if uses_barycentric {
        params.push("float3 barycentric [[barycentric_coord]]".to_string());
    }
    if synthetic {
        if has_sampling {
            params.push("texture2d<float, access::sample> tex0 [[texture(0)]]".to_string());
            params.push("sampler samp0 [[sampler(0)]]".to_string());
        }
    } else {
        if has_sampling {
            let mut array_textures: std::collections::BTreeSet<u8> = pixel
                .values
                .iter()
                .filter_map(|(_, op)| match op {
                    Op::TexelLoad { slice: Some(_), texture_index, .. } => Some(*texture_index),
                    Op::TexelLoadFail { texture_index, .. } => Some(*texture_index),
                    Op::Sample2dArray { texture_index, .. } => Some(*texture_index),
                    _ => None,
                })
                .collect();
            for (_, op) in &pixel.values {
                match op {
                    Op::Sample2d { texture_index, .. }
                    | Op::Sample2dImplicit { texture_index, .. } => {
                        array_textures.remove(texture_index);
                    }
                    _ => {}
                }
            }
            params.extend(phoenix_v374_sample_parameters_with_array(
                &pixel_abi.texture_bindings,
                &array_textures,
            ));
        }
        for buffer in &pixel_abi.constant_buffers {
            params.push(format!(
                "constant uint* scalar_buffer{slot} [[buffer({slot})]]",
                slot = buffer.slot
            ));
        }
    }
    let param_str = params.join(",\n    ");
    let param_decl = if params.is_empty() {
        String::new()
    } else if params.len() == 1 {
        param_str
    } else {
        format!("\n    {param_str}")
    };
    let _ = writeln!(
        msl,
        "fragment PixelOutput {PIXEL_ENTRY_POINT}({param_decl}) {{"
    );
    ir.push_str("pixel:\n");
    emit_values(&pixel, &mut ir, &mut msl);
    msl.push_str("    PixelOutput output;\n");
    for (index, color) in pixel.colors.iter().enumerate() {
        if let Some(color) = color {
            let target = format!("mrt{index}");
            let field = format!("output.color{index}");
            emit_export(color, &target, &field, &mut ir, &mut msl);
        }
    }
    if let Some(depth) = &pixel.depth {
        let [depth_value, _, _, _] = depth.values;
        let _ = writeln!(ir, "{:04x}: export.f32 mrtz, {depth_value}", depth.offset);
        let _ = writeln!(msl, "    output.depth = {depth_value};");
    }
    msl.push_str("    return output;\n}\n");
    let mut used_sampler_slots: Vec<u8> = pixel
        .values
        .iter()
        .filter_map(|(_, op)| match op {
            Op::Sample2d { sampler_index, .. }
            | Op::Sample2dImplicit { sampler_index, .. }
            | Op::Sample2dArray { sampler_index, .. } => Some(*sampler_index),
            _ => None,
        })
        .collect();
    used_sampler_slots.sort_unstable();
    used_sampler_slots.dedup();
    Ok(CompiledShader {
        disassembly,
        ir,
        msl,
        compute_output: None,
        used_sampler_slots,
    })
}

/// Whether the graphics stages accept a VOP1 unary form. The half and
/// binary32/integer conversions, the bit operations and the binary32 rounding
/// forms are accepted; other unary forms are left to the compute path.
fn graphics_unary(op: VectorUnaryOp) -> bool {
    matches!(
        op,
        VectorUnaryOp::NotB32
            | VectorUnaryOp::BfrevB32
            | VectorUnaryOp::FfbhU32
            | VectorUnaryOp::FfblB32
            | VectorUnaryOp::FfbhI32
            | VectorUnaryOp::TruncF32
            | VectorUnaryOp::CeilF32
            | VectorUnaryOp::RndneF32
            | VectorUnaryOp::FloorF32
            | VectorUnaryOp::CvtF32I32
            | VectorUnaryOp::CvtF32U32
            | VectorUnaryOp::CvtF32Ubyte0
            | VectorUnaryOp::CvtF32Ubyte1
            | VectorUnaryOp::CvtF32Ubyte2
            | VectorUnaryOp::CvtF32Ubyte3
            | VectorUnaryOp::ConvertF16ToF32
            | VectorUnaryOp::ConvertF32ToF16
            | VectorUnaryOp::ConvertU16ToF16
            | VectorUnaryOp::ConvertI16ToF16
            | VectorUnaryOp::ConvertF16ToU16
            | VectorUnaryOp::ConvertF16ToI16
            | VectorUnaryOp::ConvertF32ToU32
            | VectorUnaryOp::ConvertF32ToI32
            | VectorUnaryOp::ConvertRpiF32ToI32
            | VectorUnaryOp::ConvertFlrF32ToI32
            | VectorUnaryOp::ConvertI4ToF32
            | VectorUnaryOp::TruncateF16
            | VectorUnaryOp::FloorF16
            | VectorUnaryOp::CeilingF16
            | VectorUnaryOp::RoundNearestEvenF16
            | VectorUnaryOp::SatPackU8I16
            | VectorUnaryOp::FractF16
            | VectorUnaryOp::FrexpMantF16
            | VectorUnaryOp::FrexpExpI16F16
            | VectorUnaryOp::FractF32
            | VectorUnaryOp::FrexpMantF32
            | VectorUnaryOp::FrexpExpI32F32
    )
}

/// Whether any emitted value needs the packed binary16 helper blocks.
fn uses_packed_f16(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::PackedF16 { .. }))
}

/// Whether any emitted value widens or narrows binary16.
fn uses_half_conversion(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertF16ToF32
                    | VectorUnary::ConvertF32ToF16
                    | VectorUnary::ConvertF16ToU16
                    | VectorUnary::ConvertF16ToI16,
                _
            )
        )
    })
}

/// Whether any emitted value converts a 16-bit integer to binary16.
fn uses_integer_to_half(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertU16ToF16 | VectorUnary::ConvertI16ToF16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the integer dot-product helper block.
fn uses_dots(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::PackedDot(..)))
}

/// Whether any emitted value needs the binary16 median helper.
fn uses_half_med3(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::F16Med3(..)))
}

/// Whether any emitted value needs the binary16 power-of-two scaling helper.
fn uses_half_ldexp(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_ldexp_f16()
        )
    })
}

/// Whether any emitted value needs the binary16 arithmetic helpers.
fn uses_half_binary(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| match op {
        Op::Binary(Binary::Vector(operation), _, _) => operation.is_f16(),
        Op::F16Fma(..) | Op::F16Min3(..) | Op::F16Max3(..) | Op::F16Med3(..) => true,
        _ => false,
    })
}

/// Whether any emitted value needs the binary16 integral-rounding helpers.
fn uses_half_rounding(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::TruncateF16
                    | VectorUnary::FloorF16
                    | VectorUnary::CeilingF16
                    | VectorUnary::RoundNearestEvenF16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary16 fract/frexp helper block.
fn uses_half_fract(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::FractF16 | VectorUnary::FrexpMantF16 | VectorUnary::FrexpExpI16F16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary32 fract/frexp helper block.
fn uses_f32_fract(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::FractF32 | VectorUnary::FrexpMantF32 | VectorUnary::FrexpExpI32F32,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary32/integer conversion helpers.
fn uses_float_int(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertF32ToU32
                    | VectorUnary::ConvertF32ToI32
                    | VectorUnary::ConvertRpiF32ToI32
                    | VectorUnary::ConvertFlrF32ToI32
                    | VectorUnary::ConvertI4ToF32,
                _
            )
        )
    })
}


// PHOENIX_V70_VGPR_EFFECTS: conservative VGPR read/write spans for the
// straight-line lifter. Used by interpolation phase lifetimes (a pending
// first phase must not be clobbered) and pixel VGPR0/VGPR1 liveness (the
// barycentric inputs may be overwritten only after their last read).
// An unrecognized shape reports reads as incomplete and writes as the full
// register file, so callers stay conservative.
fn phoenix_v70_source_reads(source: VectorSource, out: &mut Vec<u8>) {
    if let VectorSource::Register(r) = source { out.push(r); }
}

fn phoenix_v70_vgpr_reads(instruction: Instruction) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    match instruction {
        Instruction::VectorUnaryVop3 { src, .. } => out.push(src),
        Instruction::VectorUnary { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorPackF16Vop3 { src0, src1, .. }
        | Instruction::VectorLdexpF16Vop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorF16TernaryVop3 { src0, src1, src2, .. } => { phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out); }
        Instruction::VectorF16AluVop3 { src0, src1, dst, .. } => { phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); if matches!(instruction, Instruction::VectorF16AluVop3 { op: xenora_decoder::VectorF16Vop3Op::FmacF16, .. }) { out.push(dst); } }
        Instruction::VectorPackedFloatVop3 { src0, src1, .. }
        | Instruction::VectorPackedVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorPackedFloatTernaryVop3 { src0, src1, src2, .. }
        | Instruction::VectorPackedMadVop3 { src0, src1, src2, .. }
        | Instruction::VectorPackedDotVop3 { src0, src1, src2, .. } => out.extend([src0, src1, src2]),
        Instruction::MoveB32 { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorAlu { src0, src1, .. } => { phoenix_v70_source_reads(src0, &mut out); out.push(src1); }
        Instruction::VectorBinaryMixedVop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorIntegerMixedVop3 { src0, src1, src2, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out);
        }
        Instruction::VectorIntegerTernaryVop3 { src0, src1, src2, .. } => out.extend([src0, src1, src2]),
        Instruction::VectorFloatAluVop3 { src0, src1, .. }
        | Instruction::NativeBinaryF32Vop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::NativeFmaF32 { sources, .. } => {
            for source in sources { phoenix_v70_source_reads(source, &mut out); }
        }
        Instruction::NativeFmacF32 { dst, src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); out.push(dst);
        }
        Instruction::NativeFloatTriple { sources, .. } => out.extend(sources),
        Instruction::NativeFloatTripleMixed { sources, .. } => {
            for source in sources { phoenix_v70_source_reads(source, &mut out); }
        }
        Instruction::NativeRcpF32 { src, .. } | Instruction::NativeSqrtF32 { src, .. }
        | Instruction::NativeCosF32 { src, .. } | Instruction::NativeSinF32 { src, .. }
        | Instruction::NativeReadFirstLane { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::NativeCmpVop3Mixed { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorCompare { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::BufferLoad { index, .. } => out.push(index),
        Instruction::ImageSampleLz { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::ImageLoad { coord, array_coord, .. } => {
            out.extend([coord, coord.wrapping_add(1)]);
            if let Some(z) = array_coord { out.push(z); }
        }
        Instruction::ImageSampleL { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::NativeImageSample2d { coords, .. } => out.extend(coords),
        Instruction::NativeImageSample2dArray { coords, .. } => out.extend(coords),
        Instruction::Export { sources, .. } => out.extend(sources),
        Instruction::NativeCompressedExport { sources, .. } => out.extend(sources),
        Instruction::Interpolate { coordinate, .. } => out.push(coordinate),
        Instruction::InterpolateMove { .. }
        | Instruction::ScalarUnary { .. } | Instruction::ScalarAlu { .. }
        | Instruction::ScalarPointerLoad { .. } | Instruction::ScalarBufferLoad { .. }
        | Instruction::NativeScalarPointerLoadReg { .. }
        | Instruction::NativeMaskLogic { .. } | Instruction::NativeMaskPair { .. }
        | Instruction::ScalarNop { .. } | Instruction::VectorNop
        | Instruction::InstructionPrefetch { .. }
        | Instruction::WaitLoad | Instruction::WaitStore | Instruction::WaitScalarLoad
        | Instruction::NativeWaitCounts { .. } | Instruction::EndProgram => {}
        // PHOENIX_V71_LIVENESS_COMPLETE: every remaining variant has a
        // modeled read set; the catch-all poison (pixel_last_read = MAX)
        // must never fire for decoded programs, or v0/v1 writes after
        // their last real read are refused wholesale.
        Instruction::NativeScalarAddF32 { .. } | Instruction::NativeCndmaskImmediate { .. }
        | Instruction::NativeNullMove | Instruction::ScalarCompare { .. } | Instruction::ScalarCselectB64 { .. }
        | Instruction::ScalarBitTest { .. } | Instruction::ScalarImmediate { .. }
        | Instruction::ScalarImmediateCompare { .. } | Instruction::Barrier
        | Instruction::Branch { .. } | Instruction::BranchSccZero { .. }
        | Instruction::BranchSccNonzero { .. } | Instruction::BranchExecZero { .. }
        | Instruction::BranchExecNonzero { .. } | Instruction::BranchVccZero { .. }
        | Instruction::BranchVccNonzero { .. } => {}
        Instruction::VectorAluVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorSwap { dst, src, .. } => out.extend([src, dst]),
        Instruction::NativeReadLane { src, .. } => out.push(src),
        Instruction::NativeCmpxEqU32 { src, .. } => out.push(src),
        Instruction::NativeCmpxEqU32Mixed { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::NativeCmpxF32 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::NativeExpF32 { src, .. } | Instruction::NativeLogF32 { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorBinaryVop3 { src0, src1, .. }
        | Instruction::VectorCarryVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorCndmaskVop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorTernaryVop3 { src0, src1, src2, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out);
        }
        Instruction::VectorCompareVop3 { src0, src1, .. } | Instruction::VectorCompareVop3Pair { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::BufferStore { index, .. } | Instruction::TypedBufferLoad { index, .. }
        | Instruction::TypedBufferStore { index, .. } | Instruction::BufferAtomicAdd { index, .. }
        | Instruction::BufferAtomicCmpSwap { index, .. } => out.push(index),
        Instruction::FlatLoadDword { addr, .. } | Instruction::FlatLoadDwordx4 { addr, .. }
        | Instruction::GlobalLoadDword { addr, .. } | Instruction::GlobalLoadDwordx4 { addr, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
        }
        Instruction::FlatStoreDword { addr, data, .. } | Instruction::GlobalStoreDword { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.push(data);
        }
        Instruction::FlatStoreDwordx4 { addr, data, .. } | Instruction::GlobalStoreDwordx4 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2), data.wrapping_add(3)]);
        }
        Instruction::ScratchLoadUbyte { addr, .. } | Instruction::ScratchLoadSbyte { addr, .. }
        | Instruction::ScratchLoadUshort { addr, .. } | Instruction::ScratchLoadSshort { addr, .. }
        | Instruction::ScratchLoadDword { addr, .. } | Instruction::ScratchLoadDwordx2 { addr, .. }
        | Instruction::ScratchLoadDwordx3 { addr, .. } | Instruction::ScratchLoadDwordx4 { addr, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
        }
        Instruction::ScratchStoreByte { addr, data, .. } | Instruction::ScratchStoreShort { addr, data, .. }
        | Instruction::ScratchStoreDword { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.push(data);
        }
        Instruction::ScratchStoreDwordx2 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.extend_from_slice(&[data, data.wrapping_add(1)]);
        }
        Instruction::ScratchStoreDwordx3 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2)]);
        }
        Instruction::ScratchStoreDwordx4 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2), data.wrapping_add(3)]);
        }
        Instruction::NativeBufferLoad4Offset { address, .. } | Instruction::NativeBufferLoad3 { address, .. } => out.push(address),
        Instruction::NativeImageStore { data, coords, dmask, .. } => {
            out.extend(coords);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::NativeSampleArrayL { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::NativeGather4Lz { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::ImageLoadMip { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::ImageStore { data, coord, dmask, .. } => {
            out.extend([coord, coord.wrapping_add(1)]);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::ImageStoreMip { data, coord, dmask, .. } => {
            out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::ImageGetResInfo { coord, .. } => out.push(coord),
        Instruction::ImageSampleB { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::ImageSampleD { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2), coord.wrapping_add(3), coord.wrapping_add(4), coord.wrapping_add(5)]),
        Instruction::ImageGather4 { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::DataShareSwizzle { data, .. } => out.push(data),
        Instruction::DataShareWriteAddTid { data0, .. } => out.push(data0),
        Instruction::DataShareReadAddTid { .. } => {}
        Instruction::DataShareWrite { addr, data0, .. } | Instruction::DataSharePermute { addr, data0, .. }
        | Instruction::DataShareWriteNarrow { addr, data0, .. } | Instruction::DataShareWriteD16High { addr, data0, .. }
        | Instruction::DataShareWriteWide { addr, data0, .. } | Instruction::DataShareAtomicAdd { addr, data0, .. }
        | Instruction::DataShareAtomicAddReturn { addr, data0, .. } | Instruction::DataShareAtomicAddF32 { addr, data0, .. }
        | Instruction::DataShareAtomicBitwise { addr, data0, .. } | Instruction::DataShareAtomicMinMax { addr, data0, .. }
        | Instruction::DataShareAtomicArithmetic { addr, data0, .. } => { out.push(addr); out.push(data0); }
        Instruction::DataShareWrite2 { addr, data0, data1, .. } | Instruction::DataShareWrite2Wide { addr, data0, data1, .. } => {
            out.extend([addr, data0, data1]);
        }
        Instruction::DataShareRead { addr, .. } | Instruction::DataShareReadNarrow { addr, .. }
        | Instruction::DataShareReadD16 { addr, .. } | Instruction::DataShareReadWide { addr, .. }
        | Instruction::DataShareRead2 { addr, .. } | Instruction::DataShareRead2Wide { addr, .. } => out.push(addr),
        Instruction::DataShareAtomicExchange { addr, data0, data1, .. } => {
            out.push(addr); out.push(data0);
            if let Some(d1) = data1 { out.push(d1); }
        }
        Instruction::DataShareAtomicExchange2 { addr, data0, data1, .. } => out.extend([addr, data0, data1]),
        _ => return (out, false),
    }
    (out, true)
}

fn phoenix_v70_vgpr_write_span(instruction: Instruction) -> Option<(u8, u16)> {
    use Instruction::*;
    Some(match instruction {
        VectorUnaryVop3 { dst, .. } | VectorUnary { dst, .. }
        | VectorPackF16Vop3 { dst, .. } | VectorLdexpF16Vop3 { dst, .. }
        | VectorF16TernaryVop3 { dst, .. } | VectorF16AluVop3 { dst, .. }
        | VectorPackedFloatVop3 { dst, .. } | VectorPackedFloatTernaryVop3 { dst, .. }
        | VectorPackedVop3 { dst, .. } | VectorPackedMadVop3 { dst, .. }
        | VectorPackedDotVop3 { dst, .. } | MoveB32 { dst, .. }
        | VectorAlu { dst, .. } | VectorBinaryMixedVop3 { dst, .. }
        | VectorIntegerMixedVop3 { dst, .. } | VectorIntegerTernaryVop3 { dst, .. }
        | VectorFloatAluVop3 { dst, .. } | NativeBinaryF32Vop3 { dst, .. }
        | NativeFmaF32 { dst, .. } | NativeFmacF32 { dst, .. }
        | NativeFloatTriple { dst, .. } | NativeFloatTripleMixed { dst, .. }
        | NativeRcpF32 { dst, .. } | NativeSqrtF32 { dst, .. } | NativeCosF32 { dst, .. } | NativeSinF32 { dst, .. } | NativeCndmaskImmediate { dst, .. }
        | Interpolate { dst, .. } | InterpolateMove { dst, .. } => (dst, 1),
        BufferLoad { data, .. } => (data, 4),
        ImageSampleLz { dst, dmask, .. } | ImageSampleL { dst, dmask, .. }
        | NativeImageSample2d { dst, dmask, .. } | NativeImageSample2dArray { dst, dmask, .. } => (dst, dmask.count_ones() as u16),
        ImageLoad { dst, dmask, tfe, .. } => (dst, dmask.count_ones() as u16 + u16::from(tfe)),
        Export { .. } | NativeCompressedExport { .. } | VectorCompare { .. } | NativeCmpVop3Mixed { .. }
        | NativeNullMove | NativeReadFirstLane { .. } | ScalarUnary { .. } | ScalarAlu { .. }
        | ScalarPointerLoad { .. } | ScalarBufferLoad { .. }
        | NativeScalarPointerLoadReg { .. }
        | NativeMaskLogic { .. } | NativeMaskPair { .. }
        | ScalarNop { .. } | VectorNop | InstructionPrefetch { .. }
        | WaitLoad | WaitStore | WaitScalarLoad | NativeWaitCounts { .. }
        | BranchVccZero { .. } | BranchVccNonzero { .. } | BranchExecZero { .. }
        | BranchExecNonzero { .. } | BranchSccZero { .. } | BranchSccNonzero { .. }
        | Branch { .. }
        | EndProgram => return None,
        _ => (0, 256),
    })
}

/// PHOENIX_V70_EXEC_REGION: one structured divergent block opened by
/// BranchExecZero after an EXEC-setting compare. Values written inside are
/// merged at the branch target with a per-lane select on the predicate.
struct ExecFrame {
    predicate: Value,
    /// PHOENIX_V70_CMP_MIXED: BranchVccNonzero executes its block when the
    /// predicate is zero, so the merge select operands swap.
    invert: bool,
    target: usize,
    saved: [Option<Value>; 256],
    written: [bool; 256],
}

/// V77-D loop support: state for one backward conditional branch lowered
/// to a structured do-while. Carried registers become mutable phi
/// variables declared before the loop; the body is lifted once.
struct LoopState {
    header: usize,
    vgpr_phis: Vec<(u8, Value)>,
    scalar_phis: Vec<(u8, Value)>,
    frame_depth: usize,
}

fn lift(
    stage: Stage,
    decoded: &[DecodedInstruction],
    length: usize,
    abi: &GraphicsAbi,
    synthetic: bool,
) -> Result<StageIr, CompileError> {
    let mut ir = StageIr::default();
    let mut registers = [None; 256];
    if stage == Stage::Vertex {
        if synthetic {
            let (positions, remaining) = registers.split_at_mut(4);
            for (slots, input) in [
                (positions, Float4Input::Position),
                (&mut remaining[..4], Float4Input::Color),
            ] {
                for (component, register) in slots.iter_mut().enumerate() {
                    *register = Some(ir.push(None, Op::VertexInput(input, component as u8)));
                }
            }
        } else {
            for attribute in &abi.vertex_attributes {
                for component in 0..attribute.format.components() {
                    let register = usize::from(attribute.vgpr) + usize::from(component);
                    if register >= registers.len() {
                        return Err(CompileError::GraphicsAbi {
                            reason: "vertex attribute writes past v255",
                        });
                    }
                    if registers[register].is_some() {
                        return Err(CompileError::GraphicsAbi {
                            reason: "vertex attribute VGPR ranges overlap",
                        });
                    }
                    registers[register] = Some(ir.push(
                        None,
                        Op::VertexAttribute {
                            buffer: attribute.buffer,
                            stride: abi
                                .vertex_buffers
                                .iter()
                                .find(|buffer| buffer.slot == attribute.buffer)
                                .expect("validated vertex buffer")
                                .stride,
                            offset: attribute.offset,
                            format: attribute.format,
                            component,
                            step_rate: abi
                                .vertex_buffers
                                .iter()
                                .find(|buffer| buffer.slot == attribute.buffer)
                                .expect("validated vertex buffer")
                                .step_rate,
                        },
                    ));
                }
            }
        }
    }

    let mut scalar_values: [Option<(u8, u32)>; 256] = [None; 256];
    let mut scalar_from_buffer = [false; 256];
    let mut scalar_immediate: [Option<u32>;256]=[None;256];
    // Computed uniform SSA definitions coexist with the old constant and
    // fixed-word sources. Exactly one representation may be live per SGPR.
    let mut scalar_computed: [Option<Value>;256]=[None;256];
    for constant in &abi.scalar_constants {
        scalar_values[usize::from(constant.sgpr)] = Some((constant.slot, constant.word));
    }
    let mut scalar_pending = [false; 256];
    // PHOENIX_V70_UNKNOWN_SCALAR: entry user-data SGPRs the ABI does not
    // bind as constants (compact-root words, system registers) read as
    // unknown-but-present values. MOV/ALU chains over them stay unknown
    // and may only die unused; any data consumption still errors through
    // the existing unbound checks. Pending loads remain hard errors.
    let mut scalar_unknown = [false; 256];
    // PHOENIX_V70_DESC_LIFETIME: per-SGPR descriptor consumption. A timed
    // transfer (or raw load) materializes a quad (consumed=false); each
    // typed consumer marks its span consumed. EXEC saves may reuse a quad
    // only after its last consumer, never while it is pending or live.
    let mut desc_consumed = [false; 256];
    // PHOENIX_V70_DESC_LIFETIME: Metal slot of the descriptor quad most
    // recently materialized by a timed tag at each SGPR (see
    // GraphicsAbi::descriptor_origin_slots).
    let mut live_slot: [Option<u8>; 256] = [None; 256];
    // PHOENIX_V70_DESC_LIFETIME: texture slot most recently materialized
    // at each resource SGPR (8-word tags), for sequential SRV reuse.
    let mut live_texture: [Option<u8>; 256] = [None; 256];
    let mut saved_exec=[false;53];
    // V77-D: per-lane predicate value carried by a saved mask pair
    // (exec copy = 1.0; andn2 exec,~cmp save = 1-cmp), consumed when
    // the pair is moved into VCC for a branch.
    let mut mask_pair_predicate: [Option<Value>; 53] = [None; 53];
    let mut exec_expanded=false;

    // PHOENIX_V70_INTERPOLATION: first-phase results are in flight.
    // Cell storage lets the per-iteration read closure observe them without
    // borrow conflicts with the phase arms that update them.
    let pending_interp: [std::cell::Cell<Option<(u8, u8)>>; 256] =
        std::array::from_fn(|_| std::cell::Cell::new(None));
    // PHOENIX_V70_PIXEL_VGPR_LIVENESS: byte offset of the last read of each
    // reserved pixel input VGPR. Per AMD's public RDNA ISA
    // (SPI_PS_INPUT_ENA/ADDR): VGPR0/1 = PERSP_SAMPLE I/J, VGPR2/3 =
    // PERSP_CENTER I/J. usize::MAX when a read shape is unrecognized, so
    // the input stays live for the whole program.
    let mut pixel_last_read = [0usize; 4];
    // PHOENIX_V70_BARYCENTRIC: VGPR0-3 read before any write (the hardware
    // barycentric inputs). Seeded below only when actually read.
    let mut bary_read = [false; 4];
    if stage == Stage::Pixel {
        // Flow-sensitive: only reads before the first write consume the
        // original barycentric input; later reads see the new definition.
        let mut written = [false; 4];
        for node in decoded {
            let (reads, complete) = phoenix_v70_vgpr_reads(node.instruction);
            if !complete { pixel_last_read = [usize::MAX; 4]; bary_read = [true; 4]; break; }
            // Interpolation coordinates always consume the hardware
            // barycentric input: the lifter maps the pair to rasterizer
            // interpolation and ignores the source register, so a prior
            // write must not make such a read invisible here.
            let hardware_read = matches!(node.instruction, Instruction::Interpolate { .. });
            // V77-D: interpolation coordinate sources do not consume the
            // VGPR value (the rasterizer supplies I/J directly), so they
            // neither seed nor reserve the register. Only genuine data
            // reads before the first write count. This admits guest code
            // that writes v0/v1 between interpolation phases.
            for &r in &reads {
                if r < 4 && !hardware_read && !written[usize::from(r)] {
                    pixel_last_read[usize::from(r)] = pixel_last_read[usize::from(r)].max(node.offset);
                    bary_read[usize::from(r)] = true;
                }
            }
            if let Some((dst, span)) = phoenix_v70_vgpr_write_span(node.instruction) {
                for r in u16::from(dst)..u16::from(dst).saturating_add(span).min(4) {
                    written[usize::from(r)] = true;
                }
            }
        }
    }
    // PHOENIX_V70_BARYCENTRIC: seed only inputs the program actually
    // reads before writing, so unaffected shaders keep identical IR.
    // Writes still obey pixel_reserved liveness computed above.
    if stage == Stage::Pixel {
        if bary_read[0] {
            registers[0] = Some(ir.push(None, Op::Barycentric(0)));
        }
        if bary_read[1] {
            registers[1] = Some(ir.push(None, Op::Barycentric(1)));
        }
        // V77-D: VGPR2/3 are PERSP_CENTER I/J (AMD RDNA ISA,
        // SPI_PS_INPUT_ADDR with PERSP_CENTER at VGPR2/3). Guest pixel
        // shaders read them directly without any defining instruction
        // (maintainer PE log: v_cvt/v_mul on v2/v3 with last_write=0).
        // Seeded with the same barycentric op: at one sample per pixel
        // center and sample positions coincide; at multiple samples the
        // Metal barycentric_coord remains the sample position, so center
        // reads are approximated by sample values there (previously such
        // shaders were rejected outright).
        if bary_read[2] {
            registers[2] = Some(ir.push(None, Op::Barycentric(0)));
        }
        if bary_read[3] {
            registers[3] = Some(ir.push(None, Op::Barycentric(1)));
        }
    }
    // PHOENIX_V70_READFIRSTLANE: VGPRs proven lane-uniform (defined from
    // scalar/immediate sources, or copied from a uniform VGPR). Cleared at
    // every VGPR write at loop top; arms that produce a uniform result
    // from uniform inputs set it again. All other definitions stay false.
    let mut uniform_vgpr = [false; 256];
    // V77-D diagnostic: byte offset of the most recent prior write to each
    // VGPR (0 = never written), reported by XENORA_DIAG_UNINITIALIZED_VGPR
    // so a rejected read names the instruction expected to define it.
    let mut vgpr_last_write = [0usize; 256];
    // PHOENIX_V70_EXEC_REGION state (see ExecFrame).
    let mut exec_predicate: Option<Value> = None;
    // PHOENIX_V70_CMP_MIXED: SGPR pair of the most recent mixed VOP3 compare.
    let mut last_cmp_sdst: Option<u8> = None;
    let mut exec_frames: Vec<ExecFrame> = Vec::new();
    // V77-D loop support: index backward conditional branches by header
    // offset. Nested loops, exports, interpolation, and descriptor
    // transfers inside a body are honest rejections (one symbolic pass
    // cannot model them).
    let mut loop_backedge: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (idx, item) in decoded.iter().enumerate() {
        let target = match item.instruction {
            Instruction::BranchVccZero { target }
            | Instruction::BranchVccNonzero { target }
            | Instruction::BranchSccZero { target }
            | Instruction::BranchSccNonzero { target }
                if target < item.offset =>
            {
                target
            }
            _ => continue,
        };
        let Some(header_idx) = decoded.iter().position(|n| n.offset == target) else {
            return Err(CompileError::Verify { offset: item.offset, reason: "loop header is not an instruction boundary" });
        };
        for n in &decoded[header_idx..idx] {
            match n.instruction {
                Instruction::Export { .. } | Instruction::NativeCompressedExport { .. } => {
                    return Err(CompileError::Verify { offset: n.offset, reason: "export inside a loop body is unsupported" });
                }
                Instruction::Interpolate { .. } | Instruction::InterpolateMove { .. } => {
                    return Err(CompileError::Verify { offset: n.offset, reason: "interpolation inside a loop body is unsupported" });
                }
                _ => {}
            }
        }
        if loop_backedge.insert(target, idx).is_some() {
            return Err(CompileError::Verify { offset: item.offset, reason: "multiple loop backedges for one header" });
        }
    }
    let mut loop_stack: Vec<LoopState> = Vec::new();
    let mut pc = 0usize;
    let mut exporting = false;
    let mut lane_vcc:Option<Value>=None;
    // V77-D SCC SSA: scalar condition code as a 0.0/1.0 float Value,
    // written by modeled compares and nonzero-SCC scalar ALU ops,
    // consumed by s_cselect and s_cbranch_scc. None = unknown/invalidated.
    let mut scc_value:Option<Value>=None;
    // V77-D diagnostic ring: the last 16 decoded instructions, dumped when
    // XENORA_DIAG_UNINITIALIZED_VGPR is set and a read hits a register with
    // no recorded value. Shows whether a defining instruction (for example
    // an interpolation phase) reached the lifter at all.
    let diag_vgpr = std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some();
    let mut recent_instructions: Vec<String> = Vec::new();
    while pc < decoded.len() {
        let DecodedInstruction {
            instruction,
            offset,
            ..
        } = decoded[pc];
        pc += 1;
        if diag_vgpr {
            let (reads, _) = phoenix_v70_vgpr_reads(instruction);
            // Interpolation coordinate sources (v0/v1) are consumed
            // implicitly by the interpolation arms, never via read(), so
            // they are not uninitialized reads.
            let is_interp = matches!(instruction, Instruction::Interpolate { .. });
            for r in reads {
                if !is_interp
                    && registers[usize::from(r)].is_none()
                    && pending_interp[usize::from(r)].get().is_none()
                {
                    eprintln!(
                        "[shader-vgpr-context] stage={} offset={offset:#x} register=v{r} last_write={:#x}",
                        stage.name(),
                        vgpr_last_write[usize::from(r)]
                    );
                    for node in decoded {
                        let marker = if node.offset == offset { ">>" } else { "  " };
                        eprintln!(
                            "[shader-vgpr-context] {marker} {:#x}: {}",
                            node.offset, node.instruction
                        );
                    }
                }
            }
        }
        // PHOENIX_V70_EXEC_REGION: merge a completed divergent block at its
        // branch target, and require the EXEC compare to branch immediately.
        if exec_frames.last().is_some_and(|f| f.target == offset) {
            let frame = exec_frames.pop().unwrap();
            for r in 0..256 {
                if frame.written[r] {
                    if let (Some(new_value), Some(old_value)) = (registers[r], frame.saved[r]) {
                        let merged = if frame.invert {
                            Op::LaneSelect(frame.predicate, new_value, old_value)
                        } else {
                            Op::LaneSelect(frame.predicate, old_value, new_value)
                        };
                        registers[r] = Some(ir.push(Some(offset), merged));
                    }
                    if let Some(parent) = exec_frames.last_mut() {
                        parent.written[r] = true;
                    }
                }
            }
        }
        let error = |reason| CompileError::Verify { offset, reason };
        // V77-D loop support: at a loop header, every VGPR written in the
        // body and every scalar ALU-written SGPR becomes a mutable phi
        // variable initialized from its pre-loop value. The body is then
        // lifted once; reads before writes inside the body observe the phi.
        if !loop_stack.iter().any(|st| st.header == offset) {
            if let Some(&backedge_idx) = loop_backedge.get(&offset) {
                let header_idx = pc - 1;
                let mut written_vgpr = [false; 256];
                let mut written_scalar = [false; 106];
                for n in &decoded[header_idx..backedge_idx] {
                    if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                        if span >= 256 {
                            return Err(error("unrecognized VGPR write in loop body"));
                        }
                        for r in usize::from(dst)..(usize::from(dst) + usize::from(span)).min(256) {
                            written_vgpr[r] = true;
                        }
                    }
                    match n.instruction {
                        Instruction::ScalarUnary { dst, .. }
                        | Instruction::ScalarAlu { dst, .. }
                        | Instruction::ScalarImmediate { dst, .. } => {
                            if usize::from(dst) < 106 { written_scalar[usize::from(dst)] = true; }
                        }
                        Instruction::ScalarCselectB64 { dst, .. } => {
                            if usize::from(dst) + 1 < 106 {
                                written_scalar[usize::from(dst)] = true;
                                written_scalar[usize::from(dst) + 1] = true;
                            }
                        }
                        _ => {}
                    }
                }
                // V77-D: a phi is required only for upward-exposed uses
                // (read in the body before any write there) and live-outs
                // (read after the backedge before a later write). Pure
                // body-local temps (written before read, dead at exit)
                // need none; when a live-out has no pre-loop value the
                // do-while shape still executes the body once, so the
                // phi init is never observed and a dummy zero is sound.
                let mut upward = [false; 256];
                {
                    let mut seen_write = [false; 256];
                    for n in &decoded[header_idx..backedge_idx] {
                        let (reads, complete) = phoenix_v70_vgpr_reads(n.instruction);
                        if !complete {
                            upward = written_vgpr;
                            break;
                        }
                        for &r in &reads {
                            if written_vgpr[usize::from(r)] && !seen_write[usize::from(r)] {
                                upward[usize::from(r)] = true;
                            }
                        }
                        if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                            if span < 256 {
                                for r in usize::from(dst)..(usize::from(dst) + usize::from(span)).min(256) {
                                    seen_write[r] = true;
                                }
                            }
                        }
                    }
                }
                let mut live_out = [false; 256];
                {
                    let mut seen_write = [false; 256];
                    for n in &decoded[backedge_idx + 1..] {
                        let (reads, complete) = phoenix_v70_vgpr_reads(n.instruction);
                        if !complete {
                            for r in 0..256 {
                                if written_vgpr[r] && !seen_write[r] { live_out[r] = true; }
                            }
                            break;
                        }
                        for &r in &reads {
                            if written_vgpr[usize::from(r)] && !seen_write[usize::from(r)] {
                                live_out[usize::from(r)] = true;
                            }
                        }
                        if let Some((dst, span)) = phoenix_v70_vgpr_write_span(n.instruction) {
                            if span < 256 {
                                for r in usize::from(dst)..(usize::from(dst) + usize::from(span)).min(256) {
                                    seen_write[r] = true;
                                }
                            }
                        }
                    }
                }
                let in_frame = !exec_frames.is_empty();
                let mut vgpr_phis = Vec::new();
                for r in 0..256 {
                    if !written_vgpr[r] { continue; }
                    // Inside a divergent frame the merge select may
                    // reference the register after the loop even when no
                    // instruction reads it; phi any initialized register.
                    let need_phi = upward[r] || live_out[r] || (in_frame && registers[r].is_some());
                    if !need_phi { continue; }
                    let init = match registers[r] {
                        Some(v) => v,
                        None if upward[r] => {
                            return Err(error("loop-carried VGPR has no initial value"));
                        }
                        None => ir.push(Some(offset), Op::Constant(0)),
                    };
                    let phi = ir.push(Some(offset), Op::LoopPhi { init });
                    registers[r] = Some(phi);
                    uniform_vgpr[r] = false;
                    vgpr_phis.push((r as u8, phi));
                }
                let mut scalar_phis = Vec::new();
                for r in 0..106 {
                    if written_scalar[r] {
                        if scalar_pending[r] {
                            return Err(error("loop-carried scalar is pending at loop header"));
                        }
                        let init = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar has no initial value"));
                        };
                        let phi = ir.push(Some(offset), Op::LoopPhi { init });
                        scalar_computed[r] = Some(phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                        scalar_phis.push((r as u8, phi));
                    }
                }
                ir.push(Some(offset), Op::LoopBegin);
                loop_stack.push(LoopState {
                    header: offset,
                    vgpr_phis,
                    scalar_phis,
                    frame_depth: exec_frames.len(),
                });
            }
        }
        // PHOENIX_V70_PIXEL_VGPR_LIVENESS: VGPR0-3 are the barycentric
        // inputs (sample I/J, center I/J). A write is legal once no later
        // instruction reads the original value (an accumulator read in the
        // writing instruction itself happens first). Span starts below 4
        // check their first reserved register; callers with wider spans
        // use the span form.
        let pixel_reserved = |dst: u8| {
            stage == Stage::Pixel && dst < 4 && offset < pixel_last_read[usize::from(dst)]
        };
        let pixel_span_reserved = |dst: u8, span: u16| {
            (0..span).any(|i| pixel_reserved(dst.wrapping_add(i as u8)))
        };
        let read = |register: u8| {
            if pending_interp[usize::from(register)].get().is_some() {
                return Err(error("source VGPR holds an incomplete interpolation phase"));
            }
            registers[usize::from(register)].ok_or_else(|| {
                if std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some() {
                    eprintln!("[shader-vgpr] stage={} offset={offset:#x} register=v{register} last_write={:#x}", stage.name(), vgpr_last_write[usize::from(register)]);
                }
                error("source VGPR is uninitialized or reserved")
            })
        };
        // PHOENIX_V70_READFIRSTLANE: a definition destroys uniformity
        // unless the producing arm re-proves it below.
        let write_span = phoenix_v70_vgpr_write_span(instruction);
        if let Some((wdst, wspan)) = write_span {
            let end = u16::from(wdst).saturating_add(wspan).min(256);
            for r in u16::from(wdst)..end { uniform_vgpr[usize::from(r)] = false; }
        }
        // PHOENIX_V70_INTERPOLATION: no instruction between phases may
        // overwrite a pending destination or read an unrecognized shape.
        if !matches!(instruction, Instruction::Interpolate { .. }) {
            let any_pending = pending_interp.iter().any(|p| p.get().is_some());
            if any_pending {
                if let Some((dst, span)) = write_span {
                    let end = u16::from(dst).saturating_add(span).min(256);
                    for r in u16::from(dst)..end {
                        if pending_interp[usize::from(r)].get().is_some() {
                            return Err(error("interpolation destination overwritten before second phase"));
                        }
                    }
                }
                if !phoenix_v70_vgpr_reads(instruction).1 {
                    return Err(error("unrecognized instruction between interpolation phases"));
                }
            }
        }
        // PHOENIX_V70_EXEC_REGION: require the EXEC compare to branch immediately (merge runs above, before the read closure borrows registers).
        // V77-D: waits/nops between the EXEC compare and its branch do
        // not disturb EXEC; only a real instruction breaks immediacy.
        if exec_predicate.is_some() && !matches!(instruction, Instruction::BranchExecZero { .. } | Instruction::WaitLoad | Instruction::WaitStore | Instruction::WaitScalarLoad | Instruction::NativeWaitCounts { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. }) && !matches!(instruction, Instruction::ScalarNop { cycles } if cycles < 0x8000) {
            return Err(error("V70 EXEC-setting compare must be consumed by an immediate BranchExecZero"));
        }
        if let Some((wdst, wspan)) = write_span {
            if let Some(frame) = exec_frames.last_mut() {
                let end = u16::from(wdst).saturating_add(wspan).min(256);
                for r in u16::from(wdst)..end { frame.written[usize::from(r)] = true; }
            }
        }
        // Invalidate saved mask provenance on ordinary scalar writes.
        let write=match instruction {
            Instruction::ScalarUnary{dst,..}|Instruction::ScalarAlu{dst,..}|Instruction::NativeReadFirstLane{dst,..}=>Some((dst,1)),
            Instruction::NativeMaskLogic{dst,..}=>Some((dst,2)),
            Instruction::ScalarPointerLoad{dst,dwords,..}|Instruction::ScalarBufferLoad{dst,dwords,..}|Instruction::NativeScalarPointerLoadReg{dst,dwords,..}=>Some((dst,dwords)),
            _=>None,
        };
        if let Some((dst,n))=write{for r in usize::from(dst)..(usize::from(dst)+usize::from(n)).min(106){saved_exec[r/2]=false;mask_pair_predicate[r/2]=None;}}
        if exec_expanded && matches!(instruction,Instruction::Export{..}|Instruction::NativeCompressedExport{..}|Instruction::EndProgram){return Err(error("V51 WQM not restored before export or termination"));}
        match instruction {
            // PHOENIX_V70_EXEC_REGION: EXEC-setting compares. The mixed
            // form compares a vector/scalar source against a VGPR; the
            // plain form compares a VGPR against zero. Both produce the
            // per-lane predicate the following BranchExecZero consumes.
            Instruction::NativeCmpxEqU32Mixed { src0, src1 } => {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] { return Err(error("V70 EXEC compare reads pending scalar")); }
                        if let Some(value) = scalar_computed[r] { value }
                        else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                        else {
                            let Some((slot, word)) = scalar_values[r] else { return Err(error("V70 EXEC compare reads unbound scalar")); };
                            if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                            else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                        }
                    }
                    _ => return Err(error("V70 EXEC compare unsupported source")),
                };
                let b = read(src1)?;
                exec_predicate = Some(ir.push(Some(offset), Op::IntEquality(a, b)));
            }
            Instruction::NativeCmpxEqU32 { src } => {
                let a = read(src)?;
                let zero = ir.push(Some(offset), Op::Constant(0));
                exec_predicate = Some(ir.push(Some(offset), Op::IntEquality(a, zero)));
            }
            Instruction::NativeCmpxF32 { op, src0, src1 } => {
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] { return Err(error("V70 EXEC compare reads pending scalar")); }
                        if let Some(value) = scalar_computed[r] { value }
                        else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                        else {
                            let Some((slot, word)) = scalar_values[r] else { return Err(error("V70 EXEC compare reads unbound scalar")); };
                            if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                            else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                        }
                    }
                    _ => return Err(error("V70 EXEC compare unsupported source")),
                };
                let b = read(src1)?;
                exec_predicate = Some(if op == xenora_decoder::VectorCompareOp::CmpFF32 {
                    ir.push(Some(offset), Op::Constant(0))
                } else {
                    ir.push(Some(offset), Op::F32Predicate(op, a, b))
                });
            }
            Instruction::BranchExecZero { target } => {
                let predicate = exec_predicate.take()
                    .ok_or_else(|| error("V70 BranchExecZero without a preceding EXEC compare"))?;
                if target <= offset {
                    return Err(error("V70 BranchExecZero target must be forward"));
                }
                exec_frames.push(ExecFrame { predicate, target, saved: registers, written: [false; 256], invert: false });
            }
            // AND(original EXEC, WQM(original EXEC)) == original EXEC.
            // Only a proven restore is legal in this per-fragment backend.
            // SCC is not observed by the accepted straight-line subset.
            // PHOENIX_V70_CMP_MIXED: VOP3 compare with scalar/vector mixed
            // sources writing a mask pair. The lifter records the per-lane
            // predicate (lane_vcc); a following MaskLogic AND into VCC and
            // BranchVccZero consume it at full EXEC.
            Instruction::NativeCmpVop3Mixed{op,sdst,src0,src1,abs,neg}=>{
                use xenora_decoder::VectorCompareVop3Op;
                let base_op = match op {
                    VectorCompareVop3Op::CmpLtF32 => xenora_decoder::VectorCompareOp::CmpLtF32,
                    VectorCompareVop3Op::CmpEqF32 => xenora_decoder::VectorCompareOp::CmpEqF32,
                    VectorCompareVop3Op::CmpLeF32 => xenora_decoder::VectorCompareOp::CmpLeF32,
                    VectorCompareVop3Op::CmpGtF32 => xenora_decoder::VectorCompareOp::CmpGtF32,
                    VectorCompareVop3Op::CmpLgF32 => xenora_decoder::VectorCompareOp::CmpLgF32,
                    VectorCompareVop3Op::CmpGeF32 => xenora_decoder::VectorCompareOp::CmpGeF32,
                    VectorCompareVop3Op::CmpOF32 => xenora_decoder::VectorCompareOp::CmpOF32,
                    VectorCompareVop3Op::CmpUF32 => xenora_decoder::VectorCompareOp::CmpUF32,
                    VectorCompareVop3Op::CmpNgeF32 => xenora_decoder::VectorCompareOp::CmpNgeF32,
                    VectorCompareVop3Op::CmpNlgF32 => xenora_decoder::VectorCompareOp::CmpNlgF32,
                    VectorCompareVop3Op::CmpNgtF32 => xenora_decoder::VectorCompareOp::CmpNgtF32,
                    VectorCompareVop3Op::CmpNleF32 => xenora_decoder::VectorCompareOp::CmpNleF32,
                    VectorCompareVop3Op::CmpNeqF32 => xenora_decoder::VectorCompareOp::CmpNeqF32,
                    VectorCompareVop3Op::CmpNltF32 => xenora_decoder::VectorCompareOp::CmpNltF32,
                    VectorCompareVop3Op::CmpFF32 => xenora_decoder::VectorCompareOp::CmpFF32,
                    _ => return Err(error("V70 mixed VOP3 compare op is outside the f32 predicate subset")),
                };
                let resolve = |src: VectorSource, ir: &mut StageIr| -> Result<Value, CompileError> {
                    Ok(match src {
                        VectorSource::Register(r) => registers[usize::from(r)]
                            .ok_or_else(|| {
                                if std::env::var_os("XENORA_DIAG_UNINITIALIZED_VGPR").is_some() {
                                    eprintln!("[shader-vgpr] stage={} offset={offset:#x} register=v{r} last_write={:#x}", stage.name(), vgpr_last_write[usize::from(r)]);
                                }
                                error("source VGPR is uninitialized or reserved")
                            })?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] { return Err(error("V70 mixed compare reads pending scalar")); }
                            if let Some(v) = scalar_computed[r] { v }
                            else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                            else if let Some((slot, word)) = scalar_values[r] {
                                if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                                else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                            } else { return Err(error("V70 mixed compare reads unbound scalar")); }
                        }
                        _ => return Err(error("V70 mixed compare unsupported source")),
                    })
                };
                let a0 = resolve(src0, &mut ir)?;
                let a = ir.push(Some(offset), Op::F32SourceModifier(a0, abs & 1 != 0, neg & 1 != 0));
                let b0 = resolve(src1, &mut ir)?;
                let b = ir.push(Some(offset), Op::F32SourceModifier(b0, abs & 2 != 0, neg & 2 != 0));
                lane_vcc = Some(ir.push(Some(offset), Op::F32Predicate(base_op, a, b)));
                last_cmp_sdst = Some(sdst);
            }
            // PHOENIX_V70_CMP_MIXED: vcc = exec & cmp_mask at full EXEC is
            // the compare predicate itself (the guest's masklogic into VCC).
            Instruction::NativeMaskLogic{dst:106,src0,src1,op:0} if !exporting=>{
                // V77-D: guest loops re-derive VCC inside divergent
                // regions (s_and_b64 vcc, exec, vcc after an e32 compare
                // at the backedge). The predicate is lane-local SSA state
                // either way; region merges already model EXEC masking.
                if synthetic||stage!=Stage::Pixel||exec_predicate.is_some() {
                    return Err(error("V70 masklogic-to-VCC outside full-EXEC pixel context"));
                }
                let other = if src0==126 {src1} else if src1==126 {src0} else { return Err(error("V70 masklogic-to-VCC lacks EXEC operand")); };
                if other != 106 && Some(other) != last_cmp_sdst {
                    return Err(error("V70 masklogic-to-VCC source is not the mixed compare destination"));
                }
                if lane_vcc.is_none() {
                    return Err(error("V70 masklogic-to-VCC without a compare predicate"));
                }
            }
            Instruction::BranchVccZero { target } | Instruction::BranchVccNonzero { target } => {
                let invert = matches!(instruction, Instruction::BranchVccNonzero { .. });
                let predicate = lane_vcc.ok_or_else(|| error("V70 branch-on-VCC without a preceding compare"))?;
                if target < offset {
                    // V77-D loop support: backward conditional branch closes
                    // the do-while. Carried registers update their phis
                    // first; after the loop they read the phi variables,
                    // which hold the final iteration's end-of-body values.
                    // continue_when_nonzero == invert: the Nonzero form is
                    // taken (loop repeats) exactly when the predicate is
                    // nonzero.
                    let state = match loop_stack.pop() {
                        Some(st) if st.header == target => st,
                        _ => return Err(error("loop backedge without an active loop")),
                    };
                    if state.frame_depth != exec_frames.len() {
                        return Err(error("loop body leaves a divergent region open at the backedge"));
                    }
                    if pending_interp.iter().any(|pending| pending.get().is_some()) {
                        return Err(error("loop backedge with incomplete interpolation"));
                    }
                    if scalar_pending.iter().any(|pending| *pending) {
                        return Err(error("loop backedge with pending scalar load"));
                    }
                    for (reg, phi) in &state.vgpr_phis {
                        let next = registers[usize::from(*reg)]
                            .ok_or_else(|| error("loop-carried VGPR undefined at backedge"))?;
                        ir.push(Some(offset), Op::LoopUpdate { target: *phi, source: next });
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        let next = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar undefined at backedge"));
                        };
                        ir.push(Some(offset), Op::LoopUpdate { target: *phi, source: next });
                    }
                    ir.push(Some(offset), Op::LoopBackedge { predicate, continue_when_nonzero: invert });
                    for (reg, phi) in &state.vgpr_phis {
                        registers[usize::from(*reg)] = Some(*phi);
                        uniform_vgpr[usize::from(*reg)] = false;
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        scalar_computed[r] = Some(*phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                    }
                } else {
                    exec_frames.push(ExecFrame { predicate, target, saved: registers, written: [false; 256], invert });
                }
            }
            Instruction::BranchSccZero { target } | Instruction::BranchSccNonzero { target } => {
                let invert = matches!(instruction, Instruction::BranchSccNonzero { .. });
                let predicate = scc_value.ok_or_else(|| error("branch-on-SCC without a preceding scalar compare"))?;
                if target < offset {
                    // V77-D loop support: backward conditional branch closes
                    // the do-while. Carried registers update their phis
                    // first; after the loop they read the phi variables,
                    // which hold the final iteration's end-of-body values.
                    // continue_when_nonzero == invert: the Nonzero form is
                    // taken (loop repeats) exactly when the predicate is
                    // nonzero.
                    let state = match loop_stack.pop() {
                        Some(st) if st.header == target => st,
                        _ => return Err(error("loop backedge without an active loop")),
                    };
                    if state.frame_depth != exec_frames.len() {
                        return Err(error("loop body leaves a divergent region open at the backedge"));
                    }
                    if pending_interp.iter().any(|pending| pending.get().is_some()) {
                        return Err(error("loop backedge with incomplete interpolation"));
                    }
                    if scalar_pending.iter().any(|pending| *pending) {
                        return Err(error("loop backedge with pending scalar load"));
                    }
                    for (reg, phi) in &state.vgpr_phis {
                        let next = registers[usize::from(*reg)]
                            .ok_or_else(|| error("loop-carried VGPR undefined at backedge"))?;
                        ir.push(Some(offset), Op::LoopUpdate { target: *phi, source: next });
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        let next = if let Some(v) = scalar_computed[r] {
                            v
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        } else {
                            return Err(error("loop-carried scalar undefined at backedge"));
                        };
                        ir.push(Some(offset), Op::LoopUpdate { target: *phi, source: next });
                    }
                    ir.push(Some(offset), Op::LoopBackedge { predicate, continue_when_nonzero: invert });
                    for (reg, phi) in &state.vgpr_phis {
                        registers[usize::from(*reg)] = Some(*phi);
                        uniform_vgpr[usize::from(*reg)] = false;
                    }
                    for (reg, phi) in &state.scalar_phis {
                        let r = usize::from(*reg);
                        scalar_computed[r] = Some(*phi);
                        scalar_immediate[r] = None;
                        scalar_values[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_unknown[r] = false;
                    }
                } else {
                    exec_frames.push(ExecFrame { predicate, target, saved: registers, written: [false; 256], invert });
                }
            }
            Instruction::NativeMaskLogic{dst:126,src0,src1,op:0} if !exporting=>{
                if synthetic||stage!=Stage::Pixel{return Err(error("V53 mask restoration requires pixel ABI"));}
                let saved=if src0==126 {src1} else if src1==126 {src0} else {return Err(error("V53 AND does not restore EXEC"));};
                if saved>104||saved%2!=0||!saved_exec[usize::from(saved)/2]{return Err(error("V53 EXEC AND lacks original mask provenance"));}
                exec_expanded=false;
            }
            // V77-D: exec-derived mask save (observed s_andn2_b64
            // saved, exec, cmp_pair): the destination pair keeps no
            // scalar value (poisoned as data; consumed only by the
            // dst126 restore AND, which checks saved_exec provenance).
            Instruction::NativeMaskLogic{dst,src0,src1,op:3} if !exporting => {
                if synthetic||stage!=Stage::Pixel{return Err(error("V53 mask save requires pixel ABI"));}
                if dst>104||dst%2!=0||(src0!=126&&src1!=126){return Err(error("V53 unsupported masklogic save shape"));}
                let d=usize::from(dst);
                if scalar_pending[d]||scalar_pending[d+1]{return Err(error("V53 masklogic save writes pending scalar"));}
                for r in d..d+2 {
                    scalar_values[r]=None;scalar_immediate[r]=None;scalar_computed[r]=None;scalar_unknown[r]=true;
                    live_slot[r]=None;desc_consumed[r]=true;
                }
                live_texture[d]=None;
                saved_exec[d/2]=true;
                if let Some(pred) = lane_vcc {
                    let one = ir.push(None, Op::Constant(0x3f800000));
                    mask_pair_predicate[d/2] = Some(ir.push(Some(offset), Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32), one, pred)));
                }
            }
            Instruction::NativeMaskPair{dst,src,wqm} if !exporting => {
                if synthetic||stage!=Stage::Pixel{return Err(error("V51 mask proof requires explicit pixel ABI"));}
                if wqm {
                    if dst!=126||src!=126||exec_expanded{return Err(error("V51 unsupported WQM mask source"));}
                    exec_expanded=true;
                } else if dst==126 && src==126 {
                    // s_mov_b64 exec, exec: no-op.
                } else if dst==126 {
                    if src>104||src%2!=0||!saved_exec[usize::from(src)/2]{return Err(error("V51 EXEC restore without original-mask proof"));}
                    exec_expanded=false;
                } else if src==126 && !exec_expanded && dst<=104 && dst%2==0 {
                    let d=usize::from(dst);
                    // PHOENIX_V70_DESC_LIFETIME: reject only live spans --
                    // a quad whose descriptor was already consumed (its
                    // last consumer executed earlier in this stream) may
                    // be reused to save EXEC, exactly as the guest does.
                    // A span materialized only after the matching restore
                    // is likewise safe: the saved mask is consumed-equivalent
                    // dead by then in the guest's own scheduling.
                    let overlaps_live=|base:usize,n:usize| base<d+2&&d<base+n&&!(desc_consumed[d]&&desc_consumed[d+1]);
                    let typed_live = abi.scalar_buffers.iter().any(|b|overlaps_live(usize::from(b.sgpr),4))||
                       abi.texture_bindings.iter().any(|b|overlaps_live(usize::from(b.resource),8)||overlaps_live(usize::from(b.sampler),4));
                    let materializes_before_restore = {
                        let mut found = false;
                        for n in &decoded[pc..] {
                            match n.instruction {
                                Instruction::NativeMaskPair { dst: 126, src: r, wqm: false } if r == dst => break,
                                // EXEC restore via AND with the saved pair.
                                Instruction::NativeMaskLogic { dst: 126, src0, src1, op: 0 } if src0 == dst || src1 == dst => break,
                                Instruction::ScalarNop { cycles } if cycles & 0xf000 == 0x8000 => {
                                    let td = (cycles & 127) as usize;
                                    let tw = ((cycles >> 7) & 31) as usize;
                                    if td < d + 2 && d < td + tw { found = true; break; }
                                }
                                Instruction::ScalarPointerLoad { dst: td, .. }
                                | Instruction::ScalarBufferLoad { dst: td, .. }
                                | Instruction::NativeScalarPointerLoadReg { dst: td, .. }
                                    if usize::from(td) < d + 2 && d < usize::from(td) + 4 => { found = true; break; }
                                _ => {}
                            }
                        }
                        found
                    };
                    if scalar_pending[d..d+2].iter().any(|p|*p)||(typed_live&&materializes_before_restore){
                        return Err(error("V51 saved EXEC overlaps pending or typed resource"));
                    }
                    saved_exec[d/2]=true;
                    mask_pair_predicate[d/2]=Some(ir.push(Some(offset),Op::Constant(0x3f800000)));
                    for r in d..d+2{scalar_values[r]=None;scalar_immediate[r]=None;scalar_from_buffer[r]=false;scalar_computed[r]=None;desc_consumed[r]=true;}
                } else if dst==106 && !wqm {
                    // s_mov_b64 vcc, saved_pair: branch predicate becomes
                    // the predicate the saved pair carries.
                    if src==126 {
                        lane_vcc=Some(ir.push(Some(offset),Op::Constant(0x3f800000)));
                    } else if src<=104 && src%2==0 {
                        lane_vcc=Some(mask_pair_predicate[usize::from(src)/2].ok_or_else(||error("V51 mask pair to VCC without predicate provenance"))?);
                    } else { return Err(error("V51 unsupported mask pair to VCC")); }
                } else if src==106 && !exec_expanded && dst<=104 && dst%2==0 {
                    // s_mov_b64 saved, vcc: pair now carries lane_vcc.
                    let d=usize::from(dst);
                    let pred=lane_vcc.ok_or_else(||error("V51 mask pair save of unbound VCC"))?;
                    if scalar_pending[d..d+2].iter().any(|p|*p){return Err(error("V51 saved VCC overlaps pending scalar"));}
                    for r in d..d+2{scalar_values[r]=None;scalar_immediate[r]=None;scalar_from_buffer[r]=false;scalar_computed[r]=None;desc_consumed[r]=true;}
                    mask_pair_predicate[d/2]=Some(pred);
                } else {return Err(error("V51 unsupported mask pair in raster lowering"));}
            }
            Instruction::VectorUnaryVop3 { op, dst, src }
                if graphics_unary(op.base()) =>
            {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Unary(op.base().lowering(), read(src)?)));
                uniform_vgpr[usize::from(dst)] = uniform_vgpr[usize::from(src)];
            }
            Instruction::VectorUnary {
                op,
                dst,
                src,
            } if graphics_unary(op) => {
                // PHOENIX_FIRST_LIGHT_V32: existing unary helpers also accept explicit scalar operands.
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let source=match src {
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r)=>{
                        let r=usize::from(r);
                        if scalar_pending[r]{return Err(error("scalar load read before wait"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{let Some((slot,word))=scalar_values[r] else{return Err(error("unbound unary scalar"));};
                        if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}}
                    }
                    VectorSource::Dpp(_)=>return Err(error("graphics unary DPP requires wave execution")),
                };
                // PHOENIX_V70_READFIRSTLANE: scalar/immediate unary sources
                // (the guest converts a uniform scalar to a VGPR this way)
                // and copies of uniform VGPRs stay lane-uniform.
                uniform_vgpr[usize::from(dst)] = match src {
                    VectorSource::Register(r) => uniform_vgpr[usize::from(r)],
                    VectorSource::Scalar(_) | VectorSource::Immediate(_) => true,
                    VectorSource::Dpp(_) => false,
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset),Op::Unary(op.lowering(),source)));
            }
            Instruction::VectorPackF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::PackB32F16),
                        read(src0)?,
                        read(src1)?,
                    ),
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorLdexpF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::LdexpF16),
                        read(src0)?,
                        read(src1)?,
                    ),
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorF16TernaryVop3 {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
                src2: VectorSource::Register(src2),
            } if true 
                && matches!(
                    op,
                    VectorF16TernaryVop3Op::FmaF16
                        | VectorF16TernaryVop3Op::Min3F16
                        | VectorF16TernaryVop3Op::Max3F16
                        | VectorF16TernaryVop3Op::Med3F16
                ) =>
            {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let node = match op {
                    VectorF16TernaryVop3Op::Min3F16 => Op::F16Min3,
                    VectorF16TernaryVop3Op::Max3F16 => Op::F16Max3,
                    VectorF16TernaryVop3Op::Med3F16 => Op::F16Med3,
                    _ => Op::F16Fma,
                };
                let value = ir.push(Some(offset), node(read(src0)?, read(src1)?, read(src2)?));
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let first = read(src0)?;
                let second = read(src1)?;
                let value = if op == VectorF16Vop3Op::FmacF16 {
                    let accumulator = read(dst)?;
                    ir.push(Some(offset), Op::F16Fma(first, second, accumulator))
                } else {
                    let VectorLowering::Binary(binary) = op.base().lowering() else {
                        return Err(error(
                            "VOP3 binary16 form with a lane condition is unsupported",
                        ));
                    };
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(binary), first, second),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedFloatVop3 {
                op:
                    op @ (VectorPackedOp::AddF16
                    | VectorPackedOp::MulF16
                    | VectorPackedOp::MinF16
                    | VectorPackedOp::MaxF16),
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedF16 {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: None,
                        low_neg,
                        high_neg,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedFloatTernaryVop3 {
                op: VectorPackedOp::FmaF16,
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedF16 {
                        op: VectorPackedOp::FmaF16,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: Some(read(src2)?),
                        low_neg,
                        high_neg,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedVop3 {
                op,
                dst,
                src0,
                src1,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: None,
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedMadVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
                select,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read(src0)?,
                        second: read(src1)?,
                        third: Some(read(src2)?),
                        select,
                    },
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorPackedDotVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = ir.push(
                    Some(offset),
                    Op::PackedDot(op, read(src0)?, read(src1)?, read(src2)?),
                );
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V63_INTERPOLATION: Metal owns rasterizer parameter
            // storage. This opt-in maps only the observed implicit system SGPR
            // setup to the existing paired-varying path, not arbitrary M0 uses.
            Instruction::ScalarUnary{op:xenora_decoder::ScalarUnaryOp::MovB32,dst:124,src:xenora_decoder::ScalarSource::Register(12)} =>{
                // V77-D: guest programs re-issue this M0 setup after EXEC
                // regions for later interpolation batches (maintainer PE
                // log: second move at 0xd4 after the merge at 0xd0). The
                // move itself produces no IR (Metal owns rasterizer
                // parameter storage), so repeats under the same source and
                // consumer checks are accepted; the once-only guard was
                // removed.
                if synthetic||stage!=Stage::Pixel||!std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v|v=="1"){
                    return Err(error("V63 M0 requires explicit pixel interpolation ABI"));
                }
                // Temporal overlap only: descriptor quads that merely share
                // s12 in the ABI but materialize later (timed transfers)
                // do not conflict with reading the entry system register
                // here; a currently-bound constant or pending load does.
                if scalar_values[12].is_some()||scalar_immediate[12].is_some()||scalar_computed[12].is_some()||scalar_pending[12]{
                    return Err(error("V63 M0 source overlaps explicit user data"));
                }
                if !decoded[pc..].iter().any(|n|matches!(n.instruction,Instruction::Interpolate{phase:InterpolationPhase::First,coordinate:0,..})){
                    return Err(error("V63 M0 has no supported interpolation consumer"));
                }
            }
            Instruction::ScalarUnary {op:xenora_decoder::ScalarUnaryOp::MovB32,dst,src} => {
                let d=usize::from(dst);
                if d>105||scalar_pending[d]{return Err(error("V47 invalid or pending scalar MOV destination"));}
                let (value,immediate,from_buffer,computed,unknown)=match src {
                    xenora_decoder::ScalarSource::Immediate(bits)=>(None,Some(bits),false,None,false),
                    xenora_decoder::ScalarSource::Register(src) if src<=105=>{
                        let r=usize::from(src);
                        if scalar_pending[r]{return Err(error("V47 scalar MOV reads pending SGPR"));}
                        if scalar_values[r].is_none()&&scalar_immediate[r].is_none()&&scalar_computed[r].is_none(){
                            // PHOENIX_V70_UNKNOWN_SCALAR: unbound entry word
                            // (compact-root/system register) copies as unknown.
                            (None,None,false,None,true)
                        }else{
                            (scalar_values[r],scalar_immediate[r],scalar_from_buffer[r],scalar_computed[r],false)
                        }
                    }
                    _=>return Err(error("V47 scalar MOV special register is unsupported")),
                };
                scalar_values[d]=value;scalar_immediate[d]=immediate;scalar_from_buffer[d]=from_buffer;scalar_computed[d]=computed;scalar_unknown[d]=unknown;
            }
            Instruction::ScalarCompare{op,src0,src1}=>{
                // V77-D SCC: 32-bit equality compares produce the SCC SSA
                // value consumed by s_cselect/s_cbranch_scc. Other compare
                // kinds invalidate SCC (their result is dead unless a later
                // SCC consumer rejects it as unbound, which is honest).
                if op.width()!=32 { scc_value=None; }
                else {
                    let mut poisoned=false;
                    let mut operand=|src:xenora_decoder::ScalarSource|->Result<Value,CompileError>{
                        Ok(match src{
                            xenora_decoder::ScalarSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                            xenora_decoder::ScalarSource::Register(r) if r<=105=>{
                                let r=usize::from(r);
                                if scalar_pending[r]{return Err(error("scalar compare reads pending SGPR"));}
                                if let Some(v)=scalar_computed[r]{v}
                                else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}
                                else if let Some((slot,word))=scalar_values[r]{
                                    if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}
                                    else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                                }else{poisoned=true;ir.push(Some(offset),Op::Constant(0))}
                            }
                            _=>return Err(error("scalar compare unsupported source")),
                        })
                    };
                    let a=operand(src0)?;let b=operand(src1)?;
                    if poisoned { scc_value=None; }
                    else {
                        use xenora_decoder::ScalarCompareOp::*;
                        scc_value=match op{
                            CmpEqI32|CmpEqU32=>Some(ir.push(Some(offset),Op::IntEquality(a,b))),
                            CmpLgI32|CmpLgU32=>{
                                let eq=ir.push(Some(offset),Op::IntEquality(a,b));
                                let one=ir.push(None,Op::Constant(0x3f800000));
                                Some(ir.push(Some(offset),Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32),one,eq)))
                            }
                            _=>None,
                        };
                    }
                }
            }
            Instruction::ScalarAlu{op:xenora_decoder::ScalarAluOp::CselectB32,dst,src0,src1}=>{
                let d=usize::from(dst);
                if d>105||scalar_pending[d]{return Err(error("s_cselect_b32 invalid or pending destination"));}
                let predicate=scc_value.ok_or_else(||error("s_cselect_b32 reads unbound SCC"))?;
                let mut poisoned=false;
                let mut operand=|src:xenora_decoder::ScalarSource|->Result<Value,CompileError>{
                    Ok(match src{
                        xenora_decoder::ScalarSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        xenora_decoder::ScalarSource::Register(r) if r<=105=>{
                            let r=usize::from(r);
                            if scalar_pending[r]{return Err(error("s_cselect_b32 reads pending SGPR"));}
                            if let Some(v)=scalar_computed[r]{v}
                            else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}
                            else if let Some((slot,word))=scalar_values[r]{
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}
                                else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }else{poisoned=true;ir.push(Some(offset),Op::Constant(0))}
                        }
                        _=>return Err(error("s_cselect_b32 unsupported source")),
                    })
                };
                let a=operand(src0)?;let b=operand(src1)?;
                let value=ir.push(Some(offset),Op::LaneSelect(predicate,a,b));
                scalar_values[d]=None;scalar_immediate[d]=None;scalar_from_buffer[d]=false;scalar_pending[d]=false;
                if poisoned{scalar_computed[d]=None;scalar_unknown[d]=true;}else{scalar_computed[d]=Some(value);scalar_unknown[d]=false;}
            }
            Instruction::ScalarCselectB64{dst,src0,src1}=>{
                let d=usize::from(dst);
                if d>104||d%2!=0||scalar_pending[d]||scalar_pending[d+1]{return Err(error("s_cselect_b64 invalid or pending destination pair"));}
                let predicate=scc_value.ok_or_else(||error("s_cselect_b64 reads unbound SCC"))?;
                let mut poisoned=false;
                let mut exec_derived=false;
                // Resolve one SGPR half through the same bound-state rules
                // as the V65 scalar operand resolution.
                macro_rules! resolve_half {
                    ($r:expr) => {{
                        let r = usize::from($r);
                        if scalar_pending[r] {
                            return Err(error("s_cselect_b64 reads pending SGPR"));
                        }
                        if let Some(v) = scalar_computed[r] { v }
                        else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                        else if let Some((slot, word)) = scalar_values[r] {
                            if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                            else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                        } else { poisoned = true; ir.push(Some(offset), Op::Constant(0)) }
                    }};
                }
                macro_rules! resolve_pair {
                    ($src:expr) => {{
                        match $src {
                            xenora_decoder::ScalarSource::Register(126) => {
                                exec_derived = true;
                                // Full EXEC pair outside divergent regions.
                                // The high half assumes wave64 (all-ones);
                                // wave32 programs consuming the high half
                                // through this select would observe ones
                                // instead of zero.
                                (
                                    ir.push(Some(offset), Op::Constant(0xffff_ffff)),
                                    ir.push(Some(offset), Op::Constant(0xffff_ffff)),
                                )
                            }
                            xenora_decoder::ScalarSource::Register(r) if r <= 104 && r % 2 == 0 => {
                                (resolve_half!(r), resolve_half!(r + 1))
                            }
                            xenora_decoder::ScalarSource::Immediate(bits) => (
                                ir.push(Some(offset), Op::Constant(bits)),
                                ir.push(Some(offset), Op::Constant(0)),
                            ),
                            _ => return Err(error("s_cselect_b64 unsupported pair source")),
                        }
                    }};
                }
                let (a_lo, a_hi) = resolve_pair!(src0);
                let (b_lo, b_hi) = resolve_pair!(src1);
                let lo = ir.push(Some(offset), Op::LaneSelect(predicate, a_lo, b_lo));
                let hi = ir.push(Some(offset), Op::LaneSelect(predicate, a_hi, b_hi));
                for (reg, value) in [(d, lo), (d + 1, hi)] {
                    scalar_values[reg] = None; scalar_immediate[reg] = None; scalar_from_buffer[reg] = false; scalar_pending[reg] = false;
                    if poisoned { scalar_computed[reg] = None; scalar_unknown[reg] = true; }
                    else { scalar_computed[reg] = Some(value); scalar_unknown[reg] = false; }
                }
                if exec_derived { saved_exec[d / 2] = true; }
            }
            Instruction::ScalarAlu{op,dst,src0,src1} if super::phoenix_v65_scalar_op(op)=>{
                let d=usize::from(dst);
                if d>105||scalar_pending[d]{return Err(error("V65 invalid or pending scalar ALU destination"));}
                // PHOENIX_V70_UNKNOWN_SCALAR: ALU over an unknown entry word
                // stays unknown (dead pointer arithmetic); a dummy operand
                // keeps the SSA shape without inventing a value.
                let mut poisoned=false;
                let mut operand=|src:xenora_decoder::ScalarSource|->Result<Value,CompileError>{
                    Ok(match src{
                        xenora_decoder::ScalarSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        xenora_decoder::ScalarSource::Register(r) if r<=105=>{
                            let r=usize::from(r);
                            if scalar_pending[r]{return Err(error("V65 scalar ALU reads pending SGPR"));}
                            if let Some(v)=scalar_computed[r]{v}
                            else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}
                            else if let Some((slot,word))=scalar_values[r]{
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}
                                else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }else{poisoned=true;ir.push(Some(offset),Op::Constant(0))}
                        }
                        _=>return Err(error("V65 unsupported scalar ALU source")),
                    })
                };
                let a=operand(src0)?;let b=operand(src1)?;
                let value=ir.push(Some(offset),Op::ScalarAlu(op,a,b));
                scalar_values[d]=None;scalar_immediate[d]=None;scalar_from_buffer[d]=false;
                if poisoned{scalar_computed[d]=None;scalar_unknown[d]=true;}else{scalar_computed[d]=Some(value);scalar_unknown[d]=false;}
                // SCC model (V77-D): ops whose SCC is the nonzero test of
                // the result produce a fresh SCC value; carry/overflow/
                // selected-source SCC definitions are not modeled and
                // invalidate SCC rather than leaving a stale value live.
                if op.writes_scc() {
                    use xenora_decoder::ScalarAluOp::*;
                    if poisoned || matches!(op, AddU32|SubU32|AddcU32|SubbU32|AddI32|SubI32|MinI32|MinU32|MaxI32|MaxU32|Lshl1AddU32|Lshl2AddU32|Lshl3AddU32|Lshl4AddU32) {
                        scc_value=None;
                    } else {
                        let zero=ir.push(None,Op::Constant(0));
                        let eq=ir.push(Some(offset),Op::IntEquality(value,zero));
                        let one=ir.push(None,Op::Constant(0x3f800000));
                        scc_value=Some(ir.push(Some(offset),Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32),one,eq)));
                    }
                }
            }
            Instruction::BufferLoad{data,index,resource,width:xenora_decoder::BufferLoadWidth::Dwordx4} =>{
                if synthetic||!abi.indexed_cbvs.contains(&resource){return Err(error("V60 indexed load requires typed CBV contract"));}
                if data>252||pixel_reserved(data){return Err(error("V60 invalid indexed load destination"));}
                let r=usize::from(resource);
                if r+4>106||scalar_values[r..r+4].iter().any(Option::is_some)||scalar_immediate[r..r+4].iter().any(Option::is_some)||scalar_computed[r..r+4].iter().any(Option::is_some)||scalar_pending[r..r+4].iter().any(|p|*p){return Err(error("V60 CBV descriptor overwritten or pending"));}
                for r in r..r+4 { desc_consumed[r] = true; }
                let b=abi.scalar_buffers.iter().find(|b|b.sgpr==resource).ok_or_else(||error("V60 missing CBV descriptor"))?;
                if !abi.constant_buffers.iter().any(|c|c.slot==b.slot&&c.size==65536){return Err(error("V60 missing full bounded CBV snapshot"));}
                let address=read(index)?;
                for component in 0..4u8{
                    registers[usize::from(data+component)]=Some(ir.push(Some(offset),Op::IndexedCbvLoad{slot:b.slot,index:address,component}));
                }
            }
            Instruction::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } => {
                // PHOENIX_V70_DESC_LIFETIME: a timed tag may have rebound
                // this quad to a later slot; prefer the live materialization.
                let binding = live_slot[usize::from(resource)]
                    .and_then(|slot| abi.scalar_buffers.iter().find(|b| b.slot == slot && b.sgpr == resource))
                    .or_else(|| abi.scalar_buffers.iter().find(|binding| binding.sgpr == resource))
                    .ok_or_else(|| {
                        error("scalar buffer load uses an SGPR quad that the graphics ABI does not bind")
                    })?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "scalar buffer names an undeclared constant buffer",
                    })?;
                let descriptor_base=usize::from(resource);
                if descriptor_base+4>scalar_values.len() || scalar_values[descriptor_base..descriptor_base+4].iter().any(Option::is_some)||scalar_immediate[descriptor_base..descriptor_base+4].iter().any(Option::is_some)||scalar_computed[descriptor_base..descriptor_base+4].iter().any(Option::is_some) || scalar_pending[descriptor_base..descriptor_base+4].iter().any(|v|*v){
                    return Err(error("V46 scalar buffer descriptor overwritten or pending"));
                }
                for r in descriptor_base..descriptor_base+4 { desc_consumed[r] = true; }
                // Register-offset SMEM consumes a bounded draw-time CBV snapshot.
                // Do not interpret descriptor words as arbitrary guest pointers.
                if let Some(reg)=soffset {
                    if synthetic||buffer.size!=65536||offset%4!=0||!matches!(dwords,1|2|4|8|16)||reg>105||u16::from(dst)+u16::from(dwords)>106{
                        return Err(error("V65 dynamic scalar CBV shape"));
                    }
                    let r=usize::from(reg);
                    if scalar_pending[r]{return Err(error("V65 dynamic CBV offset pending"));}
                    let address=if let Some(v)=scalar_computed[r]{v}
                    else if let Some(bits)=scalar_immediate[r]{ir.push(None,Op::Constant(bits))}
                    else if let Some((slot,word))=scalar_values[r]{
                        if scalar_from_buffer[r]{ir.push(None,Op::BufferLoad{slot,word})}
                        else{ir.push(None,Op::UniformConstant{slot,word})}
                    }else{return Err(error("V65 dynamic CBV offset unbound"));};
                    let first=usize::from(dst);let end=first+usize::from(dwords);
                    if scalar_pending[first..end].iter().any(|p|*p){return Err(error("V65 overlapping pending dynamic CBV"));}
                    for (i,d) in (first..end).enumerate(){
                        let displacement=offset.checked_add(i as u32*4).ok_or_else(||error("V65 CBV displacement overflow"))?;
                        scalar_computed[d]=Some(ir.push(None,Op::DynamicCbvWord{slot:buffer.slot,byte_offset:address,displacement}));
                        scalar_values[d]=None;scalar_immediate[d]=None;scalar_from_buffer[d]=false;scalar_pending[d]=true;
                    }
                    continue;
                }
                if offset % 4 != 0 || !matches!(dwords,1|2|4|8|16) {
                    return Err(error("unaligned or invalid scalar buffer load"));
                }
                let first = offset / 4;
                let end = first
                    .checked_add(u32::from(dwords))
                    .ok_or_else(|| error("scalar buffer load offset overflows"))?;
                if end.saturating_mul(4) > buffer.size {
                    return Err(error(
                        "scalar buffer load exceeds the declared constant buffer",
                    ));
                }
                if u16::from(dst) + u16::from(dwords) > 256 {
                    return Err(error("scalar buffer load destination exceeds s255"));
                }
                for index in 0..usize::from(dwords) {
                    let word = first + index as u32;
                    let register = usize::from(dst) + index;
                    if scalar_pending[register]{return Err(error("V47 overlapping pending scalar load"));}
                    scalar_immediate[register]=None;scalar_computed[register]=None;scalar_unknown[register]=false;
                    scalar_values[register] = Some((buffer.slot, word));
                    scalar_from_buffer[register] = true;
                    scalar_pending[register] = true;
                }
            }
            Instruction::WaitScalarLoad | Instruction::NativeWaitCounts{lgkm:0,..} => {
                for pending in &mut scalar_pending {
                    *pending = false;
                }
            }
            Instruction::MoveB32 { dst, src } => {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let value = match src {
                    VectorSource::Register(register) => read(register)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite() => {
                        ir.push(Some(offset), Op::Constant(bits))
                    }
                    VectorSource::Immediate(_) => {
                        return Err(error("graphics move requires finite FP32 bits"));
                    }
                    VectorSource::Scalar(register) => {
                        let register = usize::from(register);
                        if scalar_pending[register] {
                            return Err(error(
                                "scalar load result is read before s_waitcnt lgkmcnt(0)",
                            ));
                        }
                        if let Some(value)=scalar_computed[register]{value}else if let Some(bits)=scalar_immediate[register]{ir.push(Some(offset),Op::Constant(bits))}else{
                        let Some((slot, word)) = scalar_values[register] else {
                            return Err(error(
                                "source SGPR is not initialized by the graphics ABI",
                            ));
                        };
                        if scalar_from_buffer[register] {
                            ir.push(Some(offset), Op::BufferLoad { slot, word })
                        } else {
                            ir.push(Some(offset), Op::UniformConstant { slot, word })
                        }
                        }
                    }
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP-modified source is unsupported in MSL"));
                    }
                };
                // PHOENIX_V70_READFIRSTLANE: scalar/immediate moves and
                // copies of uniform VGPRs stay lane-uniform.
                uniform_vgpr[usize::from(dst)] = match src {
                    VectorSource::Register(r) => uniform_vgpr[usize::from(r)],
                    VectorSource::Scalar(_) | VectorSource::Immediate(_) => true,
                    VectorSource::Dpp(_) => false,
                };
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V70_CNDMASK: v_cndmask_b32 dst, src0, src1 selects
            // per-lane on VCC: dst = VCC ? src1 : src0 (the operand order
            // proven by the native-wave witness and the VOP3 immediate
            // form). The predicate is the lane_vcc recorded by the
            // preceding vector compare; no compare, no select.
            Instruction::VectorAlu {
                op: xenora_decoder::VectorAluOp::CndmaskB32,
                dst,
                src0,
                src1,
            } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let predicate = lane_vcc.ok_or_else(|| error("V70 cndmask reads unbound VCC"))?;
                let a = match src0 {
                    VectorSource::Register(r) => read(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] { return Err(error("V70 cndmask reads pending scalar")); }
                        if let Some(value) = scalar_computed[r] { value }
                        else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                        else {
                            let Some((slot, word)) = scalar_values[r] else { return Err(error("V70 cndmask reads unbound scalar")); };
                            if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                            else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                        }
                    }
                    _ => return Err(error("V70 cndmask unsupported source")),
                };
                let b = read(src1)?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::LaneSelect(predicate, a, b)));
            }
            // V77-D: VOP3 (E64) form of the same select, with VGPR numeric
            // sources and the vcc_lo lane mask in SRC2 (decoder-enforced).
            // Operand order matches the proven E32 form above.
            Instruction::VectorCndmaskVop3 { dst, src0, src1, cond, .. } => {
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                let predicate = match cond {
                    xenora_decoder::CndmaskCondition::VccLo => {
                        lane_vcc.ok_or_else(|| error("V70 cndmask reads unbound VCC"))?
                    }
                    xenora_decoder::CndmaskCondition::ScalarPair(126) => {
                        // Full EXEC pair outside divergent regions (wave64
                        // halves; see the cselect arm for the caveat).
                        ir.push(Some(offset), Op::Constant(0x3f800000))
                    }
                    xenora_decoder::CndmaskCondition::ScalarPair(base) => {
                        // Uniform condition mask in an SGPR pair: predicate
                        // is (lo != 0) + (hi != 0) as a float sum.
                        let mut pair_poisoned = false;
                        let mut half = |r: u8, ir: &mut StageIr| -> Result<Value, CompileError> {
                            let r = usize::from(r);
                            if scalar_pending[r] { return Err(error("V70 cndmask reads pending scalar")); }
                            if let Some(v) = scalar_computed[r] { Ok(v) }
                            else if let Some(bits) = scalar_immediate[r] { Ok(ir.push(Some(offset), Op::Constant(bits))) }
                            else if let Some((slot, word)) = scalar_values[r] {
                                if scalar_from_buffer[r] { Ok(ir.push(Some(offset), Op::BufferLoad { slot, word })) }
                                else { Ok(ir.push(Some(offset), Op::UniformConstant { slot, word })) }
                            } else { pair_poisoned = true; Ok(ir.push(Some(offset), Op::Constant(0))) }
                        };
                        let lo = half(base, &mut ir)?;
                        let hi = half(base + 1, &mut ir)?;
                        if pair_poisoned {
                            return Err(error("V70 cndmask reads unbound scalar condition pair"));
                        }
                        let zero = ir.push(None, Op::Constant(0));
                        let one = ir.push(None, Op::Constant(0x3f800000));
                        let eq_lo = ir.push(Some(offset), Op::IntEquality(lo, zero));
                        let nz_lo = ir.push(Some(offset), Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32), one, eq_lo));
                        let eq_hi = ir.push(Some(offset), Op::IntEquality(hi, zero));
                        let nz_hi = ir.push(Some(offset), Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::SubF32), one, eq_hi));
                        ir.push(Some(offset), Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::AddF32), nz_lo, nz_hi))
                    }
                };
                let resolve = |src: VectorSource, ir: &mut StageIr| -> Result<Value, CompileError> {
                    Ok(match src {
                        VectorSource::Register(r) => read(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] { return Err(error("V70 cndmask reads pending scalar")); }
                            if let Some(value) = scalar_computed[r] { value }
                            else if let Some(bits) = scalar_immediate[r] { ir.push(Some(offset), Op::Constant(bits)) }
                            else {
                                let Some((slot, word)) = scalar_values[r] else { return Err(error("V70 cndmask reads unbound scalar")); };
                                if scalar_from_buffer[r] { ir.push(Some(offset), Op::BufferLoad { slot, word }) }
                                else { ir.push(Some(offset), Op::UniformConstant { slot, word }) }
                            }
                        }
                        _ => return Err(error("V70 cndmask unsupported source")),
                    })
                };
                let a = resolve(src0, &mut ir)?;
                let b = resolve(src1, &mut ir)?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::LaneSelect(predicate, a, b)));
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if true 
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_float()) =>
            {
                // Explicit graphics SSA has the same per-lane FP32 arithmetic
                // in both stages. Preserve synthetic ABI restrictions and the
                // reserved interpolation VGPRs in the fragment stage.
                if synthetic && stage != Stage::Vertex {
                    return Err(error("graphics binary32 arithmetic is supported in the vertex stage only"));
                }
                if pixel_reserved(dst) {
                    return Err(error("reserved pixel VGPR"));
                }
                if op.writes_vcc() { return Err(error("V49 arithmetic writes wave state")); }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                // PHOENIX_FIRST_LIGHT_V13: checked floating register/constant sources.
                let first=match src0 {
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite()=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Immediate(_)=>return Err(error("nonfinite graphics inline FP32")),
                    VectorSource::Scalar(r)=>{
                        let r=usize::from(r);
                        if scalar_pending[r]{return Err(error("scalar load read before wait"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{let Some((slot,word))=scalar_values[r] else{return Err(error("unbound scalar source"));};
                        if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}}
                    }
                    VectorSource::Dpp(_)=>return Err(error("DPP requires native wave execution")),
                };
                let second=read(src1)?;
                let (left,right)=if op.swaps_sources(){(second,first)}else{(first,second)};
                let value=if matches!(operation,VectorBinary::MinF32|VectorBinary::MaxF32|VectorBinary::MulLegacyF32){
                    ir.push(Some(offset),Op::IntegerBinary(operation,left,right))
                }else{ir.push(Some(offset),Op::Binary(Binary::Vector(operation),left,right))};
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1,
            } if true 
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_f16()) =>
            {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let (left, right) = if op.swaps_sources() {
                    (read(src1)?, read(src0)?)
                } else {
                    (read(src0)?, read(src1)?)
                };
                let value = if operation.is_accumulator() {
                    let accumulator = read(dst)?;
                    ir.push(Some(offset), Op::F16Fma(left, right, accumulator))
                } else {
                    ir.push(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu{op,dst,src0,src1} if matches!(op.lowering(),VectorLowering::Binary(VectorBinary::CvtPkrtzF16F32))=>{
                if pixel_reserved(dst){return Err(error("reserved pixel VGPR"));}
                let first=match src0{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r)=>{
                        let r=usize::from(r);
                        if scalar_pending[r]{return Err(error("V47 pack reads pending SGPR"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V47 pack reads unbound SGPR"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    VectorSource::Dpp(_)=>return Err(error("V47 pack requires wave execution")),
                };
                let second=read(src1)?;
                let (l,r)=if op.swaps_sources(){(second,first)}else{(first,second)};
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32,l,r)));
            }
            // PHOENIX_FIRST_LIGHT_V11: integer source classes retain their ABI.
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if true 
                && matches!(op.lowering(), VectorLowering::Binary(operation) if !operation.is_float()
                    && !operation.is_f16()
                    && !operation.is_pkrtz()
                    && !operation.is_pack_f16()) =>
            {
                if pixel_reserved(dst) {
                    return Err(error("pixel input VGPRs 0-3 are reserved for interpolation"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let source0=match src0 {
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r)=>{
                        let r=usize::from(r);
                        if scalar_pending[r]{return Err(error("scalar load read before wait"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{let Some((slot,word))=scalar_values[r] else{return Err(error("unbound scalar source"));};
                        if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}}
                    }
                    VectorSource::Dpp(_)=>return Err(error("graphics DPP source requires wave execution")),
                };
                let source1=read(src1)?;
                let (left,right)=if op.swaps_sources(){(source1,source0)}else{(source0,source1)};
                let value=ir.push(Some(offset),Op::IntegerBinary(operation,left,right));
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_FIRST_LIGHT_V12: integer VOP3 with explicit SGPR sources.
            Instruction::VectorBinaryMixedVop3 {op,dst,src0,src1} => {
                if pixel_reserved(dst) {return Err(error("reserved pixel VGPR"));}
                let VectorLowering::Binary(operation)=op.lowering() else {return Err(error("unsupported mixed integer operation"));};
                if operation.is_float() || operation.is_f16(){return Err(error("not an integer VOP3"));}
                let mut operands=Vec::with_capacity(2);
                for source in [src0,src1] {
                    let value=match source {
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r)=>{
                            let r=usize::from(r);
                            if scalar_pending[r]{return Err(error("scalar load read before wait"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{let Some((slot,word))=scalar_values[r] else{return Err(error("unbound scalar source"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}}
                        }
                        VectorSource::Dpp(_)=>return Err(error("DPP requires native wave execution")),
                    }; operands.push(value);
                }
                let value=ir.push(Some(offset),Op::IntegerBinary(operation,operands[0],operands[1]));
                registers[usize::from(dst)]=Some(value);
            }
            // PHOENIX_FIRST_LIGHT_V31: integer VOP3 in both graphics stages.
            Instruction::VectorIntegerTernaryVop3 {op,dst,src0,src1,src2} => {
                if pixel_reserved(dst){return Err(error("reserved pixel VGPR"));}
                let (a,b,c)=(read(src0)?,read(src1)?,read(src2)?);
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::IntegerTernary(op.lowering(),a,b,c)));
            }
            Instruction::VectorIntegerMixedVop3 {op,dst,src0,src1,src2} => {
                if pixel_reserved(dst){return Err(error("reserved pixel VGPR"));}
                let mut operands=Vec::with_capacity(3);
                for source in [src0,src1,src2] {
                    let value=match source {
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r)=>{
                            let r=usize::from(r);
                            if scalar_pending[r]{return Err(error("scalar load read before wait"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{let Some((slot,word))=scalar_values[r] else{return Err(error("unbound scalar source"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}}
                        }
                        VectorSource::Dpp(_)=>return Err(error("DPP requires native wave execution")),
                    };
                    operands.push(value);
                }
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::IntegerTernary(op.lowering(),operands[0],operands[1],operands[2])));
            }
            // PHOENIX_V59_LEGACY: route the existing typed DX9 multiply
            // through the established legacy semantics, not ordinary fmul.
            Instruction::VectorFloatAluVop3{dst,src0,src1,abs,neg,omod,clamp,..} if abs<4&&neg<4 =>{
                if pixel_reserved(dst){return Err(error("reserved pixel VGPR"));}
                let mut operands=Vec::with_capacity(2);
                for src in [src0,src1]{
                    let v=match src{
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r) if r<=105=>{
                            let r=usize::from(r);if scalar_pending[r]{return Err(error("legacy multiply reads pending scalar"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                                let Some((slot,word))=scalar_values[r] else{return Err(error("legacy multiply reads unbound scalar"));};
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }
                        }
                        _=>return Err(error("legacy multiply unsupported source")),
                    };operands.push(v);
                }
                let a=ir.push(Some(offset),Op::F32SourceModifier(operands[0],abs&1!=0,neg&1!=0));
                let b=ir.push(Some(offset),Op::F32SourceModifier(operands[1],abs&2!=0,neg&2!=0));
                let mut value=ir.push(Some(offset),Op::IntegerBinary(VectorBinary::MulLegacyF32,a,b));
                if omod!=0{
                    let scale=ir.push(Some(offset),Op::Constant([0.0f32,2.0,4.0,0.5][omod as usize].to_bits()));
                    value=ir.push(Some(offset),Op::IntegerBinary(VectorBinary::MulF32,value,scale));
                }
                if clamp{value=ir.push(Some(offset),Op::F32ClampUnit(value));}
                registers[usize::from(dst)]=Some(value);
            }
            Instruction::NativeSqrtF32{dst,src} =>{
                if synthetic || pixel_reserved(dst){return Err(error("V70 sqrt requires explicit ABI and nonreserved destination"));}
                let a=match src{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("V70 sqrt reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V70 sqrt reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("V70 sqrt unsupported source")),
                };
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::F32Sqrt(a)));
            }
            Instruction::NativeRcpF32{dst,src} =>{
                if synthetic || pixel_reserved(dst){return Err(error("V54 reciprocal requires explicit ABI and nonreserved destination"));}
                let a=match src{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("V54 reciprocal reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V54 reciprocal reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("V54 reciprocal unsupported source")),
                };
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::F32Reciprocal(a)));
            }
            Instruction::NativeCosF32{dst,src} | Instruction::NativeSinF32{dst,src} =>{
                if synthetic || pixel_reserved(dst){return Err(error("trig requires explicit ABI and nonreserved destination"));}
                let a=match src{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("trig reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("trig reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("trig unsupported source")),
                };
                let value=if matches!(instruction,Instruction::NativeCosF32{..}){ir.push(Some(offset),Op::F32Cos(a))}else{ir.push(Some(offset),Op::F32Sin(a))};
                registers[usize::from(dst)]=Some(value);
            }
            // PHOENIX_V70_READFIRSTLANE: v_readfirstlane_b32 sDst, src takes
            // lane 0's source value in every lane; the destination is an
            // SGPR, not a VGPR. In this per-lane lifter that is exactly the
            // identity copy when the source is proven lane-uniform
            // (scalar/immediate definition, or a uniform VGPR); a varying
            // VGPR source is rejected rather than approximated -- the wave
            // compilers execute the true cross-lane exchange.
            Instruction::NativeReadFirstLane{dst,src}=>{
                let d=usize::from(dst);
                if d>105||scalar_pending[d]{return Err(error("V70 readfirstlane invalid or pending scalar destination"));}
                let value=match src{
                    VectorSource::Register(r)=>{
                        if !uniform_vgpr[usize::from(r)]{return Err(error("V70 readfirstlane source VGPR is not lane-uniform"));}
                        read(r)?
                    }
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);
                        if scalar_pending[r]{return Err(error("V70 readfirstlane reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V70 readfirstlane reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("V70 readfirstlane unsupported source")),
                };
                scalar_values[d]=None;scalar_immediate[d]=None;scalar_from_buffer[d]=false;
                scalar_computed[d]=Some(value);scalar_unknown[d]=false;
            }
            Instruction::VectorCompare{op,src0,src1} if matches!(op,xenora_decoder::VectorCompareOp::CmpFF32|xenora_decoder::VectorCompareOp::CmpLtF32|xenora_decoder::VectorCompareOp::CmpEqF32|xenora_decoder::VectorCompareOp::CmpGtF32|xenora_decoder::VectorCompareOp::CmpLeF32|xenora_decoder::VectorCompareOp::CmpGeF32|xenora_decoder::VectorCompareOp::CmpLgF32|xenora_decoder::VectorCompareOp::CmpNeqF32|xenora_decoder::VectorCompareOp::CmpNgeF32|xenora_decoder::VectorCompareOp::CmpNleF32|xenora_decoder::VectorCompareOp::CmpNltF32|xenora_decoder::VectorCompareOp::CmpNgtF32|xenora_decoder::VectorCompareOp::CmpNlgF32|xenora_decoder::VectorCompareOp::CmpOF32|xenora_decoder::VectorCompareOp::CmpUF32)=>{
                let a=match src0{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("compare reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r]else{return Err(error("compare reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("unsupported compare source")),
                };
                let b=read(src1)?;
                lane_vcc=Some(ir.push(Some(offset),Op::F32Predicate(op,a,b)));
            }
            Instruction::NativeCndmaskImmediate{dst,src0,src1} =>{
                if pixel_reserved(dst){return Err(error("reserved pixel VGPR"));}
                let p=lane_vcc.ok_or_else(||error("conditional mask reads unbound VCC"))?;
                let a=ir.push(Some(offset),Op::Constant(src0));
                let b=ir.push(Some(offset),Op::Constant(src1));
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::LaneSelect(p,a,b)));
            }

            // PHOENIX_V62_MIXED_F32: lane-local arithmetic, ordinary sources only.
            Instruction::NativeBinaryF32Vop3{op,dst,src0,src1,abs,neg,omod,clamp} =>{
                if pixel_reserved(dst){return Err(error("V62 reserved pixel VGPR"));}
                if abs>=4||neg>=4{return Err(error("V62 invalid modifiers"));}
                let base=op.base();
                let VectorLowering::Binary(operation)=base.lowering() else{return Err(error("V62 not binary"));};
                if !matches!(operation,VectorBinary::AddF32|VectorBinary::SubF32|VectorBinary::MulF32|VectorBinary::MinF32|VectorBinary::MaxF32){return Err(error("V62 not supported FP32"));}
                let mut operands=Vec::with_capacity(2);
                for src in [src0,src1]{
                    let v=match src{
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r) if r<=105=>{
                            let r=usize::from(r);if scalar_pending[r]{return Err(error("V62 reads pending scalar"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                                let Some((slot,word))=scalar_values[r]else{return Err(error("V62 reads unbound scalar"));};
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }
                        }
                        _=>return Err(error("V62 unsupported source")),
                    };operands.push(v);
                }
                // ABS then NEG affect raw binary32 bits, including signed zero.
                let a=ir.push(Some(offset),Op::F32SourceModifier(operands[0],abs&1!=0,neg&1!=0));
                let b=ir.push(Some(offset),Op::F32SourceModifier(operands[1],abs&2!=0,neg&2!=0));
                let (a,b)=if base.swaps_sources(){(b,a)}else{(a,b)};
                let mut value=ir.push(Some(offset),Op::IntegerBinary(operation,a,b));
                if omod!=0{
                    let scale=ir.push(Some(offset),Op::Constant([0.0f32,2.0,4.0,0.5][omod as usize].to_bits()));
                    value=ir.push(Some(offset),Op::IntegerBinary(VectorBinary::MulF32,value,scale));
                }
                if clamp{value=ir.push(Some(offset),Op::F32ClampUnit(value));}
                registers[usize::from(dst)]=Some(value);
            }
            Instruction::NativeFmaF32{dst,sources,abs,neg,omod,clamp} =>{
                if synthetic || pixel_reserved(dst){return Err(error("V50 FMA requires explicit ABI and nonreserved destination"));}
                let mut operands=Vec::with_capacity(3);
                for source in sources{
                    let value=match source{
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r) if r<=105=>{
                            let r=usize::from(r);
                            if scalar_pending[r]{return Err(error("V50 FMA reads pending scalar"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                                let Some((slot,word))=scalar_values[r] else{return Err(error("V50 FMA reads unbound scalar"));};
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }
                        }
                        _=>return Err(error("V50 FMA unsupported source")),
                    };operands.push(value);
                }
                let mut value=ir.push(Some(offset),Op::F32Fma(operands[0],operands[1],operands[2],abs,neg));
                if omod!=0{
                    let scale=ir.push(Some(offset),Op::Constant([0.0f32,2.0,4.0,0.5][omod as usize].to_bits()));
                    value=ir.push(Some(offset),Op::IntegerBinary(VectorBinary::MulF32,value,scale));
                }
                if clamp{value=ir.push(Some(offset),Op::F32ClampUnit(value));}
                registers[usize::from(dst)]=Some(value);
            }
            Instruction::NativeFmacF32{dst,src0,src1,abs,neg,omod,clamp} =>{
                if synthetic || pixel_reserved(dst){return Err(error("V50 FMAC requires explicit ABI and nonreserved destination"));}
                let a=match src0{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("V50 FMAC reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V50 FMAC reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("V50 FMAC unsupported source")),
                };
                let b=match src1{
                    VectorSource::Register(r)=>read(r)?,
                    VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                    VectorSource::Scalar(r) if r<=105=>{
                        let r=usize::from(r);if scalar_pending[r]{return Err(error("V50 FMAC reads pending scalar"));}
                        if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                            let Some((slot,word))=scalar_values[r] else{return Err(error("V50 FMAC reads unbound scalar"));};
                            if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                        }
                    }
                    _=>return Err(error("V50 FMAC unsupported source")),
                };
                let c=read(dst)?;
                let mut value=ir.push(Some(offset),Op::F32Fma(a,b,c,abs,neg));
                if omod!=0{
                    let scale=ir.push(Some(offset),Op::Constant([0.0f32,2.0,4.0,0.5][omod as usize].to_bits()));
                    value=ir.push(Some(offset),Op::IntegerBinary(VectorBinary::MulF32,value,scale));
                }
                if clamp{value=ir.push(Some(offset),Op::F32ClampUnit(value));}
                registers[usize::from(dst)]=Some(value);
            }
            Instruction::NativeFloatTriple{dst,sources,mode} =>{
                if synthetic||pixel_reserved(dst)||mode>2{return Err(error("V51 triple ABI"));}
                let a=read(sources[0])?;let b=read(sources[1])?;let c=read(sources[2])?;
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::F32Triple(a,b,c,mode,0,0)));
            }
            Instruction::NativeFloatTripleMixed{dst,sources,mode,abs,neg} =>{
                if synthetic||pixel_reserved(dst)||mode>2{return Err(error("V51 triple ABI"));}
                let mut values=Vec::with_capacity(3);
                for source in sources{
                    let value=match source{
                        VectorSource::Register(r)=>read(r)?,
                        VectorSource::Immediate(bits)=>ir.push(Some(offset),Op::Constant(bits)),
                        VectorSource::Scalar(r) if r<=105=>{
                            let r=usize::from(r);if scalar_pending[r]{return Err(error("V51 triple pending scalar"));}
                            if let Some(value)=scalar_computed[r]{value}else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}else{
                                let Some((slot,word))=scalar_values[r] else{return Err(error("V51 triple unbound scalar"));};
                                if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                            }
                        }
                        _=>return Err(error("V51 triple source")),
                    };values.push(value);
                }
                registers[usize::from(dst)]=Some(ir.push(Some(offset),Op::F32Triple(values[0],values[1],values[2],mode,abs,neg)));
            }
            Instruction::InterpolateMove {..} => return Err(error("primitive parameter coefficients are not yet bound")),
            // V27: explicit raw pointer binding. The host resolves its live
            // root and supplies the shader-derived byte extent before draw.
            // Do not treat a pointer overwritten by a scalar load as the root.
            Instruction::ScalarPointerLoad {dst,base,offset:byte_offset,dwords} => {
                let b=usize::from(base);let d=usize::from(dst);let n=usize::from(dwords);
                if b%2!=0||b+2>106||d+n>106||byte_offset%4!=0||!matches!(dwords,1|2|4|8|16){return Err(error("invalid V27 raw scalar pointer load"));}
                if scalar_values[b..b+2].iter().any(Option::is_some)||scalar_immediate[b..b+2].iter().any(Option::is_some)||scalar_computed[b..b+2].iter().any(Option::is_some)||scalar_pending[b..b+2].iter().any(|v|*v){return Err(error("raw pointer has been overwritten"));}
                let binding=abi.scalar_buffers.iter().find(|binding|binding.sgpr==base).ok_or_else(||error("raw pointer has no explicit ABI binding"))?;
                let buffer=abi.constant_buffers.iter().find(|buffer|buffer.slot==binding.slot).ok_or(CompileError::GraphicsAbi{reason:"raw pointer buffer missing"})?;
                let end=byte_offset.checked_add(u32::from(dwords)*4).ok_or_else(||error("raw pointer load overflows"))?;
                if end>buffer.size{return Err(error("raw pointer load outside declared buffer"));}
                for i in 0..n{if scalar_pending[d+i]{return Err(error("overlapping pending scalar load"));}}
                for i in 0..n{scalar_immediate[d+i]=None;scalar_computed[d+i]=None;scalar_unknown[d+i]=false;scalar_values[d+i]=Some((binding.slot,byte_offset/4+i as u32));scalar_from_buffer[d+i]=true;scalar_pending[d+i]=true;}
            }
            // PHOENIX_V66_DYNAMIC_SMEM: register-offset load through an entry
            // root pointer. The host binds the live root as a 64 KiB window
            // holding only the guest resource's real bytes; each destination
            // SGPR becomes `window[base + soffset + offset + 4i]`, evaluated
            // with the runtime value of `soffset`. No pointer chasing.
            Instruction::NativeScalarPointerLoadReg{dst,base,offset:byte_offset,soffset,dwords} => {
                let b=usize::from(base);let d=usize::from(dst);let n=usize::from(dwords);
                if synthetic||b%2!=0||b+2>106||d+n>106||soffset>105||byte_offset%4!=0||!matches!(dwords,1|2|4|8|16){return Err(error("invalid V66 dynamic scalar pointer load"));}
                if scalar_values[b..b+2].iter().any(Option::is_some)||scalar_immediate[b..b+2].iter().any(Option::is_some)||scalar_computed[b..b+2].iter().any(Option::is_some)||scalar_pending[b..b+2].iter().any(|v|*v){return Err(error("V66 dynamic pointer has been overwritten"));}
                let binding=abi.scalar_buffers.iter().find(|binding|binding.sgpr==base).ok_or_else(||error("V66 dynamic pointer has no explicit ABI binding"))?;
                let buffer=abi.constant_buffers.iter().find(|buffer|buffer.slot==binding.slot).ok_or(CompileError::GraphicsAbi{reason:"V66 dynamic pointer buffer missing"})?;
                if buffer.size!=65536{return Err(error("V66 dynamic pointer requires a 64 KiB root window"));}
                let r=usize::from(soffset);
                if scalar_pending[r]{return Err(error("V66 dynamic pointer offset pending"));}
                let address=if let Some(v)=scalar_computed[r]{v}
                    else if let Some(bits)=scalar_immediate[r]{ir.push(Some(offset),Op::Constant(bits))}
                    else if let Some((slot,word))=scalar_values[r]{
                        if scalar_from_buffer[r]{ir.push(Some(offset),Op::BufferLoad{slot,word})}
                        else{ir.push(Some(offset),Op::UniformConstant{slot,word})}
                    }else{return Err(error("V66 dynamic pointer offset unbound"));};
                if scalar_pending[d..d+n].iter().any(|p|*p){return Err(error("overlapping pending scalar load"));}
                for i in 0..n{
                    let displacement=byte_offset.checked_add(i as u32*4).ok_or_else(||error("V66 displacement overflow"))?;
                    scalar_computed[d+i]=Some(ir.push(Some(offset),Op::DynamicCbvWord{slot:binding.slot,byte_offset:address,displacement}));
                    scalar_values[d+i]=None;scalar_immediate[d+i]=None;scalar_unknown[d+i]=false;scalar_from_buffer[d+i]=false;scalar_pending[d+i]=true;
                }
            }
            // PHOENIX_V70_INTERPOLATION: phase lifetimes, not adjacency.
            // A first phase records its (attribute, component) against the
            // destination; the matching second phase completes it. Programs
            // may batch several first phases, interleave independent work,
            // and schedule second phases afterwards. Loop-top guards reject
            // intervening writes to a pending destination and the read
            // closure rejects reads of a pending register. The intermediate
            // value is never observable independently.
            Instruction::Interpolate {
                phase: InterpolationPhase::First,
                dst,
                coordinate: 0,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_reserved(dst)) && !exporting => {
                if pending_interp[usize::from(dst)].get().is_some() {
                    return Err(error("interpolation first phase repeated before second phase"));
                }
                pending_interp[usize::from(dst)].set(Some((attribute, component)));
            }
            Instruction::Interpolate {
                phase: InterpolationPhase::Second,
                dst,
                coordinate: 1,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_reserved(dst)) && !exporting => {
                match pending_interp[usize::from(dst)].get() {
                    Some((pending_attribute, pending_component))
                        if pending_attribute == attribute && pending_component == component => {
                        pending_interp[usize::from(dst)].set(None);
                    }
                    _ => return Err(error("interpolation second phase without matching first phase")),
                }
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::Interpolate(attribute, component)));
            }
            // PHOENIX_V70_IMAGE_LOAD: MIMG image_load reads integer texels
            // through the resource quad with no sampler. The ABI binding is
            // found by resource SGPR; the quad must be untouched (a timed
            // transfer tag may materialize it before the wait, exactly as
            // for sampled resources).
            Instruction::ImageLoad { dst, coord, resource, dmask, array_coord, tfe }
                if stage == Stage::Pixel && (dst >= 2 || !pixel_span_reserved(dst, dmask.count_ones() as u16 + u16::from(tfe))) && !exporting => {
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource)
                    .ok_or_else(|| error("image_load resource is not mapped by the graphics ABI"))?;
                let base = usize::from(resource);
                if base + 8 > scalar_values.len()
                    || scalar_values[base..base+8].iter().any(Option::is_some)
                    || scalar_immediate[base..base+8].iter().any(Option::is_some)
                    || scalar_computed[base..base+8].iter().any(Option::is_some)
                    || scalar_pending[base..base+8].iter().any(|v| *v) {
                    return Err(error("V70 image_load descriptor overwritten or pending"));
                }
                for r in base..base+8 { desc_consumed[r] = true; }
                if !(1..=15).contains(&dmask) {
                    return Err(error("image_load requires a nonempty RGBA mask"));
                }
                let u = read(coord)?;
                let v = read(coord.wrapping_add(1))?;
                // PHOENIX_V70_DIM5_ARRAY: third coordinate is the array
                // index for DIM=5 loads; TFE appends a fail-flag VGPR.
                let slice = array_coord.map(|z| read(z)).transpose()?;
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let texel = ir.push(Some(offset), Op::TexelLoad { u, v, slice, texture_index });
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst).saturating_add((dmask.count_ones() - 1) as usize)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register = Some(ir.push(Some(offset), Op::SampleChannel { sample: texel, component }));
                }
                if tfe {
                    let flag = ir.push(Some(offset), Op::TexelLoadFail { u, v, slice: slice.expect("TFE implies DIM5 array form"), texture_index });
                    let slot = usize::from(dst) + dmask.count_ones() as usize;
                    registers[slot] = Some(flag);
                }
            }
            Instruction::ImageSampleLz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Instruction::ImageSampleL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } if stage == Stage::Pixel && (dst >= 2 || !pixel_span_reserved(dst, dmask.count_ones() as u16)) && !exporting => {
                // The ABI maps the resource and sampler register pair to the
                // Metal texture and sampler slots. The synthetic ABI keeps the
                // historical s[0:7]/s[8:11] -> texture 0/sampler 0 mapping.
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| {
                        if synthetic {
                            error(
                                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
                            )
                        } else {
                            error("sampling register pair is not mapped by the graphics ABI")
                        }
                    })?;
                // No mutable/raw descriptor register is silently treated as an
                // unchanged Metal texture binding.
                for (base,count) in [(usize::from(resource),8usize),(usize::from(sampler),4usize)]{
                    if base+count>scalar_values.len() || scalar_values[base..base+count].iter().any(Option::is_some)||scalar_immediate[base..base+count].iter().any(Option::is_some)||scalar_computed[base..base+count].iter().any(Option::is_some) || scalar_pending[base..base+count].iter().any(|v|*v){
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base+count { desc_consumed[r] = true; }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                let coord_end = coord
                    .checked_add(1)
                    .ok_or_else(|| error("image sample coordinate pair exceeds v255"))?;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u = read(coord)?;
                let v = read(coord_end)?;
                let lod = if matches!(instruction, Instruction::ImageSampleL { .. }) {
                    let register = coord
                        .checked_add(2)
                        .ok_or_else(|| error("image sample coordinate triple exceeds v255"))?;
                    Some(read(register)?)
                } else {
                    None
                };
                let sample = ir.push(
                    Some(offset),
                    Op::Sample2d {
                        lod,
                        u,
                        v,
                        texture_index,
                        sampler_index,
                    },
                );
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::NativeImageSample2d {dst,coords,resource,sampler,dmask}
                if stage==Stage::Pixel && (dst>=2 || !pixel_span_reserved(dst, dmask.count_ones() as u16)) && !exporting => {
                // The ABI maps the resource and sampler register pair to the
                // Metal texture and sampler slots. The synthetic ABI keeps the
                // historical s[0:7]/s[8:11] -> texture 0/sampler 0 mapping.
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| {
                        if synthetic {
                            error(
                                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
                            )
                        } else {
                            error("sampling register pair is not mapped by the graphics ABI")
                        }
                    })?;
                // No mutable/raw descriptor register is silently treated as an
                // unchanged Metal texture binding.
                for (base,count) in [(usize::from(resource),8usize),(usize::from(sampler),4usize)]{
                    if base+count>scalar_values.len() || scalar_values[base..base+count].iter().any(Option::is_some)||scalar_immediate[base..base+count].iter().any(Option::is_some)||scalar_computed[base..base+count].iter().any(Option::is_some) || scalar_pending[base..base+count].iter().any(|v|*v){
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base+count { desc_consumed[r] = true; }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u=read(coords[0])?;
                let v=read(coords[1])?;
                let sample=ir.push(Some(offset),Op::Sample2dImplicit{u,v,texture_index,sampler_index});
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::NativeImageSample2dArray {dst,coords,resource,sampler,dmask}
                if stage==Stage::Pixel && (dst>=2 || !pixel_span_reserved(dst, dmask.count_ones() as u16)) && !exporting => {
                let binding = abi
                    .texture_bindings
                    .iter()
                    .find(|binding| binding.resource == resource && binding.sampler == sampler)
                    .ok_or_else(|| error("array sampling register pair is not mapped by the graphics ABI"))?;
                for (base,count) in [(usize::from(resource),8usize),(usize::from(sampler),4usize)]{
                    if base+count>scalar_values.len() || scalar_values[base..base+count].iter().any(Option::is_some)||scalar_immediate[base..base+count].iter().any(Option::is_some)||scalar_computed[base..base+count].iter().any(Option::is_some) || scalar_pending[base..base+count].iter().any(|v|*v){
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                    for r in base..base+count { desc_consumed[r] = true; }
                }
                let texture_index = live_texture[usize::from(resource)].unwrap_or(binding.texture);
                let sampler_index = binding.sampler_index;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u=read(coords[0])?;
                let v=read(coords[1])?;
                let array=read(coords[2])?;
                let sample=ir.push(Some(offset),Op::Sample2dArray{u,v,array,texture_index,sampler_index});
                let channels = (0..4).filter(|c| dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register =
                        Some(ir.push(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            // PHOENIX_V41_PACKED_EXPORT: lower the documented full RGBA
            // packed binary16 color export in the ordinary graphics compiler.
            Instruction::NativeCompressedExport { target, sources, done, valid_mask } => {
                if !exec_frames.is_empty() { return Err(error("V70 export inside a divergent EXEC region is unsupported")); }
                if stage != Stage::Pixel || target >= 4 || !valid_mask {
                    return Err(error("invalid packed color export"));
                }
                if ir.colors[usize::from(target)].is_some() {
                    return Err(error("export target is written more than once"));
                }
                let rg = read(sources[0])?;
                let ba = read(sources[1])?;
                let values = [
                    ir.push(Some(offset), Op::ExportHalf(rg, false)),
                    ir.push(Some(offset), Op::ExportHalf(rg, true)),
                    ir.push(Some(offset), Op::ExportHalf(ba, false)),
                    ir.push(Some(offset), Op::ExportHalf(ba, true)),
                ];
                ir.colors[usize::from(target)] = Some(Export { offset, values, done });
                exporting = true;
            }
            Instruction::Export {
                target,
                sources: [a, b, c, d],
            } => {
                if !exec_frames.is_empty() { return Err(error("V70 export inside a divergent EXEC region is unsupported")); }
                let slot = match (stage, target) {
                    (Stage::Vertex, ExportTarget::Position0) => &mut ir.position,
                    (Stage::Vertex, ExportTarget::Parameter(index)) => {
                        &mut ir.parameters[usize::from(index)]
                    }
                    (Stage::Pixel, ExportTarget::RenderTarget { index, .. }) => {
                        &mut ir.colors[usize::from(index)]
                    }
                    (Stage::Pixel, ExportTarget::Depth { .. }) => &mut ir.depth,
                    _ => return Err(error("export target is invalid for this stage")),
                };
                if slot.is_some() {
                    return Err(error("export target is written more than once"));
                }
                *slot = Some(Export {
                    offset,
                    values: [read(a)?, read(b)?, read(c)?, read(d)?],
                    done: matches!(
                        target,
                        ExportTarget::Position0
                            | ExportTarget::RenderTarget { done: true, .. }
                            | ExportTarget::Depth { done: true }
                    ),
                });
                exporting = true;
            }
            // PHOENIX_NATIVE_BATCH_V9: NOPs preserve all stage state,
            // including export ordering and pending memory operations.
            // PHOENIX_NATIVE_BATCH_V10: translated code is resident.
            // PHOENIX_V58_DESCRIPTOR_LIFETIME: materialization is a reaching
            // definition, not a preexisting scalar value. Invalidate the old
            // scalar values only at the actual, validated transfer point.
            Instruction::ScalarNop { cycles } if cycles&0xf000==0x8000 => {
                if synthetic{return Err(error("V58 internal transfer requires explicit stage ABI"));}
                let dst=(cycles&127) as usize;let words=((cycles>>7)&31) as usize;
                if !matches!(words,4|8|16)||dst%4!=0||dst+words>106{return Err(error("V58 invalid descriptor transfer tag"));}
                // PHOENIX_V70_DESC_LIFETIME: resolve the origin code first;
                // a CBV slot match disambiguates spans shared with a texture
                // binding at the same SGPR (sequential rematerialization).
                let tag_code = decoded.get(pc).and_then(|n| match n.instruction {
                    Instruction::ScalarNop { cycles } if cycles & 0xf000 != 0x8000 => Some(cycles as u8),
                    _ => None,
                });
                let code_slot = tag_code.and_then(|code| {
                    abi.descriptor_origin_slots.iter().find(|&&(d, c, _)| usize::from(d) == dst && c == code).map(|&(_, _, slot)| slot)
                });
                let mut cursor=dst;
                while cursor<dst+words{
                    if cursor == dst && words == 4 && code_slot.is_some() {
                        cursor += 4;
                        continue;
                    }
                    // PHOENIX_V71_V58_TEXSPAN: sibling fast path for 8-word
                    // texture transfers whose SGPR quad also carries a
                    // sampler binding (sequential rematerialization); the
                    // origin code resolved above is authoritative.
                    if cursor == dst && words == 8 && code_slot.is_some_and(|slot| abi.texture_bindings.iter().any(|b| usize::from(b.resource) == cursor && b.texture == slot)) {
                        cursor += 8;
                        continue;
                    }
                    let cb=abi.scalar_buffers.iter().any(|b|usize::from(b.sgpr)==cursor);
                    let tex=abi.texture_bindings.iter().any(|b|usize::from(b.resource)==cursor);
                    let samp=abi.texture_bindings.iter().any(|b|usize::from(b.sampler)==cursor);
                    // V77-D: a dynamic (tag code >= 8) 4-word transfer whose
                    // quad is classified ambiguously (shared texture/
                    // sampler bases, or CBV/sampler sharing one quad) is
                    // accepted at span 4: dynamic transfers are proven by
                    // relocation and are 4-word CBV/sampler shaped, texture
                    // transfers are 8 words, and the consumer resolves its
                    // binding statically by (resource, sampler) pair or
                    // scalar-buffer slot. Static transfers keep the strict
                    // unique-binding rule below.
                    let dynamic4 = words==4 && tag_code.is_some_and(|c|c>=8);
                    let span=match (cb,tex,samp){(true,false,false)|(false,false,true)=>4,(false,true,false)=>8,(true,true,false) if words==8=>8,_ if dynamic4 && (cb||tex||samp)=>4,_=>{
                        if std::env::var_os("XENORA_V58_TRACE").is_some() {
                            eprintln!("[v58-trace] offset={offset:#x} dst=s{dst} words={words} cursor=s{cursor} cb={cb} tex={tex} samp={samp} code_slot={code_slot:?} tag_code={tag_code:?} origin_slots={:?} tex_bindings={:?} scalar_buffers={:?}", abi.descriptor_origin_slots, abi.texture_bindings.iter().map(|b|(b.resource,b.sampler,b.texture,b.sampler_index)).collect::<Vec<_>>(), abi.scalar_buffers.iter().map(|b|(b.sgpr,b.slot)).collect::<Vec<_>>());
                        }
                        return Err(error("V58 transfer lacks unique typed descriptor binding"));
                    }};
                    if cursor+span>dst+words{return Err(error("V58 incomplete descriptor transfer"));}
                    cursor+=span;
                }
                // PHOENIX_V70_DESC_LIFETIME: bind this span to the slot the
                // tag's origin code resolved to (validated above).
                if words == 4 {
                    if let Some(slot) = code_slot {
                        for r in dst..dst + 4 { live_slot[r] = Some(slot); }
                    }
                } else if words == 8 {
                    if let Some(slot) = code_slot {
                        live_texture[dst] = Some(slot);
                    }
                }
                for r in dst..dst+words{
                    if scalar_pending[r]{return Err(error("V58 overlapping pending scalar transfer"));}
                    scalar_values[r]=None;scalar_immediate[r]=None;scalar_from_buffer[r]=false;scalar_computed[r]=None;scalar_unknown[r]=false;scalar_pending[r]=true;desc_consumed[r]=false;
                }
            }
            // PHOENIX_V59_SYNCHRONOUS_WAITS: SSA samples and exports have
            // no asynchronous VM/EXP queue. A nonzero LGKM count must not
            // release pending scalar loads. Only the existing LGKM=0 path does.
            Instruction::WaitLoad | Instruction::WaitStore => {},
            Instruction::NativeWaitCounts { lgkm, .. } if lgkm != 0 => {},
            // V77-D: s_mov_b32 null, 0 writes a discarded destination.
            Instruction::NativeNullMove => {},
            Instruction::ScalarNop { .. } | Instruction::VectorNop | Instruction::InstructionPrefetch { .. } => {},
            Instruction::EndProgram => {
                if !loop_stack.is_empty() {
                    return Err(error("loop is not closed by a backward branch"));
                }
                if !exec_frames.is_empty() {
                    return Err(error("V70 divergent EXEC region is not closed by its branch target"));
                }
                if pending_interp.iter().any(|pending| pending.get().is_some()) {
                    return Err(error("interpolation first phase without second phase"));
                }
                if scalar_pending.iter().any(|pending| *pending) {
                    return Err(error("program terminates with an outstanding scalar load"));
                }
                if let Some(next) = decoded.get(pc) {
                    return Err(CompileError::Verify {
                        offset: next.offset,
                        reason: "instruction follows program termination",
                    });
                }
                return Ok(ir);
            }
            // V77-D: unconditional forward branch. Outside a divergent
            // region it opens a constant-false frame, so block writes merge
            // back to the pre-branch values at the target. Inside a frame
            // whose target it jumps to, fallthrough already models it.
            Instruction::Branch { target } => {
                if target <= offset {
                    return Err(error("V70 backward unconditional branch is unsupported"));
                }
                if exec_frames.last().is_some_and(|f| f.target == target) {
                    // Fallthrough into the join: the enclosing frame merge
                    // at the target decides the values.
                } else if exec_frames.is_empty() {
                    let zero = ir.push(Some(offset), Op::Constant(0));
                    exec_frames.push(ExecFrame { predicate: zero, target, saved: registers, written: [false; 256], invert: false });
                } else {
                    return Err(error("V70 unconditional branch crosses a divergent region"));
                }
            }
            _ => {
                return Err(error(
                    "instruction is unsupported at this point in the graphics stage",
                ));
            }
        }
        if let Some((wdst, wspan)) = write_span {
            let end = u16::from(wdst).saturating_add(wspan).min(256);
            for r in u16::from(wdst)..end {
                vgpr_last_write[usize::from(r)] = offset;
            }
        }
        if diag_vgpr {
            recent_instructions.push(format!("{offset:#x}: {instruction}"));
            if recent_instructions.len() > 512 {
                recent_instructions.remove(0);
            }
        }
    }
    Err(CompileError::Verify {
        offset: length,
        reason: "missing program termination",
    })
}

fn emit_values(stage: &StageIr, ir: &mut String, msl: &mut String) {
    if stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Binary(..)))
    {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }

    for (index, &(offset, op)) in stage.values.iter().enumerate() {
        let value = Value(index);
        // V77-D loop control ops emit statements, not value definitions.
        match op {
            Op::LoopPhi { init } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.phi init {init}");
                let _ = writeln!(msl, "    float {value} = {init};");
                continue;
            }
            Op::LoopBegin => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.begin");
                let _ = writeln!(msl, "    do {{");
                continue;
            }
            Op::LoopUpdate { target, source } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.update {target} <- {source}");
                let _ = writeln!(msl, "    {target} = {source};");
                continue;
            }
            Op::LoopBackedge { predicate, continue_when_nonzero } => {
                if let Some(offset) = offset {
                    let _ = write!(ir, "{offset:04x}: ");
                }
                let _ = writeln!(ir, "{value} = loop.backedge pred {predicate} continue_when_nonzero={continue_when_nonzero}");
                if continue_when_nonzero {
                    let _ = writeln!(msl, "    if (!({predicate} != 0.0f)) break;");
                } else {
                    let _ = writeln!(msl, "    if ({predicate} != 0.0f) break;");
                }
                let _ = writeln!(msl, "    }} while (false);");
                continue;
            }
            _ => {}
        }
        let (operation, expression) = match op {
            Op::VertexInput(input, component) => {
                let buffer = match input {
                    Float4Input::Position => "positions",
                    Float4Input::Color => "colors",
                };
                (
                    format!("load.vertex.f32 {buffer}[{component}]"),
                    format!("{buffer}[vertex_id][{component}]"),
                )
            }
            Op::VertexAttribute {
                buffer,
                stride,
                offset,
                format,
                component,
                step_rate,
            } => {
                let index = match step_rate {
                    InputRate::PerVertex => "vertex_id",
                    InputRate::PerInstance => "instance_id",
                };
                let stride_words = stride / 4;
                let word = offset / 4 + if format.is_packed_rgba8() { 0 } else { u32::from(component) };
                let load = format!(
                    "vertex_buffer{buffer}[{index} * {stride_words}u + {word}u]"
                );
                (
                    format!("load.vertex.{format:?} {load}"),
                    format.packed_rgba8_component_msl(&load, component).unwrap_or_else(|| format!("as_type<float>({load})")),
                )
            }
            Op::UniformConstant { slot, word } => (
                format!("load.uniform scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::ScalarAlu(op,left,right)=>{
                let a=format!("as_type<uint>({left})");let b=format!("as_type<uint>({right})");
                let raw=match op{
                    xenora_decoder::ScalarAluOp::LshlB32=>format!("({a} << ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::LshrB32=>format!("({a} >> ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::AshrI32=>format!("as_type<uint>(as_type<int>({a}) >> ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::AddU32=>format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::AddI32=>format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::SubU32=>format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::SubI32=>format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::AndB32=>format!("({a} & {b})"),
                    xenora_decoder::ScalarAluOp::OrB32=>format!("({a} | {b})"),
                    xenora_decoder::ScalarAluOp::XorB32=>format!("({a} ^ {b})"),
                    xenora_decoder::ScalarAluOp::Andn2B32=>format!("({a} & ~{b})"),
                    xenora_decoder::ScalarAluOp::MulI32=>format!("({a} * {b})"),
                    xenora_decoder::ScalarAluOp::MinU32=>format!("min({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MaxU32=>format!("max({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MinI32=>format!("as_type<uint>(min(as_type<int>({a}), as_type<int>({b})))"),
                    xenora_decoder::ScalarAluOp::MaxI32=>format!("as_type<uint>(max(as_type<int>({a}), as_type<int>({b})))"),
                    xenora_decoder::ScalarAluOp::Lshl1AddU32=>format!("(({a} << 1u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl2AddU32=>format!("(({a} << 2u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl3AddU32=>format!("(({a} << 3u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl4AddU32=>format!("(({a} << 4u) + {b})"),
                    _=>unreachable!("V65 scalar op was not admitted"),
                };
                (format!("scalar.{op:?} {left}, {right}"),format!("as_type<float>({raw})"))
            }
            Op::DynamicCbvWord{slot,byte_offset,displacement}=>{
                let addr=format!("(ulong(as_type<uint>({byte_offset}))+{displacement}ul)");
                (format!("s_buffer_load.dynamic slot={slot} offset={byte_offset}+{displacement}"),
                 format!("as_type<float>((({addr}&3ul)==0ul && {addr}<=65532ul) ? scalar_buffer{slot}[uint({addr}>>2)] : 0u)"))
            }
            Op::IndexedCbvLoad{slot,index,component}=>(
                format!("buffer_load_dwordx4.cbv scalar_buffer{slot}[{index}][{component}]"),
                format!("as_type<float>(as_type<uint>({index}) < 4096u ? scalar_buffer{slot}[as_type<uint>({index}) * 4u + {component}u] : 0u)"),
            ),
            Op::BufferLoad { slot, word } => (
                format!("s_buffer_load scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::Constant(bits) => (
                format!("const.f32 0x{bits:08x}"),
                format!("as_type<float>(0x{bits:08x}u)"),
            ),
            Op::ExportHalf(source, high) => {
                let shift = if high {16} else {0};
                (format!("unpack.export.f16 {source}, {shift}"),
                 format!("float(as_type<half>(ushort((as_type<uint>({source}) >> {shift}u) & 0xffffu)))"))
            }
            Op::Unary(operator, source) => (
                format!("unary.{operator:?} {source}"),
                format!(
                    "as_type<float>({})",
                    unary_expression(operator, &format!("as_type<uint>({source})"))
                ),
            ),
            Op::F16Min3(first, second, third) => (
                format!("min3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_min(xenora_f16_min(as_type<uint>({first}), as_type<uint>({second})), as_type<uint>({third})))"
                ),
            ),
            Op::F16Med3(first, second, third) => (
                format!("med3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_med3(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))"
                ),
            ),
            Op::F16Max3(first, second, third) => (
                format!("max3.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_max(xenora_f16_max(as_type<uint>({first}), as_type<uint>({second})), as_type<uint>({third})))"
                ),
            ),
            Op::F32Triple(a,b,c,mode,abs,neg)=>{
                let modifier=|value:Value,i:u8|{
                    let mut raw=format!("as_type<uint>({value})");
                    if abs&(1<<i)!=0{raw=format!("({raw} & 0x7fffffffu)");}
                    if neg&(1<<i)!=0{raw=format!("({raw} ^ 0x80000000u)");}
                    format!("as_type<float>({raw})")
                };
                let (a,b,c)=(modifier(a,0),modifier(b,1),modifier(c,2));
                let expr=match mode{0=>format!("fmin(fmin({a},{b}),{c})"),1=>format!("fmax(fmax({a},{b}),{c})"),_=>format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))")};
                (format!("triple.f32 mode={mode}"),expr)
            }
            Op::F32Reciprocal(a)=>(format!("rcp.f32 {a}"),format!("(1.0f / {a})")),
            Op::F32Sqrt(a)=>(format!("sqrt.f32 {a}"),format!("sqrt({a})")),
            Op::F32Cos(a)=>(format!("cos.f32 {a}"),format!("cos({a})")),
            Op::F32Sin(a)=>(format!("sin.f32 {a}"),format!("sin({a})")),
            Op::F32ClampUnit(a)=>(format!("clamp.unit.f32 {a}"),format!("(isnan({a}) ? 0.0f : clamp({a}, 0.0f, 1.0f))")),
            Op::F32Predicate(op,a,b)=>{
                use xenora_decoder::VectorCompareOp::*;
                let test=match op{
                    CmpLtF32=>format!("({a} < {b})"),
                    CmpGtF32=>format!("({a} > {b})"),
                    CmpLgF32|CmpNeqF32=>format!("(({a} < {b}) || ({a} > {b}))"),
                    CmpEqF32=>format!("({a} == {b})"),
                    CmpLeF32=>format!("({a} <= {b})"),
                    CmpGeF32=>format!("({a} >= {b})"),
                    CmpNgeF32=>format!("!({a} >= {b})"),
                    CmpNleF32=>format!("!({a} <= {b})"),
                    CmpNltF32=>format!("!({a} < {b})"),
                    CmpNgtF32=>format!("!({a} > {b})"),
                    CmpNlgF32=>format!("!(({a} < {b}) || ({a} > {b}))"),
                    CmpOF32=>format!("({a} == {a} && {b} == {b})"),
                    CmpUF32=>format!("!({a} == {a} && {b} == {b})"),
                    CmpFF32=>format!("false"),
                    _=>unreachable!("unsupported lane predicate"),
                };
                (format!("compare.{op:?} {a}, {b}"),format!("({test} ? 1.0f : 0.0f)"))
            }
            Op::LaneSelect(p,a,b)=>(format!("select {p}, {a}, {b}"),format!("(({p} != 0.0f) ? {b} : {a})")),
            Op::LoopPhi { .. } | Op::LoopBegin | Op::LoopUpdate { .. } | Op::LoopBackedge { .. } => unreachable!("loop control ops emitted above"),
            Op::IntEquality(a,b)=>(
                format!("cmpx.eq.u32 {a}, {b}"),
                format!("((as_type<uint>({a}) == as_type<uint>({b})) ? 1.0f : 0.0f)"),
            ),
            Op::F32SourceModifier(value,abs,neg)=>{
                let mut bits=format!("as_type<uint>({value})");
                if abs{bits=format!("({bits} & 0x7fffffffu)");}
                if neg{bits=format!("({bits} ^ 0x80000000u)");}
                (format!("fp32.source.mod {value} abs={abs} neg={neg}"),format!("as_type<float>({bits})"))
            }
            Op::F32Fma(a,b,c,abs,neg)=>{
                let modifier=|value:Value,i:u8|{
                    let mut raw=format!("as_type<uint>({value})");
                    if abs&(1<<i)!=0{raw=format!("({raw} & 0x7fffffffu)");}
                    if neg&(1<<i)!=0{raw=format!("({raw} ^ 0x80000000u)");}
                    format!("as_type<float>({raw})")
                };
                (format!("fma.f32 {a}, {b}, {c}"),format!("fma({}, {}, {})",modifier(a,0),modifier(b,1),modifier(c,2)))
            }
            Op::F16Fma(first, second, third) => (
                format!("fmac.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_fma(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))"
                ),
            ),
            Op::IntegerTernary(operator, a, b, c) => (
                format!("ternary.{operator:?} {a}, {b}, {c}"),
                format!("as_type<float>({})",super::native_wave64::ternary(operator,
                    &format!("(as_type<uint>({a}))"),&format!("(as_type<uint>({b}))"),&format!("(as_type<uint>({c}))"))
                    .expect("integer VOP3 decoder has a complete integer lowering")),
            ),
            Op::IntegerBinary(operator, left, right) => (
                format!("binary.{operator:?} {left}, {right}"),
                format!(
                    "as_type<float>({})",
                    vector_expression(
                        operator,
                        &format!("as_type<uint>({left})"),
                        &format!("as_type<uint>({right})")
                    )
                ),
            ),
            Op::PackedInteger {
                op,
                first,
                second,
                third,
                select,
            } => {
                let bits = |value: Value| format!("as_type<uint>({value})");
                let expression = match third {
                    Some(third) => super::packed_mad_expression(
                        op.lowering(),
                        &bits(first),
                        &bits(second),
                        &bits(third),
                        select,
                    ),
                    None => {
                        super::packed_expression(op.lowering(), &bits(first), &bits(second), select)
                    }
                };
                let operation = match third {
                    Some(third) => format!("packed.{op:?} {first}, {second}, {third}"),
                    None => format!("packed.{op:?} {first}, {second}"),
                };
                (operation, format!("as_type<float>({expression})"))
            }
            Op::PackedDot(op, first, second, third) => (
                format!("dot.{op:?} {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_{}(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))",
                    super::dot_helper_name(op.lowering())
                ),
            ),
            Op::PackedF16 {
                op,
                first,
                second,
                third,
                low_neg,
                high_neg,
                select,
            } => {
                let name = match op {
                    VectorPackedOp::AddF16 => "add",
                    VectorPackedOp::MulF16 => "mul",
                    VectorPackedOp::MinF16 => "min",
                    VectorPackedOp::MaxF16 => "max",
                    VectorPackedOp::FmaF16 => "fma",
                    _ => unreachable!("graphics lift accepts only the binary16 packed forms"),
                };
                let mnemonic = format!("packed.{name}.f16");
                let expression = match third {
                    Some(third) => format!(
                        "as_type<float>(xenora_pk_f16_fma(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third}), {}u, {}u, {}u, {}u, {}u))",
                        low_neg,
                        high_neg,
                        select.low,
                        select.high,
                        if select.clamp { 1 } else { 0 }
                    ),
                    None => format!(
                        "as_type<float>(xenora_pk_f16_{name}(as_type<uint>({first}), as_type<uint>({second}), {}u, {}u, {}u, {}u, {}u))",
                        low_neg,
                        high_neg,
                        select.low,
                        select.high,
                        if select.clamp { 1 } else { 0 }
                    ),
                };
                let operation = match third {
                    Some(third) => format!("{mnemonic} {first}, {second}, {third}"),
                    None => format!("{mnemonic} {first}, {second}"),
                };
                (operation, expression)
            }
            Op::Binary(operator, left, right) => {
                let (mnemonic, symbol) = operator.operator();
                if let Binary::Vector(operation) = operator
                    && (operation.is_f16() || operation.is_pack_f16())
                {
                    (
                        format!("{mnemonic} {left}, {right}"),
                        format!(
                            "as_type<float>({})",
                            vector_expression(
                                operation,
                                &format!("as_type<uint>({left})"),
                                &format!("as_type<uint>({right})")
                            )
                        ),
                    )
                } else {
                    (
                        format!("{mnemonic} {left}, {right}"),
                        format!("{left} {symbol} {right}"),
                    )
                }
            }
            Op::Interpolate(attribute, component) => (
                format!("interpolate.center_perspective.f32 attr{attribute}[{component}]"),
                format!("input.parameter{attribute}[{component}]"),
            ),
            Op::Barycentric(component) => (
                format!("barycentric.f32 {component}"),
                format!("barycentric[{component}]"),
            ),
            Op::Sample2d {
                u,
                v,
                lod,
                texture_index,
                sampler_index,
            } => {
                let operands = format!("tex{texture_index}, samp{sampler_index}, ({u}, {v})");
                let (description, level) = match lod {
                    Some(value) => (
                        format!("sample_l.2d.f32 {operands}, {value}"),
                        value.to_string(),
                    ),
                    None => (format!("sample_lz.2d.f32 {operands}"), String::from("0.0f")),
                };
                (
                    description,
                    format!(
                        "tex{texture_index}.sample(samp{sampler_index}, float2({u}, {v}), level({level}))"
                    ),
                )
            }
            Op::Sample2dImplicit{u,v,texture_index,sampler_index} => (
                format!("sample.2d.f32 tex{texture_index}, samp{sampler_index}, ({u}, {v})"),
                format!("tex{texture_index}.sample(samp{sampler_index}, float2({u}, {v}))"),
            ),
            Op::Sample2dArray{u,v,array,texture_index,sampler_index} => (
                format!("sample.2darray.f32 tex{texture_index}, samp{sampler_index}, ({u}, {v}, {array})"),
                format!("tex{texture_index}.sample(samp{sampler_index}, float3({u}, {v}, float({array})))"),
            ),
            Op::TexelLoad{u,v,slice,texture_index} => (
                format!("image_load.2d tex{texture_index}, ({u}, {v})"),
                match slice {
                    None => format!("((as_type<uint>({u}) < tex{texture_index}.get_width() && as_type<uint>({v}) < tex{texture_index}.get_height()) ? tex{texture_index}.read(uint2(as_type<uint>({u}), as_type<uint>({v}))) : float4(0.0f))"),
                    // DIM5 array load: the texture is declared
                    // texture2d_array (see phoenix_v374_sample_parameters),
                    // whose slice bound is get_array_size(), not get_depth().
                    Some(z) => format!("((as_type<uint>({u}) < tex{texture_index}.get_width() && as_type<uint>({v}) < tex{texture_index}.get_height() && as_type<uint>({z}) < tex{texture_index}.get_array_size()) ? tex{texture_index}.read(uint2(as_type<uint>({u}), as_type<uint>({v})), as_type<uint>({z})) : float4(0.0f))"),
                },
            ),
            Op::TexelLoadFail{u,v,slice,texture_index} => (
                format!("image_load.tfe tex{texture_index}, ({u}, {v}, {slice})"),
                format!("((as_type<uint>({u}) >= tex{texture_index}.get_width() || as_type<uint>({v}) >= tex{texture_index}.get_height() || as_type<uint>({slice}) >= tex{texture_index}.get_array_size()) ? 1.0f : 0.0f)"),
            ),
            Op::SampleChannel { sample, component } => (
                format!("extract.f32 {sample}[{component}]"),
                format!("{sample}[{component}]"),
            ),
        };
        if let Some(offset) = offset {
            let _ = write!(ir, "{offset:04x}: ");
        }
        let _ = writeln!(ir, "{value} = {operation}");
        let ty = if matches!(op, Op::Sample2d { .. } | Op::Sample2dImplicit { .. } | Op::Sample2dArray { .. } | Op::TexelLoad { .. }) {
            "float4"
        } else {
            "float"
        };
        let _ = writeln!(msl, "    {ty} {value} = {expression};");
    }
}

fn emit_export(export: &Export, target: &str, field: &str, ir: &mut String, msl: &mut String) {
    let [a, b, c, d] = export.values;
    let offset = export.offset;
    let _ = writeln!(
        ir,
        "{offset:04x}: export.f32x4 {target}, {a}, {b}, {c}, {d}"
    );
    let _ = writeln!(msl, "    {field} = float4({a}, {b}, {c}, {d});");
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenora_decoder::VectorAluOp;

    fn lift(
        stage: Stage,
        decoded: &[DecodedInstruction],
        length: usize,
    ) -> Result<StageIr, CompileError> {
        super::lift(stage, decoded, length, &GraphicsAbi::synthetic(), true)
    }


    #[test]
    fn phoenix_v41_packed_export_lifts_and_rejects() {
        let make = |target, done, valid_mask| [
            instruction(0, Instruction::MoveB32 {dst:8, src:VectorSource::Immediate(0x34003800)}),
            instruction(8, Instruction::MoveB32 {dst:9, src:VectorSource::Immediate(0x3c003a00)}),
            instruction(16, Instruction::NativeCompressedExport {target, sources:[8,9], done, valid_mask}),
            instruction(24, Instruction::EndProgram),
        ];
        let program = make(0,true,true);
        let p = lift(Stage::Pixel,&program,28).unwrap();
        assert!(p.colors[0].as_ref().unwrap().done);
        assert!(matches!(p.values[2].1, Op::ExportHalf(Value(0),false)));
        assert!(matches!(p.values[3].1, Op::ExportHalf(Value(0),true)));
        assert!(matches!(p.values[4].1, Op::ExportHalf(Value(1),false)));
        assert!(matches!(p.values[5].1, Op::ExportHalf(Value(1),true)));
        let mut ir=String::new(); let mut msl=String::new();
        emit_values(&p,&mut ir,&mut msl);
        assert!(msl.contains(">> 16u"));
        assert!(msl.contains("as_type<half>(ushort("));
        assert!(lift(Stage::Pixel,&make(4,true,true),28).is_err());
        assert!(lift(Stage::Pixel,&make(0,true,false),28).is_err());
        assert!(lift(Stage::Vertex,&program,28).is_err());
        let mut duplicate=program.to_vec();
        duplicate.insert(3,instruction(24,Instruction::NativeCompressedExport{target:0,sources:[8,9],done:true,valid_mask:true}));
        duplicate[4].offset=32;
        assert!(lift(Stage::Pixel,&duplicate,36).is_err());
    }

    const SAMPLE_OFFSET: usize = 8;

    fn pixel_sample(dst: u8, coord: u8, resource: u8) -> Result<StageIr, CompileError> {
        let init = |offset, dst, value: f32| DecodedInstruction {
            offset,
            byte_len: 4,
            instruction: Instruction::MoveB32 {
                dst,
                src: VectorSource::Immediate(value.to_bits()),
            },
        };
        let instructions = [
            init(0, 254, 0.25),
            init(4, 255, 0.75),
            DecodedInstruction {
                offset: SAMPLE_OFFSET,
                byte_len: 8,
                instruction: Instruction::ImageSampleLz {
                    dst,
                    coord,
                    resource,
                    sampler: 8,
                    dmask: 0xf,
                },
            },
            DecodedInstruction {
                offset: 16,
                byte_len: 8,
                instruction: Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [252, 253, 254, 255],
                },
            },
            DecodedInstruction {
                offset: 24,
                byte_len: 4,
                instruction: Instruction::EndProgram,
            },
        ];
        lift(Stage::Pixel, &instructions, 28)
    }

    fn instruction(offset: usize, instruction: Instruction) -> DecodedInstruction {
        DecodedInstruction {
            offset,
            byte_len: 4,
            instruction,
        }
    }

    fn half_pixel_program(select: PackedSelect, low_neg: u8) -> Vec<DecodedInstruction> {
        vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3c00_3c00),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF16ToF32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorPackedFloatVop3 {
                    op: VectorPackedOp::AddF16,
                    dst: 10,
                    src0: 9,
                    src1: 9,
                    low_neg,
                    high_neg: 0,
                    select,
                },
            ),
            instruction(
                12,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [10, 10, 10, 10],
                },
            ),
            instruction(16, Instruction::EndProgram),
        ]
    }

    #[test]
    fn accepts_half_conversions_and_packed_arithmetic() {
        let ir = lift(
            Stage::Pixel,
            &half_pixel_program(PackedSelect::DEFAULT, 0),
            20,
        )
        .unwrap();
        assert!(matches!(
            ir.values[1].1,
            Op::Unary(VectorUnary::ConvertF16ToF32, Value(0))
        ));
        assert!(matches!(
            ir.values[2].1,
            Op::PackedF16 {
                op: VectorPackedOp::AddF16,
                first: Value(1),
                second: Value(1),
                third: None,
                ..
            }
        ));
    }

    #[test]
    fn accepts_non_default_half_fields() {
        for (select, low_neg) in [
            (
                PackedSelect {
                    low: 1,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (
                PackedSelect {
                    high: 0b011,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (
                PackedSelect {
                    clamp: true,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (PackedSelect::DEFAULT, 1),
        ] {
            let ir = lift(Stage::Pixel, &half_pixel_program(select, low_neg), 20)
                .expect("non-default packed fields are accepted");
            assert!(matches!(
                ir.values[2].1,
                Op::PackedF16 {
                    select: actual,
                    low_neg: actual_neg,
                    ..
                } if actual == select && actual_neg == low_neg
            ));
        }
    }


    #[test]
    fn phoenix_v32_graphics_unary_immediate(){
        let instructions=vec![instruction(0,Instruction::VectorUnary{op:VectorUnaryOp::NotB32,dst:8,src:VectorSource::Immediate(0x12345678)}),instruction(4,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,8,8,8]}),instruction(8,Instruction::EndProgram)];
        let ir=lift(Stage::Pixel,&instructions,12).unwrap();assert!(matches!(ir.values[0].1,Op::Constant(0x12345678)));assert!(matches!(ir.values[1].1,Op::Unary(VectorUnary::Not,Value(0))));
    }

    #[test]
    fn phoenix_v77_loop_lowers_to_do_while() {
        use xenora_decoder::VectorAluOp;
        // v8 += v10; v9 += 1.0; while (v9 < v10) repeat. (Vertex stage:
        // binary32 VectorAlu arithmetic is vertex-only in this lifter.)
        let instructions = vec![
            instruction(0, Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0) }),
            instruction(4, Instruction::MoveB32 { dst: 9, src: VectorSource::Immediate(0) }),
            instruction(8, Instruction::MoveB32 { dst: 10, src: VectorSource::Immediate(0x4040_0000) }),
            instruction(12, Instruction::MoveB32 { dst: 11, src: VectorSource::Immediate(0x3f80_0000) }),
            instruction(16, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 10 }),
            instruction(20, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 9, src0: VectorSource::Register(9), src1: 11 }),
            instruction(24, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(9), src1: 10 }),
            instruction(28, Instruction::BranchVccNonzero { target: 16 }),
            instruction(32, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Vertex, &instructions, 36).expect("accumulator loop lifts");
        assert!(ir.values.iter().any(|(_, v)| matches!(v, Op::LoopBegin)));
        assert!(ir.values.iter().any(|(_, v)| matches!(v, Op::LoopBackedge { continue_when_nonzero: true, .. })));
        let mut text = String::new();
        let mut msl = String::new();
        emit_values(&ir, &mut text, &mut msl);
        assert!(msl.contains("do {"), "{msl}");
        assert!(msl.contains("while (false)"), "{msl}");
        assert!(msl.contains("break;"), "{msl}");
        assert!(text.contains("loop.phi"), "{text}");

        // A backward branch whose body writes a register with no initial
        // value is an honest refusal, not a silent zero.
        let uninit = vec![
            instruction(0, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 8 }),
            instruction(4, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(8), src1: 8 }),
            instruction(8, Instruction::BranchVccNonzero { target: 0 }),
            instruction(12, Instruction::EndProgram),
        ];
        assert!(lift(Stage::Vertex, &uninit, 16).is_err());

        // Nested loops: inner counter resets each outer iteration; both
        // backedges close their own do-while.
        let nested = vec![
            instruction(0, Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0) }),
            instruction(4, Instruction::MoveB32 { dst: 9, src: VectorSource::Immediate(0) }),
            instruction(8, Instruction::MoveB32 { dst: 10, src: VectorSource::Immediate(0x4000_0000) }),
            instruction(12, Instruction::MoveB32 { dst: 11, src: VectorSource::Immediate(0x3f80_0000) }),
            instruction(16, Instruction::MoveB32 { dst: 12, src: VectorSource::Immediate(0) }),
            instruction(20, Instruction::MoveB32 { dst: 13, src: VectorSource::Immediate(0x4000_0000) }),
            // outer header 24: v9 += 1.0; v12 = 0
            instruction(24, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 9, src0: VectorSource::Register(9), src1: 11 }),
            instruction(28, Instruction::MoveB32 { dst: 12, src: VectorSource::Immediate(0) }),
            // inner header 32: v8 += v10; v12 += 1.0; while v12 < v10
            instruction(32, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 10 }),
            instruction(36, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 12, src0: VectorSource::Register(12), src1: 11 }),
            instruction(40, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(12), src1: 10 }),
            instruction(44, Instruction::BranchVccNonzero { target: 32 }),
            // while v9 < v13 repeat outer
            instruction(48, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(9), src1: 13 }),
            instruction(52, Instruction::BranchVccNonzero { target: 24 }),
            instruction(56, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Vertex, &nested, 60).expect("nested loops lift");
        let mut text = String::new();
        let mut msl = String::new();
        emit_values(&ir, &mut text, &mut msl);
        assert_eq!(msl.matches("do {").count(), 2, "{msl}");
        assert_eq!(msl.matches("while (false)").count(), 2, "{msl}");
    }

    #[test]
    fn phoenix_v31_graphics_integer_ternary() {
        use xenora_decoder::VectorIntegerTernaryVop3Op as T;
        let instructions=vec![
            instruction(0,Instruction::MoveB32{dst:8,src:VectorSource::Immediate(0x12345678)}),
            instruction(4,Instruction::VectorIntegerMixedVop3{op:T::BfeU32,dst:9,src0:VectorSource::Register(8),src1:VectorSource::Immediate(4),src2:VectorSource::Immediate(8)}),
            instruction(12,Instruction::VectorIntegerTernaryVop3{op:T::Med3U32,dst:10,src0:8,src1:9,src2:9}),
            instruction(20,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[10,10,10,10]}),
            instruction(24,Instruction::EndProgram),
        ];
        let ir=lift(Stage::Pixel,&instructions,28).expect("integer ternary stage");
        assert!(ir.values.iter().any(|(_,v)|matches!(v,Op::IntegerTernary(super::super::VectorTernary::BfeU32,..))));
        assert!(ir.values.iter().any(|(_,v)|matches!(v,Op::IntegerTernary(super::super::VectorTernary::Med3U32,..))));
        let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
        assert!(text.contains("BfeU32"));assert!(text.contains("Med3U32"));assert!(msl.contains("as_type<float>"));
    }

    #[test]
    fn accepts_bitwise_unary_and_integer_binary_operations() {
        let instructions = vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3f00_0000),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::NotB32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorAlu {
                    op: VectorAluOp::XorB32,
                    dst: 10,
                    src0: VectorSource::Register(9),
                    src1: 9,
                },
            ),
            instruction(
                12,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF32ToI32,
                    dst: 11,
                    src: VectorSource::Register(10),
                },
            ),
            instruction(
                16,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [11, 11, 11, 11],
                },
            ),
            instruction(20, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 24).expect("lift integer math");
        assert!(matches!(
            ir.values[1].1,
            Op::Unary(VectorUnary::Not, Value(0))
        ));
        assert!(matches!(
            ir.values[2].1,
            Op::IntegerBinary(VectorBinary::Xor, Value(1), Value(1))
        ));
        assert!(matches!(
            ir.values[3].1,
            Op::Unary(VectorUnary::ConvertF32ToI32, Value(2))
        ));
    }

    fn packed_program(select: PackedSelect) -> Vec<DecodedInstruction> {
        vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3800_3800),
                },
            ),
            instruction(
                4,
                Instruction::MoveB32 {
                    dst: 9,
                    src: VectorSource::Immediate(0x0400_0400),
                },
            ),
            instruction(
                8,
                Instruction::VectorPackedVop3 {
                    op: VectorPackedOp::AddI16,
                    dst: 10,
                    src0: 8,
                    src1: 9,
                    select,
                },
            ),
            instruction(
                12,
                Instruction::VectorPackedDotVop3 {
                    op: VectorPackedOp::Dot2I16,
                    dst: 11,
                    src0: 10,
                    src1: 10,
                    src2: 10,
                },
            ),
            instruction(
                16,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [11, 11, 11, 11],
                },
            ),
            instruction(20, Instruction::EndProgram),
        ]
    }

    #[test]
    fn accepts_packed_integer_and_dot_operations() {
        let ir = lift(Stage::Pixel, &packed_program(PackedSelect::DEFAULT), 24).unwrap();
        assert!(matches!(
            ir.values[2].1,
            Op::PackedInteger {
                op: VectorPackedOp::AddI16,
                first: Value(0),
                second: Value(1),
                third: None,
                ..
            }
        ));
        assert!(matches!(
            ir.values[3].1,
            Op::PackedDot(VectorPackedOp::Dot2I16, Value(2), Value(2), Value(2))
        ));
        let selected = PackedSelect {
            low: 1,
            ..PackedSelect::DEFAULT
        };
        let ir = lift(Stage::Pixel, &packed_program(selected), 24)
            .expect("non-default packed integer selection is accepted");
        assert!(matches!(
            ir.values[2].1,
            Op::PackedInteger { select, .. } if select == selected
        ));
    }

    #[test]
    fn helper_blocks_follow_the_emitted_operations() {
        let ir = lift(
            Stage::Pixel,
            &half_pixel_program(PackedSelect::DEFAULT, 0),
            20,
        )
        .unwrap();
        assert!(uses_packed_f16(&ir));
        assert!(uses_half_conversion(&ir));
        assert!(!uses_integer_to_half(&ir));
        assert!(!uses_float_int(&ir));
        assert!(!uses_dots(&ir));
    }

    #[test]
    fn accepts_rounding_fract_and_frexp_forms() {
        let instructions = vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3e99_999a),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF16ToF32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::RoundNearestEvenF16,
                    dst: 10,
                    src: VectorSource::Register(9),
                },
            ),
            instruction(
                12,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::FractF32,
                    dst: 11,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                16,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::FrexpMantF32,
                    dst: 12,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(20, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 24).expect("lift rounding/fract/frexp");
        assert!(uses_half_rounding(&ir));
        assert!(uses_half_conversion(&ir));
        assert!(uses_f32_fract(&ir));
        assert!(!uses_half_fract(&ir));
        assert!(!uses_packed_f16(&ir));
    }

    #[test]
    fn samples_with_upper_register_spans() {
        let ir = pixel_sample(252, 254, 0).unwrap();
        assert_eq!(
            ir.colors[0].as_ref().unwrap().values.map(|value| value.0),
            [3, 4, 5, 6]
        );
        assert!(matches!(
            ir.values[2],
            (
                Some(SAMPLE_OFFSET),
                Op::Sample2d {
                    lod: None,
                    u: Value(0),
                    v: Value(1),
                    texture_index: 0,
                    sampler_index: 0
                }
            )
        ));
        for (component, (offset, op)) in (0..4).zip(&ir.values[3..]) {
            assert_eq!(*offset, Some(SAMPLE_OFFSET));
            assert!(matches!(
                op,
                Op::SampleChannel { sample: Value(2), component: actual }
                    if *actual == component
            ));
        }
    }

    fn abi_with_attributes() -> GraphicsAbi {
        GraphicsAbi {
            indexed_cbvs: Vec::new(), vertex_buffers: vec![VertexBuffer {
                slot: 0,
                stride: 20,
                step_rate: InputRate::PerVertex,
            }],
            vertex_attributes: vec![
                VertexAttribute {
                    vgpr: 0,
                    buffer: 0,
                    offset: 0,
                    format: VertexFormat::Float32x4,
                },
                VertexAttribute {
                    vgpr: 4,
                    buffer: 0,
                    offset: 16,
                    format: VertexFormat::Float32,
                },
            ],
            ..GraphicsAbi::default()
        }
    }


    #[test]
    fn phoenix_v37_2_packed_vertex_attributes() {
        for format in [VertexFormat::Unorm8x4, VertexFormat::Uint8x4,
                       VertexFormat::Snorm8x4, VertexFormat::Sint8x4] {
            assert_eq!(format.byte_width(), 4);
            assert_eq!(format.components(), 4);
            let mut abi = abi_with_attributes();
            abi.vertex_buffers[0].stride = 4;
            abi.vertex_attributes.truncate(1);
            abi.vertex_attributes[0].format = format;
            super::validate_graphics_abi(&abi).expect("packed attribute fits one dword");
            let instructions = [
                instruction(0, Instruction::Export { target: ExportTarget::Position0, sources: [0,1,2,3] }),
                instruction(4, Instruction::EndProgram),
            ];
            let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false).unwrap();
            let (mut ir_text, mut msl) = (String::new(), String::new());
            super::emit_values(&ir, &mut ir_text, &mut msl);
            for component in 0..4 {
                let expr = format.packed_rgba8_component_msl("vertex_buffer0[vertex_id * 1u + 0u]", component).unwrap();
                assert!(msl.contains(&expr), "missing channel {component}: {msl}");
            }
            assert!(!msl.contains("vertex_buffer0[vertex_id * 1u + 1u]"));
            assert!(format.packed_rgba8_component_msl("word", 4).is_none());
            abi.vertex_attributes[0].offset = 4;
            assert!(super::validate_graphics_abi(&abi).is_err());
        }
        let mut abi = abi_with_attributes();
        abi.vertex_attributes[0].format = VertexFormat::Unorm8x4;
        abi.vertex_attributes[1].offset = 4;
        abi.vertex_buffers[0].stride = 8;
        assert!(super::validate_graphics_abi(&abi).is_ok());
        abi.vertex_attributes[1].vgpr = 3;
        assert!(super::validate_graphics_abi(&abi).is_err());
    }

    #[test]
    fn explicit_vertex_attributes_lower_to_indexed_buffer_loads() {
        let abi = abi_with_attributes();
        let instructions = [
            instruction(
                0,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 1, 2, 3],
                },
            ),
            instruction(4, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false)
            .expect("lift explicit vertex attributes");
        assert_eq!(ir.values.len(), 5);
        assert_eq!(
            ir.values[0].1,
            Op::VertexAttribute {
                buffer: 0,
                stride: 20,
                offset: 0,
                format: VertexFormat::Float32x4,
                component: 0,
                step_rate: InputRate::PerVertex,
            }
        );
        assert_eq!(
            ir.values[4].1,
            Op::VertexAttribute {
                buffer: 0,
                stride: 20,
                offset: 16,
                format: VertexFormat::Float32,
                component: 0,
                step_rate: InputRate::PerVertex,
            }
        );
        let (mut ir_text, mut msl) = (String::new(), String::new());
        super::emit_values(&ir, &mut ir_text, &mut msl);
        assert!(msl.contains("vertex_buffer0[vertex_id * 5u + 4u]"), "{msl}");
        assert!(ir_text.contains("load.vertex.Float32x4"), "{ir_text}");
    }

    #[test]
    fn instance_rate_attributes_use_the_instance_id() {
        let mut abi = abi_with_attributes();
        abi.vertex_buffers[0].step_rate = InputRate::PerInstance;
        let instructions = [
            instruction(
                0,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 1, 2, 3],
                },
            ),
            instruction(4, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false).unwrap();
        let (mut ir_text, mut msl) = (String::new(), String::new());
        super::emit_values(&ir, &mut ir_text, &mut msl);
        assert!(msl.contains("vertex_buffer0[instance_id * 5u + 0u]"), "{msl}");
    }

    #[test]
    fn initialized_scalar_constant_moves_succeed() {
        let abi = GraphicsAbi {
            indexed_cbvs: Vec::new(), constant_buffers: vec![ConstantBuffer { slot: 3, size: 16 }],
            scalar_constants: vec![ScalarConstant {
                sgpr: 0,
                slot: 3,
                word: 2,
            }],
            ..GraphicsAbi::default()
        };
        let instructions = [
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 0,
                    src: VectorSource::Scalar(0),
                },
            ),
            instruction(
                4,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 0, 0, 0],
                },
            ),
            instruction(8, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 12, &abi, false).unwrap();
        assert_eq!(ir.values[0].1, Op::UniformConstant { slot: 3, word: 2 });
    }

    #[test]
    fn scalar_buffer_loads_require_waitcnt_and_stay_in_bounds() {
        let abi = GraphicsAbi {
            indexed_cbvs: Vec::new(), constant_buffers: vec![ConstantBuffer { slot: 2, size: 16 }],
            scalar_buffers: vec![ScalarBuffer {
                sgpr: 8,
                slot: 2,
            }],
            ..GraphicsAbi::default()
        };
        let load = instruction(
            0,
            Instruction::ScalarBufferLoad {
                dst: 0,
                resource: 8,
                offset: 4,
                soffset: None,
                dwords: 1,
            },
        );
        let read = instruction(
            4,
            Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Scalar(0),
            },
        );
        let wait = instruction(8, Instruction::WaitScalarLoad);
        let export = instruction(
            12,
            Instruction::Export {
                target: ExportTarget::Position0,
                sources: [0, 0, 0, 0],
            },
        );
        let end = instruction(16, Instruction::EndProgram);
        assert!(matches!(
            super::lift(
                Stage::Vertex,
                &[load, read, export, end],
                20,
                &abi,
                false
            ),
            Err(CompileError::Verify { offset: 4, reason })
                if reason == "scalar load result is read before s_waitcnt lgkmcnt(0)"
        ));
        let ir = super::lift(
            Stage::Vertex,
            &[load, wait, read, export, end],
            20,
            &abi,
            false,
        )
        .expect("lift scalar buffer load after waitcnt");
        assert_eq!(ir.values[0].1, Op::BufferLoad { slot: 2, word: 1 });

        let out_of_bounds = instruction(
            0,
            Instruction::ScalarBufferLoad {
                dst: 0,
                resource: 8,
                offset: 16,
                soffset: None,
                dwords: 1,
            },
        );
        assert!(matches!(
            super::lift(
                Stage::Vertex,
                &[out_of_bounds, wait, read, export, end],
                20,
                &abi,
                false
            ),
            Err(CompileError::Verify { reason, .. })
                if reason == "scalar buffer load exceeds the declared constant buffer"
        ));
    }

    #[test]
    fn graphics_abi_validation_rejects_ambiguous_metadata() {
        let valid = abi_with_attributes();
        assert!(validate_graphics_abi(&valid).is_ok());

        let mut overlapping = valid.clone();
        overlapping.vertex_attributes[1].vgpr = 3;
        assert!(matches!(
            validate_graphics_abi(&overlapping),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute VGPR ranges overlap"
        ));

        let mut undeclared = valid.clone();
        undeclared.vertex_attributes[0].buffer = 5;
        assert!(matches!(
            validate_graphics_abi(&undeclared),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute names an undeclared vertex buffer"
        ));

        let mut past_stride = valid.clone();
        past_stride.vertex_attributes[1].offset = 17;
        assert!(matches!(
            validate_graphics_abi(&past_stride),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute offset must be a multiple of four"
        ));
        past_stride.vertex_attributes[1].offset = 16;
        past_stride.vertex_buffers[0].stride = 16;
        assert!(matches!(
            validate_graphics_abi(&past_stride),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute reads past the declared stride"
        ));

        let mut duplicate_slot = valid.clone();
        duplicate_slot.constant_buffers = vec![ConstantBuffer { slot: 0, size: 4 }];
        assert!(matches!(
            validate_graphics_abi(&duplicate_slot),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "graphics ABI binding slots are not unique"
        ));
    }

    #[test]
    fn rejects_invalid_sample_spans_before_reading_operands() {
        for (dst, coord, resource, expected) in [
            (252, 255, 0, "image sample coordinate pair exceeds v255"),
            (253, 254, 0, "image sample result span exceeds v255"),
            (255, 2, 0, "image sample result span exceeds v255"),
            // v200 is neither written nor a seeded pixel input (VGPR0-3
            // are sample/center barycentrics), so the read still rejects.
            (252, 200, 0, "source VGPR is uninitialized or reserved"),
            (
                253,
                255,
                4,
                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
            ),
        ] {
            assert!(
                matches!(
                    pixel_sample(dst, coord, resource),
                    Err(CompileError::Verify { offset: SAMPLE_OFFSET, reason })
                        if reason == expected
                ),
                "expected a failure at the sample instruction for v{dst}, v{coord}, s{resource}"
            );
        }
    }
}

// PHOENIX_FIRST_LIGHT_V27

#[cfg(test)]
#[test]
fn phoenix_v28_scalar_descriptor_overlap(){
    let mut abi=GraphicsAbi::default();abi.constant_buffers=vec![ConstantBuffer{slot:1,size:64},ConstantBuffer{slot:2,size:64}];abi.scalar_buffers=vec![ScalarBuffer{sgpr:4,slot:1},ScalarBuffer{sgpr:6,slot:2}];
    assert!(validate_graphics_abi(&abi).is_err());abi.scalar_buffers[1].sgpr=8;assert!(validate_graphics_abi(&abi).is_ok());
}

// PHOENIX_FIRST_LIGHT_V28


// PHOENIX_V37_4_NATIVE_BINDINGS
// Textures and samplers occupy independent binding namespaces. A shader
// may sample two textures with one sampler, or one texture with two samplers.
// Textures loaded through the DIM5 array form (TexelLoad with a slice, or
// its TFE fail-flag companion) are declared texture2d_array so the
// emitted read(coord, slice) and get_array_size() bounds check are valid
// Metal. A texture also sampled through Sample2d/Sample2dImplicit keeps
// the plain texture2d declaration (mixed use stays unsupported, as
// before) because sampled array reads would need a slice argument the
// sampled ops do not carry.
fn phoenix_v374_sample_parameters_with_array(bindings:&[TextureBinding], array_textures:&std::collections::BTreeSet<u8>)->Vec<String>{
    let textures:std::collections::BTreeSet<_>=bindings.iter().map(|b|b.texture).collect();
    let samplers:std::collections::BTreeSet<_>=bindings.iter().map(|b|b.sampler_index).collect();
    textures.into_iter().map(|texture|{
        if array_textures.contains(&texture) {
            format!("texture2d_array<float, access::sample> tex{texture} [[texture({texture})]]")
        } else {
            format!("texture2d<float, access::sample> tex{texture} [[texture({texture})]]")
        }
    })
        .chain(samplers.into_iter().map(|sampler|format!("sampler samp{sampler} [[sampler({sampler})]]"))).collect()
}
#[cfg(test)]
#[test]
fn phoenix_v37_4_shared_sampler_and_texture_declarations(){
    let bindings=[TextureBinding{resource:0,sampler:16,texture:1,sampler_index:2},TextureBinding{resource:8,sampler:16,texture:6,sampler_index:2},TextureBinding{resource:0,sampler:20,texture:1,sampler_index:3}];
    let p=phoenix_v374_sample_parameters_with_array(&bindings,&std::collections::BTreeSet::new());
    assert_eq!(p.len(),4);
    for tag in ["[[texture(1)]]","[[texture(6)]]","[[sampler(2)]]","[[sampler(3)]]"] {assert_eq!(p.iter().filter(|s|s.contains(tag)).count(),1);}
}


// PHOENIX_V47_SHADER_EXECUTION
#[cfg(test)]
#[test]
fn phoenix_v47_scalar_mov_preserves_literal_and_rejects_pending() {
    use xenora_decoder::{ScalarUnaryOp,ScalarSource};
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:8,src:ScalarSource::Immediate(0x3f800000)}),
        d(4,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:9,src:ScalarSource::Register(8)}),
        d(8,Instruction::MoveB32{dst:0,src:VectorSource::Scalar(9)}),
        d(12,Instruction::Export{target:ExportTarget::Position0,sources:[0;4]}),
        d(16,Instruction::EndProgram),
    ];
    let abi=GraphicsAbi::default();
    let result=lift(Stage::Vertex,&nodes,20,&abi,false).unwrap();
    assert!(result.values.iter().any(|(_,op)|matches!(op,Op::Constant(0x3f800000))));
    let mut bad=nodes;
    bad[0].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:8,src:ScalarSource::Register(10)};
    assert!(lift(Stage::Vertex,&bad,20,&abi,false).is_err());
    bad[0].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:126,src:ScalarSource::Immediate(0)};
    assert!(lift(Stage::Vertex,&bad,20,&abi,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v47_packed_color_conversion_uses_bitwise_helper() {
    use xenora_decoder::VectorAluOp;
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        d(4,Instruction::MoveB32{dst:3,src:VectorSource::Immediate(0)}),
        d(8,Instruction::VectorAlu{op:VectorAluOp::CvtPkrtzF16F32,dst:4,src0:VectorSource::Register(2),src1:3}),
        d(12,Instruction::NativeCompressedExport{target:0,sources:[4,4],done:true,valid_mask:true}),
        d(16,Instruction::EndProgram),
    ];
    let result=lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).unwrap();
    assert!(result.values.iter().any(|(_,op)|matches!(op,Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32,_,_))));
    let mut ir=String::new();let mut msl=String::new();
    emit_values(&result,&mut ir,&mut msl);
    assert!(msl.contains("xenora_pkrtz_f16(as_type<uint>"));
}


// PHOENIX_V49_SIGNATURE_RECOVERY
#[cfg(test)]
#[test]
fn phoenix_v49_fragment_float_arithmetic_explicit_only() {
    use xenora_decoder::VectorAluOp;
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0.25f32.to_bits())}),
        d(4,Instruction::MoveB32{dst:3,src:VectorSource::Immediate(0.5f32.to_bits())}),
        d(8,Instruction::VectorAlu{op:VectorAluOp::AddF32,dst:4,src0:VectorSource::Register(2),src1:3}),
        d(12,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[4,4,4,4]}),
        d(16,Instruction::EndProgram),
    ];
    let out=lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).unwrap();
    let mut ir=String::new();let mut msl=String::new();emit_values(&out,&mut ir,&mut msl);
    assert!(out.values.iter().any(|(_,op)|matches!(op,Op::Binary(Binary::Vector(VectorBinary::AddF32),_,_))));
    assert!(msl.contains(" + "));
    assert!(lift(Stage::Pixel,&nodes,20,&GraphicsAbi::synthetic(),true).is_err());
    let mut bad=nodes;bad[2].instruction=Instruction::VectorAlu{op:VectorAluOp::AddF32,dst:1,src0:VectorSource::Register(2),src1:3};
    assert!(lift(Stage::Pixel,&bad,20,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v50_explicit_fma_is_fused(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(4,Instruction::NativeFmaF32{dst:3,sources:[VectorSource::Register(2),VectorSource::Immediate(0x40000000),VectorSource::Immediate(0x40400000)],abs:0,neg:0,omod:0,clamp:false}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[3;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("fma("));assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32Fma(..))));
    let mut bad=nodes;bad[1].instruction=Instruction::NativeFmaF32{dst:3,sources:[VectorSource::Scalar(50);3],abs:0,neg:0,omod:0,clamp:false};
    assert!(lift(Stage::Pixel,&bad,16,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_mask_raster_proof(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mut nodes=[n(0,Instruction::NativeMaskPair{dst:14,src:126,wqm:false}),
        n(4,Instruction::NativeMaskPair{dst:126,src:126,wqm:true}),
        n(8,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(12,Instruction::NativeMaskPair{dst:126,src:14,wqm:false}),
        n(16,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(20,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskPair{dst:126,src:16,wqm:false};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskPair{dst:126,src:14,wqm:false};
    nodes[2].instruction=Instruction::MoveB32{dst:2,src:VectorSource::Scalar(14)};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v53_raster_mask_and(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mut nodes=[n(0,Instruction::NativeMaskPair{dst:14,src:126,wqm:false}),
        n(4,Instruction::NativeMaskPair{dst:126,src:126,wqm:true}),
        n(8,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(12,Instruction::NativeMaskLogic{dst:126,src0:126,src1:14,op:0}),
        n(16,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(20,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:14,src1:126,op:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:126,src1:16,op:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:126,src1:14,op:1};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v55_implicit_sample_emission(){
    // Isolate emission from the separate descriptor-binding proof.
    let mut stage=StageIr::default();
    let u=stage.push(Some(0),Op::Constant(0x3e800000));
    let v=stage.push(Some(4),Op::Constant(0x3f000000));
    stage.push(Some(8),Op::Sample2dImplicit{u,v,texture_index:0,sampler_index:0});
    let mut ir=String::new();let mut msl=String::new();emit_values(&stage,&mut ir,&mut msl);
    assert!(msl.contains(".sample(samp0, float2("));assert!(!msl.contains("level("));
}

#[cfg(test)]
#[test]
fn phoenix_v58_timed_descriptor_lift(){
    let abi=GraphicsAbi{indexed_cbvs: Vec::new(), constant_buffers:vec![ConstantBuffer{slot:1,size:16}],scalar_buffers:vec![ScalarBuffer{sgpr:8,slot:1}],..GraphicsAbi::default()};
    let node=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[
        node(0,4,Instruction::ScalarUnary{op:xenora_decoder::ScalarUnaryOp::MovB32,dst:9,src:xenora_decoder::ScalarSource::Immediate(0)}),
        node(4,4,Instruction::ScalarNop{cycles:0x8208}),
        node(8,4,Instruction::ScalarNop{cycles:0}),
        node(12,4,Instruction::WaitScalarLoad),
        node(16,8,Instruction::ScalarBufferLoad{dst:12,resource:8,offset:0,soffset:None,dwords:4}),
        node(24,4,Instruction::WaitScalarLoad),
        node(28,4,Instruction::MoveB32{dst:8,src:VectorSource::Scalar(12)}),
        node(32,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,8,8,8]}),
        node(40,4,Instruction::EndProgram),
    ];
    let ir=lift(Stage::Pixel,&nodes,44,&abi,false).unwrap();
    assert!(ir.values.iter().any(|(_,op)|matches!(op,Op::BufferLoad{slot:1,word:0})));
    let mut bad=nodes.clone();bad[3].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&bad,44,&abi,false).is_err());
    let mut bad=nodes.clone();bad[1].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&bad,44,&abi,false).is_err());
    assert!(lift(Stage::Pixel,&nodes,44,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_wait_lift(){
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::MoveB32{dst:8,src:VectorSource::Immediate(0x3f800000)}),
        node(4,Instruction::WaitLoad),
        node(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8;4]}),
        node(12,Instruction::NativeWaitCounts{vm:63,exp:0,lgkm:63}),node(16,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).is_ok());
}

#[cfg(test)]
#[test]
fn phoenix_v59_legacy_lift(){
    let raw=|w:&[u32]|w.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    let code=raw(&[0xbe820381,0xbe830382,0xd5070002,0x00000602,0xbf810000]);
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,&code).unwrap();
    let ir=lift(Stage::Pixel,&nodes,code.len(),&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::IntegerBinary(VectorBinary::MulLegacyF32,_,_))));
}

#[cfg(test)]
#[test]
fn phoenix_v59_rcp_graphics_ir() {
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x40000000)}),
        n(4,Instruction::NativeRcpF32{dst:3,src:VectorSource::Register(2)}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[3;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32Reciprocal(..))));
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("1.0f /"));
}

#[cfg(test)]
#[test]
fn phoenix_v59_masks_lift(){
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::MoveB32{dst:7,src:VectorSource::Immediate(0x40000000)}),
        node(4,Instruction::VectorCompare{op:xenora_decoder::VectorCompareOp::CmpLtF32,src0:VectorSource::Immediate(0),src1:7}),
        node(8,Instruction::NativeCndmaskImmediate{dst:8,src0:0x3f800000,src1:0}),node(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains(" < "));assert!(msl.contains(" != 0.0f"));
    let mut bad=nodes;bad[1].instruction=Instruction::VectorNop;
    assert!(lift(Stage::Pixel,&bad,16,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v60_indexed_cbv_lift(){
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536}],scalar_buffers:vec![ScalarBuffer{sgpr:0,slot:1}],indexed_cbvs:vec![0],..GraphicsAbi::default()};
    let n=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[n(0,4,Instruction::MoveB32{dst:6,src:VectorSource::Immediate(3)}),
        n(4,8,Instruction::BufferLoad{data:6,index:6,resource:0,width:xenora_decoder::BufferLoadWidth::Dwordx4}),
        n(12,4,Instruction::WaitLoad),n(16,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6,7,8,9]}),n(24,4,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,28,&abi,false).unwrap();
    let mut txt=String::new();let mut msl=String::new();emit_values(&ir,&mut txt,&mut msl);
    assert!(msl.contains("< 4096u"));assert!(msl.contains("* 4u + 3u"));
    assert_eq!(ir.values.iter().filter(|(_,x)|matches!(x,Op::IndexedCbvLoad{..})).count(),4);
    let mut bad=abi.clone();bad.indexed_cbvs.clear();assert!(lift(Stage::Pixel,&nodes,28,&bad,false).is_err());
    let mut bad=abi;bad.constant_buffers[0].size=16;assert!(lift(Stage::Pixel,&nodes,28,&bad,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v62_mixed_f32_lift(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:4,src:VectorSource::Immediate(0xc0000000)}),
        n(4,Instruction::NativeBinaryF32Vop3{op:xenora_decoder::VectorAluVop3Op::SubF32,dst:5,src0:VectorSource::Immediate(0x3f800000),src1:VectorSource::Register(4),abs:2,neg:0,omod:0,clamp:false}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[5;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32SourceModifier(_,true,false))));
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::IntegerBinary(VectorBinary::SubF32,_,_))));
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("0x7fffffffu"));
}


#[cfg(test)]
#[test]
fn phoenix_v65_scalar_ssa_and_dynamic_cbv(){
    use xenora_decoder::{ScalarAluOp,ScalarSource,ScalarUnaryOp};
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536},ConstantBuffer{slot:2,size:4}],scalar_buffers:vec![ScalarBuffer{sgpr:0,slot:1}],scalar_constants:vec![ScalarConstant{sgpr:12,slot:2,word:0}],..GraphicsAbi::default()};
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::ScalarAlu{op:ScalarAluOp::LshlB32,dst:14,src0:ScalarSource::Register(12),src1:ScalarSource::Immediate(4)}),
        n(4,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:15,src:ScalarSource::Register(14)}),
        n(8,Instruction::ScalarBufferLoad{dst:8,resource:0,offset:0,soffset:Some(15),dwords:4}),
        n(12,Instruction::WaitScalarLoad),n(16,Instruction::MoveB32{dst:6,src:VectorSource::Scalar(8)}),
        n(20,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6;4]}),n(24,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,28,&abi,false).unwrap();
    assert!(ir.values.iter().any(|(_,op)|matches!(op,Op::ScalarAlu(ScalarAluOp::LshlB32,..))));
    assert_eq!(ir.values.iter().filter(|(_,op)|matches!(op,Op::DynamicCbvWord{..})).count(),4);
    let mut txt=String::new();let mut msl=String::new();emit_values(&ir,&mut txt,&mut msl);
    assert!(msl.contains("<<"));assert!(msl.contains("65532ul"));
    let mut bad=nodes;bad[3].instruction=Instruction::VectorNop;
    assert!(lift(Stage::Pixel,&bad,28,&abi,false).is_err());
    let mut bad=nodes;bad[1].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:2,src:ScalarSource::Register(14)};
    assert!(lift(Stage::Pixel,&bad,28,&abi,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_root_pointer_lift(){
    use xenora_decoder::{ScalarAluOp,ScalarSource};
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536},ConstantBuffer{slot:2,size:4}],scalar_buffers:vec![ScalarBuffer{sgpr:16,slot:1}],scalar_constants:vec![ScalarConstant{sgpr:2,slot:2,word:0}],..GraphicsAbi::default()};
    let n=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[n(0,4,Instruction::ScalarAlu{op:ScalarAluOp::LshlB32,dst:14,src0:ScalarSource::Register(2),src1:ScalarSource::Immediate(4)}),
        n(4,8,Instruction::NativeScalarPointerLoadReg{dst:0,base:16,offset:8,soffset:14,dwords:4}),
        n(12,4,Instruction::WaitScalarLoad),n(16,4,Instruction::MoveB32{dst:6,src:VectorSource::Scalar(3)}),
        n(20,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6;4]}),n(28,4,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,32,&abi,false).unwrap();
    let words:Vec<u32>=ir.values.iter().filter_map(|(_,op)|match op{Op::DynamicCbvWord{slot:1,displacement,..}=>Some(*displacement),_=>None}).collect();
    assert_eq!(words,[8,12,16,20]);
    // Reading the result before s_waitcnt is rejected.
    let mut bad=nodes;bad[2].instruction=Instruction::VectorNop;assert!(lift(Stage::Pixel,&bad,32,&abi,false).is_err());
    // A static-extent (non-window) binding is not a dynamic root.
    let mut small=abi.clone();small.constant_buffers[0].size=256;assert!(lift(Stage::Pixel,&nodes,32,&small,false).is_err());
    // An unbound base pair is never treated as a root.
    let mut unbound=abi;unbound.scalar_buffers[0].sgpr=20;assert!(lift(Stage::Pixel,&nodes,32,&unbound,false).is_err());
}
