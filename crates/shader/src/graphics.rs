// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write;

use xenora_decoder::{
    CompareRelation, DecodedInstruction, ExportTarget, GraphicsSampleMode, ImageDimension,
    Instruction, InterpolationPhase, PackedSelect, ScalarSource, VectorF16TernaryVop3Op,
    VectorF16Vop3Op, VectorPackedOp, VectorSource, VectorUnaryOp,
};

use super::{
    Architecture, Binary, CompileError, CompiledShader, GraphicsTextureKind, Value, VectorBinary,
    VectorLowering, VectorUnary, decode_fixture, ternary_expression, unary_expression,
    vector_expression,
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
    Instance,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SampleKind {
    Lod(Option<Value>),
    Derivatives([Value; 4]),
    Gather(u8),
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
            Self::Float32x4
            | Self::Uint32x4
            | Self::Unorm8x4
            | Self::Uint8x4
            | Self::Snorm8x4
            | Self::Sint8x4 => 4,
        }
    }

    /// Size of the format in bytes.
    pub const fn byte_width(self) -> u32 {
        if self.is_packed_rgba8() {
            4
        } else {
            4 * self.components() as u32
        }
    }

    /// Packed RGBA8 formats occupy one dword, but initialize four VGPRs.
    pub const fn is_packed_rgba8(self) -> bool {
        matches!(
            self,
            Self::Unorm8x4 | Self::Uint8x4 | Self::Snorm8x4 | Self::Sint8x4
        )
    }

    /// Lower one packed component into the float-typed SSA representation
    /// used by this compiler. Integer components preserve their raw bits.
    /// `word` is an internal MSL expression for an aligned uint load.
    pub fn packed_rgba8_component_msl(self, word: &str, component: u8) -> Option<String> {
        if !self.is_packed_rgba8() || component >= 4 {
            return None;
        }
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
            // The synthetic ABI maps four texture/sampler register pairs:
            // resources s[0:7], s[12:19], s[24:31], s[36:43] and samplers
            // s[8:11], s[20:23], s[32:35], s[44:47] to slots 0-3.
            texture_bindings: [0u8, 12, 24, 36]
                .iter()
                .enumerate()
                .map(|(slot, resource)| TextureBinding {
                    resource: *resource,
                    sampler: resource + 8,
                    texture: slot as u8,
                    sampler_index: slot as u8,
                })
                .collect(),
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
        for register in usize::from(buffer.sgpr)..usize::from(buffer.sgpr) + 4 {
            if scalars[register] {
                return fail("scalar buffer descriptor overlaps an initialized scalar");
            }
            scalars[register] = true;
        }
    }

    for (i, &r) in abi.indexed_cbvs.iter().enumerate() {
        if r % 4 != 0 || r > 100 || abi.indexed_cbvs[..i].contains(&r) {
            return fail("V60 invalid indexed CBV register");
        }
        let Some(binding) = abi.scalar_buffers.iter().find(|b| b.sgpr == r) else {
            return fail("V60 indexed CBV has no scalar descriptor binding");
        };
        if !abi
            .constant_buffers
            .iter()
            .any(|b| b.slot == binding.slot && b.size == 65536)
        {
            return fail("V60 indexed CBV snapshot must be 64 KiB");
        }
    }
    for (index, binding) in abi.texture_bindings.iter().enumerate() {
        if binding.texture > 31 || binding.sampler_index > 31 {
            return fail("texture or sampler slot exceeds 31");
        }
        if abi.texture_bindings[..index]
            .iter()
            .any(|other| other.resource == binding.resource && other.sampler == binding.sampler)
        {
            return fail("texture binding pair is mapped more than once");
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    // PHOENIX_V65_SCALAR_SSA: integer data, retained as raw dword SSA values.
    ScalarAlu(xenora_decoder::ScalarAluOp, Value, Value),
    DynamicCbvWord {
        slot: u8,
        byte_offset: Value,
        displacement: u32,
    },
    IndexedCbvLoad {
        slot: u8,
        index: Value,
        component: u8,
    },
    VertexInput(Float4Input, u8),
    InstanceId,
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
    /// One dword loaded from a logical constant buffer. The runtime validates
    /// the aligned range against the bound view before execution.
    ConstantBufferLoad {
        slot: u8,
        byte_offset: u32,
    },
    Interpolate(u8, u8),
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
    // PHOENIX_V59_LANE_MASK: full EXEC, lane-local predicate only.
    F32Predicate(xenora_decoder::VectorCompareOp, Value, Value),
    LaneSelect(Value, Value, Value),
    F32SourceModifier(Value, bool, bool), // PHOENIX_V62_MIXED_F32
    F32Fma(Value, Value, Value, u8, u8),
    F32Triple(Value, Value, Value, u8, u8, u8), // PHOENIX_V51_MASK_RESOURCE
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
        kind: SampleKind,
        u: Value,
        v: Value,
        texture_index: u8,
        sampler_index: u8,
    },
    DiscardUnless(CompareRelation, Value, Value),
    SampleGraphics {
        mode: GraphicsSampleMode,
        dimension: ImageDimension,
        coordinates: [Value; 3],
        comparison: Option<Value>,
        lod: Option<Value>,
        component: u8,
        texture_index: u8,
        sampler_index: u8,
    },
    ResourceInfoGraphics {
        mip: Value,
        dimension: ImageDimension,
        texture_index: u8,
        component: u8,
    },
    ResourceInfo {
        mip: Value,
        texture_index: u8,
        component: u8,
    },
    // PHOENIX_V55_OPERANDS: implicit derivatives are evaluated by the fragment pipeline.
    Sample2dImplicit {
        u: Value,
        v: Value,
        texture_index: u8,
        sampler_index: u8,
    },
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
    null_export: Option<usize>,
    /// Highest required byte end of each logical constant buffer.
    constant_buffers: [Option<usize>; 4],
}

impl StageIr {
    fn push(&mut self, offset: Option<usize>, op: Op) -> Value {
        let value = Value(self.values.len());
        self.values.push((offset, op));
        value
    }

    // Every operand was checked by the lift and precedes its SSA user. Walk
    // backward from exports and interface operations without renumbering the
    // values, so the full diagnostic IR retains its original offsets and names.
    fn live_values(&self) -> Vec<bool> {
        let mut live = vec![false; self.values.len()];
        for export in self
            .position
            .iter()
            .chain(self.parameters.iter().flatten())
            .chain(self.colors.iter().flatten())
            .chain(self.depth.iter())
        {
            for value in export.values {
                live[value.0] = true;
            }
        }
        for (index, &(_, op)) in self.values.iter().enumerate().rev() {
            // Keep the existing input/interpolation and sampled-resource ABI.
            // A sample is retained even if none of its channels reaches an export.
            if matches!(
                op,
                Op::VertexInput(..)
                    | Op::InstanceId
                    | Op::VertexAttribute { .. }
                    | Op::Interpolate(..)
                    | Op::Sample2d { .. }
                    | Op::Sample2dImplicit { .. }
                    | Op::SampleGraphics { .. }
                    | Op::DiscardUnless(..)
                    | Op::ResourceInfoGraphics { .. }
                    | Op::ResourceInfo { .. }
            ) {
                live[index] = true;
            }
            if !live[index] {
                continue;
            }
            let mut mark = |value: Value| live[value.0] = true;
            match op {
                Op::VertexInput(..)
                | Op::InstanceId
                | Op::VertexAttribute { .. }
                | Op::Constant(..)
                | Op::ConstantBufferLoad { .. }
                | Op::UniformConstant { .. }
                | Op::BufferLoad { .. }
                | Op::Interpolate(..) => {}
                Op::Unary(_, source)
                | Op::SampleChannel { sample: source, .. }
                | Op::ExportHalf(source, _)
                | Op::F32Reciprocal(source)
                | Op::F32SourceModifier(source, _, _)
                | Op::DynamicCbvWord {
                    byte_offset: source,
                    ..
                }
                | Op::IndexedCbvLoad { index: source, .. } => mark(source),
                Op::Binary(_, first, second)
                | Op::IntegerBinary(_, first, second)
                | Op::ScalarAlu(_, first, second)
                | Op::F32Predicate(_, first, second)
                | Op::DiscardUnless(_, first, second)
                | Op::Sample2dImplicit {
                    u: first,
                    v: second,
                    ..
                } => {
                    mark(first);
                    mark(second);
                }
                Op::IntegerTernary(_, first, second, third)
                | Op::LaneSelect(first, second, third)
                | Op::F32Fma(first, second, third, _, _)
                | Op::F32Triple(first, second, third, _, _, _)
                | Op::F16Fma(first, second, third)
                | Op::F16Min3(first, second, third)
                | Op::F16Max3(first, second, third)
                | Op::F16Med3(first, second, third)
                | Op::PackedDot(_, first, second, third) => {
                    mark(first);
                    mark(second);
                    mark(third);
                }
                Op::PackedInteger {
                    first,
                    second,
                    third,
                    ..
                }
                | Op::PackedF16 {
                    first,
                    second,
                    third,
                    ..
                } => {
                    mark(first);
                    mark(second);
                    if let Some(third) = third {
                        mark(third);
                    }
                }
                Op::Sample2d { u, v, kind, .. } => {
                    mark(u);
                    mark(v);
                    match kind {
                        SampleKind::Lod(Some(lod)) => mark(lod),
                        SampleKind::Derivatives(derivatives) => {
                            for derivative in derivatives {
                                mark(derivative);
                            }
                        }
                        _ => {}
                    }
                }
                Op::SampleGraphics {
                    coordinates,
                    dimension,
                    comparison,
                    lod,
                    ..
                } => {
                    for coordinate in &coordinates[..usize::from(dimension.coordinate_count())] {
                        mark(*coordinate);
                    }
                    if let Some(comparison) = comparison {
                        mark(comparison);
                    }
                    if let Some(lod) = lod {
                        mark(lod);
                    }
                }
                Op::ResourceInfo { mip, .. } | Op::ResourceInfoGraphics { mip, .. } => mark(mip),
            }
        }
        live
    }
}

fn used_constant_buffers(stage: &StageIr) -> [bool; 4] {
    let mut used = [false; 4];
    for (_, op) in &stage.values {
        if let Op::ConstantBufferLoad { slot, .. } = op {
            used[usize::from(*slot)] = true;
        }
    }
    used
}

/// Compiles a linked synthetic gfx1030 pipeline with one through four
/// contiguous RGBA8 color attachments.
///
/// Vertex VGPRs 0–3 receive one clip-space position from buffer 0 and VGPRs 4–7
/// receive one float4 of attributes from buffer 1. VGPRs 8–11 receive one float4
/// of optional instance attributes from buffer 6, indexed by the absolute
/// instance ID, which VGPR 12 receives as a raw u32. Pixel VGPRs 0 and 1 remain
/// reserved for barycentric coordinates. Interpolation pairs for PARAM0–7
/// lower to Metal center-perspective interpolation.
///
/// Fragment sampling binds up to four paired texture and sampler slots. Image
/// resource queries receive the dimensions and mip count of the bound view.
/// FP32 multiplication and vertex addition use separate operations and
/// require the backend's safe and precise Metal math modes.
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
        if vertex_abi.vertex_buffers.iter().any(|v| v.slot == cb.slot)
            || vertex_abi
                .constant_buffers
                .iter()
                .any(|v| v.slot == cb.slot && v.size != cb.size)
        {
            return Err(CompileError::GraphicsAbi {
                reason: "stage buffer slot collision",
            });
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
    if color_mask & 1 == 0 && pixel.depth.is_none() && pixel.null_export.is_none() {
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
        .chain(pixel.null_export)
        .max()
        .expect("pixel export");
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
    if exported_parameters != interpolated_attributes {
        return Err(CompileError::GraphicsLink {
            reason: "vertex PARAM0-7 exports and pixel attr0-7 interpolation must cover the same slots",
        });
    }
    let interpolates = interpolated_attributes != 0;

    let fragment_bindings = sample_bindings(&pixel)?;
    let vertex_bindings = sample_bindings(&vertex)?;
    let graphics_texture_mask = fragment_bindings.texture_mask();
    let graphics_sampler_mask = fragment_bindings.sampler_mask();
    let graphics_uses_lod_bias = fragment_bindings.uses_lod_bias();
    let graphics_vertex_texture_mask = vertex_bindings.texture_mask();
    let graphics_vertex_sampler_mask = vertex_bindings.sampler_mask();
    let graphics_vertex_uses_lod_bias = vertex_bindings.uses_lod_bias();

    let mut graphics_uses_instance_attributes = false;
    let mut uses_instance_id = false;
    for (_, op) in &vertex.values {
        graphics_uses_instance_attributes |=
            matches!(op, Op::VertexInput(Float4Input::Instance, _));
        uses_instance_id |= matches!(op, Op::InstanceId);
    }
    let has_sampling = pixel
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Sample2d { .. } | Op::Sample2dImplicit { .. }));

    let mut disassembly = String::new();
    for (name, instructions) in [("vertex", vertex_decoded), ("pixel", pixel_decoded)] {
        let _ = writeln!(disassembly, "{name}:");
        for instruction in instructions {
            let _ = writeln!(disassembly, "{instruction}");
        }
    }

    let mut ir = String::from("vertex:\n");
    let mut msl = String::from("#include <metal_stdlib>\nusing namespace metal;\n\n");
    if graphics_sampler_mask != 0 || graphics_vertex_sampler_mask != 0 {
        msl.push_str("static inline bool xenora_graphics_finite(float value) {\n    return (as_type<uint>(value) & 0x7f800000u) != 0x7f800000u;\n}\n\n");
    }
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
    if [&vertex, &pixel].iter().any(|stage| {
        stage
            .values
            .iter()
            .any(|(_, op)| matches!(op, Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32, _, _)))
    }) {
        msl.push_str(super::PKRTZ_HELPERS);
        msl.push('\n');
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
            "vertex VertexOutput {VERTEX_ENTRY_POINT}(\n    uint vertex_id [[vertex_id]],\n    device const float4* positions [[buffer(0)]],\n    device const float4* colors [[buffer(1)]]"
        );
        if graphics_uses_instance_attributes || uses_instance_id {
            msl.push_str(",\n    uint instance_id [[instance_id]]");
        }
        if graphics_uses_instance_attributes {
            msl.push_str(",\n    device const float4* instances [[buffer(6)]]");
        }
        for (slot, used) in used_constant_buffers(&vertex).iter().enumerate() {
            if *used {
                let _ = write!(
                    msl,
                    ",\n    constant uint* xenora_cbv{slot} [[buffer({})]]",
                    slot + 2
                );
            }
        }
        let vertex_params = binding_parameters(&vertex_bindings, 7, 8);
        for param in vertex_params {
            let _ = write!(msl, ",\n    {param}");
        }
        msl.push_str(") {\n");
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
    let has_pixel_output = color_count != 0 || pixel.depth.is_some();
    msl.push_str("    return output;\n}\n\n");
    if has_pixel_output {
        msl.push_str("struct PixelOutput {\n");
    }
    for index in 0..color_count {
        let _ = writeln!(msl, "    float4 color{index} [[color({index})]];");
    }
    if pixel.depth.is_some() {
        msl.push_str("    float depth [[depth(any)]];\n");
    }
    if has_pixel_output {
        msl.push_str("};\n\n");
    }
    let mut params = Vec::new();
    if interpolates {
        params.push("VertexOutput input [[stage_in]]".to_string());
    }
    if synthetic {
        params.extend(binding_parameters(&fragment_bindings, 4, 5));
        for (slot, used) in used_constant_buffers(&pixel).iter().enumerate() {
            if *used {
                params.push(format!(
                    "constant uint* xenora_cbv{slot} [[buffer({slot})]]"
                ));
            }
        }
    } else {
        if has_sampling {
            params.extend(phoenix_v374_sample_parameters(&pixel_abi.texture_bindings));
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
    let output_type = if has_pixel_output {
        "PixelOutput"
    } else {
        "void"
    };
    let _ = writeln!(
        msl,
        "fragment {output_type} {PIXEL_ENTRY_POINT}({param_decl}) {{"
    );
    ir.push_str("pixel:\n");
    emit_values(&pixel, &mut ir, &mut msl);
    if has_pixel_output {
        msl.push_str("    PixelOutput output;\n");
    }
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
    if has_pixel_output {
        msl.push_str("    return output;\n");
    }
    msl.push_str("}\n");
    let graphics_vertex_constant_buffer_bytes = vertex.constant_buffers.map(|end| end.unwrap_or(0));
    let graphics_fragment_constant_buffer_bytes =
        pixel.constant_buffers.map(|end| end.unwrap_or(0));
    let graphics_constant_buffer_bytes = std::array::from_fn(|slot| {
        graphics_vertex_constant_buffer_bytes[slot]
            .max(graphics_fragment_constant_buffer_bytes[slot])
    });
    Ok(CompiledShader {
        disassembly,
        ir,
        msl,
        compute_output: None,
        graphics_constant_buffer_bytes,
        graphics_vertex_constant_buffer_bytes,
        graphics_fragment_constant_buffer_bytes,
        graphics_color_count: color_count,
        graphics_writes_depth: pixel.depth.is_some(),
        graphics_uses_texture: graphics_texture_mask != 0,
        graphics_texture_mask,
        graphics_sampler_mask,
        graphics_texture_kinds: fragment_bindings.texture_kinds,
        graphics_vertex_texture_kinds: vertex_bindings.texture_kinds,
        graphics_vertex_texture_mask,
        graphics_vertex_sampler_mask,
        graphics_comparison_sampler_mask: fragment_bindings.comparison_sampler_mask,
        graphics_vertex_comparison_sampler_mask: vertex_bindings.comparison_sampler_mask,
        graphics_implicit_comparison_texture_mask: fragment_bindings
            .implicit_comparison_texture_mask,
        graphics_vertex_uses_lod_bias,
        graphics_uses_instance_attributes,
        graphics_uses_lod_bias,
    })
}

#[derive(Default)]
struct SampleBindings {
    texture_kinds: [Option<GraphicsTextureKind>; 4],
    sample_sampler_mask: u8,
    gather_sampler_mask: u8,
    comparison_sampler_mask: u8,
    explicit_comparison_sampler_mask: u8,
    implicit_comparison_texture_mask: u8,
}
impl SampleBindings {
    fn texture_mask(&self) -> u8 {
        self.texture_kinds
            .iter()
            .enumerate()
            .fold(0, |mask, (slot, kind)| {
                mask | (u8::from(kind.is_some()) << slot)
            })
    }
    fn uses_lod_bias(&self) -> bool {
        (self.sample_sampler_mask | self.explicit_comparison_sampler_mask) != 0
    }
    fn sampler_mask(&self) -> u8 {
        self.sample_sampler_mask | self.gather_sampler_mask | self.comparison_sampler_mask
    }
}
fn graphics_texture_kind(dim: ImageDimension, comparison: bool) -> GraphicsTextureKind {
    use GraphicsTextureKind::*;
    match (dim, comparison) {
        (ImageDimension::D2, false) => Color2d,
        (ImageDimension::D2Array, false) => Color2dArray,
        (ImageDimension::Cube, false) => ColorCube,
        (ImageDimension::D2, true) => Depth2d,
        (ImageDimension::D2Array, true) => Depth2dArray,
        (ImageDimension::Cube, true) => DepthCube,
    }
}
fn sample_bindings(stage: &StageIr) -> Result<SampleBindings, CompileError> {
    let mut bindings = SampleBindings::default();
    for &(offset, op) in &stage.values {
        let (slot, kind) = match op {
            Op::Sample2d {
                texture_index,
                sampler_index,
                kind,
                ..
            } => {
                let mask = 1 << sampler_index;
                if matches!(kind, SampleKind::Gather(_)) {
                    bindings.gather_sampler_mask |= mask;
                } else {
                    bindings.sample_sampler_mask |= mask;
                }
                (texture_index, GraphicsTextureKind::Color2d)
            }
            Op::SampleGraphics {
                texture_index,
                sampler_index,
                dimension,
                mode,
                ..
            } => {
                let mask = 1 << sampler_index;
                if mode.comparison() {
                    bindings.comparison_sampler_mask |= mask;
                    if mode == GraphicsSampleMode::Compare {
                        bindings.implicit_comparison_texture_mask |= 1 << texture_index;
                    } else {
                        bindings.explicit_comparison_sampler_mask |= mask;
                    }
                } else if mode == GraphicsSampleMode::Gather {
                    bindings.gather_sampler_mask |= mask;
                } else {
                    bindings.sample_sampler_mask |= mask;
                }
                (
                    texture_index,
                    graphics_texture_kind(dimension, mode.comparison()),
                )
            }
            Op::ResourceInfo { texture_index, .. } => (texture_index, GraphicsTextureKind::Color2d),
            Op::ResourceInfoGraphics {
                texture_index,
                dimension,
                ..
            } => (texture_index, graphics_texture_kind(dimension, false)),
            _ => continue,
        };
        let binding = &mut bindings.texture_kinds[usize::from(slot)];
        if binding.is_some_and(|existing| existing != kind)
            || (bindings.comparison_sampler_mask
                & (bindings.sample_sampler_mask | bindings.gather_sampler_mask))
                != 0
        {
            return Err(CompileError::Verify {
                offset: offset.unwrap_or(0),
                reason: "incompatible texture dimension or comparison sampler uses on one binding",
            });
        }
        *binding = Some(kind);
    }
    Ok(bindings)
}
fn binding_parameters(bindings: &SampleBindings, bias_buffer: u8, fault_buffer: u8) -> Vec<String> {
    let mut params = Vec::new();
    use GraphicsTextureKind::*;
    for (slot, kind) in bindings.texture_kinds.iter().enumerate() {
        if let Some(kind) = kind {
            let texture = match kind {
                Color2d => "texture2d<float, access::sample>",
                Color2dArray => "texture2d_array<float, access::sample>",
                ColorCube => "texturecube<float, access::sample>",
                Depth2d => "depth2d<float>",
                Depth2dArray => "depth2d_array<float>",
                DepthCube => "depthcube<float>",
            };
            params.push(format!("{texture} tex{slot} [[texture({slot})]]"));
        }
        if (bindings.sample_sampler_mask | bindings.comparison_sampler_mask) & (1 << slot) != 0 {
            params.push(format!("sampler samp{slot} [[sampler({slot})]]"));
        }
        if bindings.gather_sampler_mask & (1 << slot) != 0 {
            params.push(format!(
                "sampler xenora_gather_sampler{slot} [[sampler({})]]",
                slot + 4
            ));
        }
    }
    if bindings.uses_lod_bias() {
        params.push(format!(
            "constant float* xenora_lod_bias [[buffer({bias_buffer})]]"
        ));
    }
    if bindings.sampler_mask() != 0 {
        params.push(format!(
            "device atomic_uint* xenora_sampling_fault [[buffer({fault_buffer})]]"
        ));
    }
    params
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

// s0-s7 and s8-s11 are reserved for the synthetic texture/sampler ABI.
const GRAPHICS_SGPRS: usize = 106;

fn scalar_index(register: u8) -> Result<usize, &'static str> {
    if (12..=105).contains(&register) {
        Ok(usize::from(register))
    } else {
        Err("graphics scalar registers s0-s11 and special registers are reserved")
    }
}

fn graphics_scalar_pair_indices(register: u8) -> Result<(usize, usize), &'static str> {
    if !register.is_multiple_of(2) {
        return Err("graphics wide scalar source must be an even SGPR pair");
    }
    Ok((scalar_index(register)?, scalar_index(register + 1)?))
}

fn read_graphics_scalar_pair(
    scalar_immediate: &[Option<u32>; 256],
    register: u8,
) -> Result<u64, &'static str> {
    let (low, high) = graphics_scalar_pair_indices(register)?;
    let scalar = |value: Option<u32>| match value {
        Some(bits) => Ok(bits),
        None => Err("graphics wide scalar source is uninitialized or not a compile-time constant"),
    };
    let low = scalar(scalar_immediate[low])?;
    let high = scalar(scalar_immediate[high])?;
    Ok(u64::from(low) | (u64::from(high) << 32))
}

// A branch may skip or revisit scalar instructions whose operand shapes are
// valid for this stage. Initialization is checked along the executed path.
// In particular, scalar instructions that touch EXEC and any vector operation
// are outside these regions, even if the corresponding edge is never taken.
fn verify_scalar_branch_region(instruction: Instruction) -> Result<(), &'static str> {
    let source = |source| match source {
        ScalarSource::Register(register) => scalar_index(register).map(|_| ()),
        ScalarSource::Immediate(_) => Ok(()),
    };
    let pair = |source| match source {
        ScalarSource::Register(register) => graphics_scalar_pair_indices(register).map(|_| ()),
        ScalarSource::Immediate(_) => Err("graphics wide scalar comparison requires SGPR pairs"),
    };
    match instruction {
        Instruction::ScalarUnary { op, dst, src } if !op.writes_exec() => {
            scalar_index(dst)?;
            source(src)?;
        }
        Instruction::ScalarAlu {
            dst, src0, src1, ..
        } => {
            scalar_index(dst)?;
            source(src0)?;
            source(src1)?;
        }
        Instruction::ScalarCompare { op, src0, src1 } => {
            if op.width() == 64 {
                pair(src0)?;
                pair(src1)?;
            } else {
                source(src0)?;
                source(src1)?;
            }
        }
        Instruction::ScalarBitTest { op, src0, src1 } => {
            if op.width() == 64 {
                graphics_scalar_pair_indices(src0)?;
            } else {
                scalar_index(src0)?;
            }
            scalar_index(src1)?;
        }
        Instruction::ScalarImmediateCompare { src, .. } => {
            scalar_index(src)?;
        }
        Instruction::ScalarImmediate { dst, .. } => {
            scalar_index(dst)?;
        }
        Instruction::Branch { .. } | Instruction::BranchSccZero { .. } => {}
        _ => return Err("graphics branch crosses an unsupported non-scalar instruction"),
    }
    Ok(())
}

fn graphics_branch_targets(
    decoded: &[DecodedInstruction],
) -> Result<Vec<Option<usize>>, CompileError> {
    let export_start = decoded
        .iter()
        .position(|value| {
            matches!(
                value.instruction,
                Instruction::Export { .. } | Instruction::ExportNull
            )
        })
        .unwrap_or(decoded.len());
    let mut targets = vec![None; decoded.len()];
    for (index, instruction) in decoded.iter().enumerate() {
        let Some(target) = instruction.branch_target() else {
            continue;
        };
        let error = |reason| CompileError::Verify {
            offset: instruction.offset,
            reason,
        };
        if !matches!(
            instruction.instruction,
            Instruction::Branch { .. } | Instruction::BranchSccZero { .. }
        ) {
            return Err(error("graphics EXEC and VCC branches are unsupported"));
        }
        let target_index = decoded
            .binary_search_by_key(&target, |value| value.offset)
            .map_err(|_| error("graphics branch target is not an instruction boundary"))?;
        if index >= export_start || target_index > export_start {
            return Err(error("graphics branch must stay before the export suffix"));
        }
        if matches!(
            decoded[target_index].instruction,
            Instruction::Interpolate {
                phase: InterpolationPhase::Second,
                ..
            }
        ) {
            return Err(error(
                "graphics branch targets the second interpolation phase",
            ));
        }
        // Forward edges skip [index+1, target), while backward edges revisit
        // [target, index). The forward target can be the first export or a
        // normally supported vector operation. Back edges are scalar-only.
        let crossed = if target_index > index {
            &decoded[index + 1..target_index]
        } else {
            &decoded[target_index..index]
        };
        for value in crossed {
            verify_scalar_branch_region(value.instruction).map_err(|reason| {
                CompileError::Verify {
                    offset: value.offset,
                    reason,
                }
            })?;
        }
        targets[index] = Some(target_index);
    }
    Ok(targets)
}

fn graphics_texture_slot(base: u8) -> Option<u8> {
    [0, 12, 24, 36]
        .iter()
        .position(|&candidate| candidate == base)
        .map(|slot| slot as u8)
}

fn graphics_sampler_slot(base: u8) -> Option<u8> {
    [8, 20, 32, 44]
        .iter()
        .position(|&candidate| candidate == base)
        .map(|slot| slot as u8)
}

// The synthetic graphics ABI binds four inline CBV descriptors in SGPR quads
// s[28:31], s[32:35], s[36:39] and s[40:43] to constant-buffer slots 0-3.
fn cbv_descriptor_slot(resource: u8) -> Option<u8> {
    match resource {
        28 => Some(0),
        32 => Some(1),
        36 => Some(2),
        40 => Some(3),
        _ => None,
    }
}

fn overlaps_cbv_descriptors(dst: u8, dwords: u8) -> bool {
    let first = u32::from(dst);
    let end = first + u32::from(dwords);
    (28..44).any(|descriptor| first <= descriptor && descriptor < end)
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
    // Unified scalar SSA state (Phoenix wave101 model): a symbolic
    // constant/uniform buffer location, a compile-time immediate, or a
    // materialized runtime SSA value per SGPR, with load-pending and
    // buffer-provenance tracking. Compile-time scalar arithmetic folds
    // immediates; runtime operands materialize lazily at the use site.
    let mut scalar_values: [Option<(u8, u32)>; 256] = [None; 256];
    let mut scalar_immediate: [Option<u32>; 256] = [None; 256];
    let mut scalar_computed: [Option<Value>; 256] = [None; 256];
    let mut scalar_from_buffer = [false; 256];
    let mut scalar_pending = [false; 256];
    let mut scc = None;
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
                    registers[register] = Some(
                        ir.push(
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
                        ),
                    );
                }
            }
        }
    }

    let branch_targets = graphics_branch_targets(decoded)?;
    let mut pc = 0;
    let mut fuel = 65_536usize;
    // ABI-initialized uniform constants enter the scalar SSA model as runtime
    // values; computed definitions replace them. Exactly one representation
    // may be live per SGPR.
    for constant in &abi.scalar_constants {
        scalar_values[usize::from(constant.sgpr)] = Some((constant.slot, constant.word));
        scalar_from_buffer[usize::from(constant.sgpr)] = false;
    }
    let mut saved_exec = [false; 53];
    let mut exec_expanded = false;
    let mut exporting = false;
    let mut sampled_since_wait = false;
    let mut phoenix_v63_m0 = false;
    let mut lane_vcc: Option<Value> = None;
    while pc < decoded.len() {
        let index = pc;
        let DecodedInstruction {
            instruction,
            offset,
            ..
        } = decoded[index];
        let instruction = match instruction {
            Instruction::NativeSampleArrayL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => Instruction::ImageSampleGraphics {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                dimension: ImageDimension::D2Array,
                mode: GraphicsSampleMode::L,
            },
            Instruction::NativeGather4Lz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => Instruction::ImageSampleGraphics {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                dimension: ImageDimension::D2Array,
                mode: GraphicsSampleMode::Gather,
            },
            other => other,
        };
        let error = |reason| CompileError::Verify { offset, reason };
        fuel = fuel.checked_sub(1).ok_or_else(|| {
            error("graphics compile-time loop does not terminate within the lifting budget")
        })?;
        pc += 1;
        // Optional instance inputs are materialized at first read so a vertex
        // program that overwrites those VGPRs preserves its existing SSA IDs.
        macro_rules! read {
            ($register:expr) => {{
                let register: u8 = $register;
                let slot = usize::from(register);
                if registers[slot].is_none() && stage == Stage::Vertex {
                    let input = match register {
                        8..=11 => Some(Op::VertexInput(Float4Input::Instance, register - 8)),
                        12 => Some(Op::InstanceId),
                        _ => None,
                    };
                    if let Some(input) = input {
                        registers[slot] = Some(ir.push(None, input));
                    }
                }
                registers[slot].ok_or_else(|| error("source VGPR is uninitialized or reserved"))
            }};
        }
        // Evaluate read operands before borrowing the IR for its new operation.
        macro_rules! push {
            ($offset:expr, $operation:expr $(,)?) => {{
                let operation = $operation;
                ir.push($offset, operation)
            }};
        }
        let read_scalar = |source: ScalarSource| -> Result<u32, CompileError> {
            match source {
                ScalarSource::Immediate(bits) => Ok(bits),
                ScalarSource::Register(register) => {
                    let slot = scalar_index(register).map_err(error)?;
                    if scalar_pending[slot] {
                        return Err(error(
                            "graphics scalar arithmetic reads a pending SMEM load",
                        ));
                    }
                    match scalar_immediate[slot] {
                        Some(bits) => Ok(bits),
                        None if scalar_values[slot].is_some()
                            || scalar_computed[slot].is_some() =>
                        {
                            Err(error(
                                "graphics scalar arithmetic on a runtime constant-buffer value is unsupported",
                            ))
                        }
                        None => Err(error("graphics scalar source is uninitialized")),
                    }
                }
            }
        };
        let read_scc =
            || scc.ok_or_else(|| error("graphics scalar operation reads uninitialized SCC"));
        let reject_pending_write = |slot: usize| {
            if scalar_pending[slot] {
                Err(error(
                    "scalar write overwrites an incomplete SMEM constant-buffer load",
                ))
            } else {
                Ok(())
            }
        };
        // Unified scalar operand resolution for vector sources: a pending SMEM
        // load is not readable, a live SSA definition wins, and a compile-time
        // constant folds into the IR.
        // Unified scalar operand resolution: a pending SMEM load is not
        // readable, a materialized SSA definition wins, a compile-time
        // immediate folds into the IR, and a symbolic buffer/uniform
        // location materializes its load lazily at the use site.
        macro_rules! scalar_operand {
            ($register:expr) => {{
                let slot = usize::from($register);
                if scalar_pending[slot] {
                    Err(error(if synthetic {
                        "graphics scalar source is uninitialized"
                    } else {
                        "scalar load result is read before s_waitcnt lgkmcnt(0)"
                    }))
                } else if let Some(value) = scalar_computed[slot] {
                    Ok(value)
                } else if let Some(bits) = scalar_immediate[slot] {
                    Ok(push!(Some(offset), Op::Constant(bits)))
                } else if let Some((cbv_slot, word)) = scalar_values[slot] {
                    if scalar_from_buffer[slot] {
                        Ok(push!(
                            Some(offset),
                            Op::BufferLoad {
                                slot: cbv_slot,
                                word
                            }
                        ))
                    } else {
                        Ok(push!(
                            Some(offset),
                            Op::UniformConstant {
                                slot: cbv_slot,
                                word
                            }
                        ))
                    }
                } else {
                    Err(error("graphics scalar source is uninitialized"))
                }
            }};
        }
        // Invalidate saved mask provenance on ordinary scalar writes.
        let write = match instruction {
            Instruction::ScalarUnary { dst, .. } | Instruction::ScalarAlu { dst, .. } => {
                Some((dst, 1))
            }
            Instruction::NativeMaskLogic { dst, .. } => Some((dst, 2)),
            Instruction::ScalarPointerLoad { dst, dwords, .. }
            | Instruction::ScalarBufferLoad { dst, dwords, .. }
            | Instruction::NativeScalarPointerLoadReg { dst, dwords, .. } => Some((dst, dwords)),
            _ => None,
        };
        if let Some((dst, n)) = write {
            for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(106) {
                saved_exec[r / 2] = false;
            }
        }
        if exec_expanded
            && matches!(
                instruction,
                Instruction::Export { .. }
                    | Instruction::NativeCompressedExport { .. }
                    | Instruction::EndProgram
            )
        {
            return Err(error("V51 WQM not restored before export or termination"));
        }
        match instruction {
            Instruction::Branch { .. } | Instruction::BranchSccZero { .. } if !exporting => {
                let taken = matches!(instruction, Instruction::Branch { .. }) || !read_scc()?;
                if taken {
                    pc = branch_targets[index].expect("verified graphics branch target");
                }
            }
            Instruction::ScalarUnary { op, dst, src }
                if !exporting
                    && !op.writes_exec()
                    && match src {
                        ScalarSource::Immediate(_) => true,
                        ScalarSource::Register(r) => scalar_immediate[usize::from(r)].is_some(),
                    } =>
            {
                let dst = scalar_index(dst).map_err(error)?;
                reject_pending_write(dst)?;
                // The guard excludes every operation with implicit EXEC semantics.
                let (value, _, flag) = op.evaluate(read_scalar(src)?, u32::MAX);
                scalar_immediate[dst] = Some(value);
                scalar_values[dst] = None;
                scalar_computed[dst] = None;
                scalar_from_buffer[dst] = false;
                if let Some(flag) = flag {
                    scc = Some(flag);
                }
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } if !exporting
                && [src0, src1].iter().all(|source| match source {
                    ScalarSource::Immediate(_) => true,
                    ScalarSource::Register(r) => scalar_immediate[usize::from(*r)].is_some(),
                }) =>
            {
                let dst = scalar_index(dst).map_err(error)?;
                reject_pending_write(dst)?;
                let (first, second) = (read_scalar(src0)?, read_scalar(src1)?);
                let scc_in = if op.reads_scc() { read_scc()? } else { false };
                let (value, flag) = op.evaluate(first, second, scc_in);
                scalar_immediate[dst] = Some(value);
                scalar_values[dst] = None;
                scalar_computed[dst] = None;
                scalar_from_buffer[dst] = false;
                if let Some(flag) = flag {
                    scc = Some(flag);
                }
            }
            Instruction::ScalarCompare { op, src0, src1 } if !exporting => {
                let result = if op.width() == 64 {
                    let (ScalarSource::Register(first), ScalarSource::Register(second)) =
                        (src0, src1)
                    else {
                        return Err(error("graphics wide scalar comparison requires SGPR pairs"));
                    };
                    let left =
                        read_graphics_scalar_pair(&scalar_immediate, first).map_err(error)?;
                    let right =
                        read_graphics_scalar_pair(&scalar_immediate, second).map_err(error)?;
                    op.test_bits(left, right)
                } else {
                    op.test(read_scalar(src0)?, read_scalar(src1)?)
                };
                scc = Some(result);
            }
            Instruction::ScalarBitTest { op, src0, src1 } if !exporting => {
                let value = if op.width() == 64 {
                    read_graphics_scalar_pair(&scalar_immediate, src0).map_err(error)?
                } else {
                    u64::from(read_scalar(ScalarSource::Register(src0))?)
                };
                let index = read_scalar(ScalarSource::Register(src1))?;
                scc = Some(op.test_bits(value, index));
            }
            Instruction::ScalarImmediateCompare { op, src, simm16 } if !exporting => {
                scc = Some(op.test(read_scalar(ScalarSource::Register(src))?, simm16));
            }
            Instruction::ScalarImmediate { op, dst, simm16 } if !exporting => {
                let slot = scalar_index(dst).map_err(error)?;
                reject_pending_write(slot)?;
                let scc_in = if op.reads_scc() { read_scc()? } else { false };
                let old = if op.reads_dst() {
                    read_scalar(ScalarSource::Register(dst))?
                } else {
                    0
                };
                let (value, flag) = op.evaluate(old, simm16, scc_in);
                if let Some(value) = value {
                    scalar_immediate[slot] = Some(value);
                    scalar_values[slot] = None;
                    scalar_computed[slot] = None;
                    scalar_from_buffer[slot] = false;
                }
                if let Some(flag) = flag {
                    scc = Some(flag);
                }
            }
            // AND(original EXEC, WQM(original EXEC)) == original EXEC.
            // Only a proven restore is legal in this per-fragment backend.
            // SCC is not observed by the accepted straight-line subset.
            Instruction::NativeMaskLogic {
                dst: 126,
                src0,
                src1,
                op: 0,
            } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V53 mask restoration requires pixel ABI"));
                }
                let saved = if src0 == 126 {
                    src1
                } else if src1 == 126 {
                    src0
                } else {
                    return Err(error("V53 AND does not restore EXEC"));
                };
                if saved > 104 || saved % 2 != 0 || !saved_exec[usize::from(saved) / 2] {
                    return Err(error("V53 EXEC AND lacks original mask provenance"));
                }
                exec_expanded = false;
            }
            Instruction::NativeMaskPair { dst, src, wqm } if !exporting => {
                if synthetic || stage != Stage::Pixel {
                    return Err(error("V51 mask proof requires explicit pixel ABI"));
                }
                if wqm {
                    if dst != 126 || src != 126 || exec_expanded {
                        return Err(error("V51 unsupported WQM mask source"));
                    }
                    exec_expanded = true;
                } else if dst == 126 {
                    if src > 104 || src % 2 != 0 || !saved_exec[usize::from(src) / 2] {
                        return Err(error("V51 EXEC restore without original-mask proof"));
                    }
                    exec_expanded = false;
                } else if src == 126 && !exec_expanded && dst <= 104 && dst % 2 == 0 {
                    let d = usize::from(dst);
                    if scalar_pending[d..d + 2].iter().any(|p| *p)
                        || abi
                            .scalar_buffers
                            .iter()
                            .any(|b| usize::from(b.sgpr) < d + 2 && d < usize::from(b.sgpr) + 4)
                        || abi.texture_bindings.iter().any(|b| {
                            [
                                (usize::from(b.resource), 8usize),
                                (usize::from(b.sampler), 4usize),
                            ]
                            .into_iter()
                            .any(|(r, n)| r < d + 2 && d < r + n)
                        })
                    {
                        return Err(error("V51 saved EXEC overlaps pending or typed resource"));
                    }
                    saved_exec[d / 2] = true;
                    for r in d..d + 2 {
                        scalar_values[r] = None;
                        scalar_immediate[r] = None;
                        scalar_from_buffer[r] = false;
                        scalar_computed[r] = None;
                    }
                } else {
                    return Err(error("V51 unsupported mask pair in raster lowering"));
                }
            }
            Instruction::VectorUnaryVop3 { op, dst, src }
                if !exporting && graphics_unary(op.base()) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                registers[usize::from(dst)] = Some(push!(
                    Some(offset),
                    Op::Unary(op.base().lowering(), read!(src)?)
                ));
            }
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } if !exporting
                && matches!(op.base().lowering(), VectorLowering::Binary(operation) if !operation.is_float()
                    && !operation.is_f16()
                    && !operation.is_pkrtz()
                    && !operation.is_pack_f16()) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let op = op.base();
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected an integer binary lowering");
                };
                let (left, right) = if op.swaps_sources() {
                    (read!(src1)?, read!(src0)?)
                } else {
                    (read!(src0)?, read!(src1)?)
                };
                registers[usize::from(dst)] = Some(push!(
                    Some(offset),
                    Op::IntegerBinary(operation, left, right)
                ));
            }
            Instruction::VectorBinaryVop3 {
                op,
                dst,
                src0,
                src1,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    return Err(error("VOP3 with a lane condition is unsupported"));
                };
                registers[usize::from(dst)] = Some(push!(
                    Some(offset),
                    Op::IntegerBinary(operation, read!(src0)?, read!(src1)?),
                ));
            }
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let (first, second, third) = (read!(src0)?, read!(src1)?, read!(src2)?);
                registers[usize::from(dst)] = Some(push!(
                    Some(offset),
                    Op::IntegerTernary(op.lowering(), first, second, third),
                ));
            }
            Instruction::VectorUnary { op, dst, src } if !exporting && graphics_unary(op) => {
                // PHOENIX_FIRST_LIGHT_V32: existing unary helpers also accept explicit scalar operands.
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let source = match src {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) => push!(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) => scalar_operand!(r)?,
                    VectorSource::Dpp(_) => {
                        return Err(error("graphics unary DPP requires wave execution"));
                    }
                };
                registers[usize::from(dst)] =
                    Some(push!(Some(offset), Op::Unary(op.lowering(), source)));
            }
            Instruction::VectorPackF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::PackB32F16),
                        read!(src0)?,
                        read!(src1)?,
                    ),
                );
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorLdexpF16Vop3 {
                op: _,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::Binary(
                        Binary::Vector(VectorBinary::LdexpF16),
                        read!(src0)?,
                        read!(src1)?,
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
            } if !exporting
                && matches!(
                    op,
                    VectorF16TernaryVop3Op::FmaF16
                        | VectorF16TernaryVop3Op::Min3F16
                        | VectorF16TernaryVop3Op::Max3F16
                        | VectorF16TernaryVop3Op::Med3F16
                ) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let node = match op {
                    VectorF16TernaryVop3Op::Min3F16 => Op::F16Min3,
                    VectorF16TernaryVop3Op::Max3F16 => Op::F16Max3,
                    VectorF16TernaryVop3Op::Med3F16 => Op::F16Med3,
                    _ => Op::F16Fma,
                };
                let value = push!(Some(offset), node(read!(src0)?, read!(src1)?, read!(src2)?));
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1: VectorSource::Register(src1),
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let first = read!(src0)?;
                let second = read!(src1)?;
                let value = if op == VectorF16Vop3Op::FmacF16 {
                    let accumulator = read!(dst)?;
                    push!(Some(offset), Op::F16Fma(first, second, accumulator))
                } else {
                    let VectorLowering::Binary(binary) = op.base().lowering() else {
                        return Err(error(
                            "VOP3 binary16 form with a lane condition is unsupported",
                        ));
                    };
                    push!(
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
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::PackedF16 {
                        op,
                        first: read!(src0)?,
                        second: read!(src1)?,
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
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::PackedF16 {
                        op: VectorPackedOp::FmaF16,
                        first: read!(src0)?,
                        second: read!(src1)?,
                        third: Some(read!(src2)?),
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
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read!(src0)?,
                        second: read!(src1)?,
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
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::PackedInteger {
                        op,
                        first: read!(src0)?,
                        second: read!(src1)?,
                        third: Some(read!(src2)?),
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
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = push!(
                    Some(offset),
                    Op::PackedDot(op, read!(src0)?, read!(src1)?, read!(src2)?),
                );
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_V63_INTERPOLATION: Metal owns rasterizer parameter
            // storage. This opt-in maps only the observed implicit system SGPR
            // setup to the existing paired-varying path, not arbitrary M0 uses.
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst: 124,
                src: xenora_decoder::ScalarSource::Register(12),
            } if !exporting => {
                if synthetic
                    || stage != Stage::Pixel
                    || phoenix_v63_m0
                    || !std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v| v == "1")
                {
                    return Err(error("V63 M0 requires explicit pixel interpolation ABI"));
                }
                if scalar_values[12].is_some()
                    || scalar_immediate[12].is_some()
                    || scalar_computed[12].is_some()
                    || scalar_pending[12]
                    || abi
                        .scalar_buffers
                        .iter()
                        .any(|b| u16::from(b.sgpr) <= 12 && 12 < u16::from(b.sgpr) + 4)
                    || abi.texture_bindings.iter().any(|b| {
                        (u16::from(b.resource) <= 12 && 12 < u16::from(b.resource) + 8)
                            || (u16::from(b.sampler) <= 12 && 12 < u16::from(b.sampler) + 4)
                    })
                {
                    return Err(error("V63 M0 source overlaps explicit user data"));
                }
                if !decoded[pc..].iter().any(|n| {
                    matches!(
                        n.instruction,
                        Instruction::Interpolate {
                            phase: InterpolationPhase::First,
                            coordinate: 0,
                            ..
                        }
                    )
                }) {
                    return Err(error("V63 M0 has no supported interpolation consumer"));
                }
                phoenix_v63_m0 = true;
            }
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst,
                src,
            } if !exporting => {
                if let Err(reason) = scalar_index(dst) {
                    return Err(error(reason));
                }
                let d = usize::from(dst);
                if scalar_pending[d] {
                    return Err(error("V47 invalid or pending scalar MOV destination"));
                }
                let (value, immediate, from_buffer, computed) = match src {
                    xenora_decoder::ScalarSource::Immediate(bits) => {
                        (None, Some(bits), false, None)
                    }
                    xenora_decoder::ScalarSource::Register(src) => {
                        if let Err(reason) = scalar_index(src) {
                            return Err(error(reason));
                        }
                        let r = usize::from(src);
                        if scalar_pending[r]
                            || (scalar_values[r].is_none()
                                && scalar_immediate[r].is_none()
                                && scalar_computed[r].is_none())
                        {
                            return Err(error(
                                "graphics scalar source is uninitialized or pending",
                            ));
                        }
                        (
                            scalar_values[r],
                            scalar_immediate[r],
                            scalar_from_buffer[r],
                            scalar_computed[r],
                        )
                    }
                    _ => return Err(error("V47 scalar MOV special register is unsupported")),
                };
                scalar_values[d] = value;
                scalar_immediate[d] = immediate;
                scalar_from_buffer[d] = from_buffer;
                scalar_computed[d] = computed;
            }
            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } if !exporting && super::phoenix_v65_scalar_op(op) => {
                let d = usize::from(dst);
                if d > 105 || scalar_pending[d] {
                    return Err(error("V65 invalid or pending scalar ALU destination"));
                }
                let mut operand =
                    |src: xenora_decoder::ScalarSource| -> Result<Value, CompileError> {
                        Ok(match src {
                            xenora_decoder::ScalarSource::Immediate(bits) => {
                                ir.push(Some(offset), Op::Constant(bits))
                            }
                            xenora_decoder::ScalarSource::Register(r) if r <= 105 => {
                                let r = usize::from(r);
                                if scalar_pending[r] {
                                    return Err(error("V65 scalar ALU reads pending SGPR"));
                                }
                                if let Some(v) = scalar_computed[r] {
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
                                    return Err(error("V65 scalar ALU reads unbound SGPR"));
                                }
                            }
                            _ => return Err(error("V65 unsupported scalar ALU source")),
                        })
                    };
                let a = operand(src0)?;
                let b = operand(src1)?;
                let value = ir.push(Some(offset), Op::ScalarAlu(op, a, b));
                scalar_values[d] = None;
                scalar_immediate[d] = None;
                scalar_from_buffer[d] = false;
                scalar_computed[d] = Some(value);
                // SCC consumers remain outside this straight-line raster subset.
            }
            Instruction::BufferLoad {
                data,
                index,
                resource,
                width: xenora_decoder::BufferLoadWidth::Dwordx4,
            } if !exporting => {
                if synthetic || !abi.indexed_cbvs.contains(&resource) {
                    return Err(error("V60 indexed load requires typed CBV contract"));
                }
                if data > 252 || stage == Stage::Pixel && data < 2 {
                    return Err(error("V60 invalid indexed load destination"));
                }
                let r = usize::from(resource);
                if r + 4 > 106
                    || scalar_values[r..r + 4].iter().any(Option::is_some)
                    || scalar_immediate[r..r + 4].iter().any(Option::is_some)
                    || scalar_computed[r..r + 4].iter().any(Option::is_some)
                    || scalar_pending[r..r + 4].iter().any(|p| *p)
                {
                    return Err(error("V60 CBV descriptor overwritten or pending"));
                }
                let b = abi
                    .scalar_buffers
                    .iter()
                    .find(|b| b.sgpr == resource)
                    .ok_or_else(|| error("V60 missing CBV descriptor"))?;
                if !abi
                    .constant_buffers
                    .iter()
                    .any(|c| c.slot == b.slot && c.size == 65536)
                {
                    return Err(error("V60 missing full bounded CBV snapshot"));
                }
                let address = read!(index)?;
                for component in 0..4u8 {
                    registers[usize::from(data + component)] = Some(ir.push(
                        Some(offset),
                        Op::IndexedCbvLoad {
                            slot: b.slot,
                            index: address,
                            component,
                        },
                    ));
                }
            }
            Instruction::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } if !exporting => {
                if synthetic {
                    // Synthetic ABI: SMEM constant-buffer loads lower eagerly to
                    // byte-addressed CBV ops. The offset must be compile-time
                    // known and the range stays inside the bounded 4096-byte ABI.
                    let slot = cbv_descriptor_slot(resource).ok_or_else(|| {
                        error("SMEM resource descriptor is outside the graphics CBV ABI s[28:43]")
                    })?;
                    if overlaps_cbv_descriptors(dst, dwords) {
                        return Err(error(
                            "SMEM constant-buffer load overwrites a graphics CBV descriptor",
                        ));
                    }
                    let extra = match soffset {
                        Some(register) => {
                            let index = scalar_index(register).map_err(error)?;
                            if scalar_pending[index] {
                                return Err(error(
                                    "SMEM constant-buffer offset reads a pending scalar load",
                                ));
                            }
                            scalar_immediate[index].ok_or_else(|| {
                                error("SMEM constant-buffer offset is not a compile-time constant")
                            })?
                        }
                        None => 0,
                    };
                    let byte_offset = u64::from(offset)
                        .checked_add(u64::from(extra))
                        .ok_or_else(|| error("SMEM constant-buffer offset overflows"))?;
                    if byte_offset > u64::from(u32::MAX) || byte_offset % 4 != 0 {
                        return Err(error(
                            "SMEM constant-buffer offset is not a nonnegative aligned dword offset",
                        ));
                    }
                    let byte_end = byte_offset
                        .checked_add(u64::from(dwords) * 4)
                        .ok_or_else(|| error("SMEM constant-buffer range overflows"))?;
                    if byte_end > 4096 {
                        return Err(error(
                            "SMEM constant-buffer range exceeds the bounded 4096-byte ABI",
                        ));
                    }
                    let required = usize::try_from(byte_end)
                        .map_err(|_| error("SMEM constant-buffer range exceeds host usize"))?;
                    let slot_index = usize::from(slot);
                    ir.constant_buffers[slot_index] = Some(
                        ir.constant_buffers[slot_index].map_or(required, |old| old.max(required)),
                    );
                    if u16::from(dst) + u16::from(dwords) > 256 {
                        return Err(error("scalar buffer load destination exceeds s255"));
                    }
                    let instruction_offset = decoded[index].offset;
                    for component in 0..dwords {
                        let register = usize::from(dst) + usize::from(component);
                        if scalar_pending[register] {
                            return Err(error(
                                "SMEM constant-buffer load overwrites an incomplete scalar load",
                            ));
                        }
                        let value = ir.push(
                            Some(instruction_offset),
                            Op::ConstantBufferLoad {
                                slot,
                                byte_offset: byte_offset as u32 + u32::from(component) * 4,
                            },
                        );
                        scalar_computed[register] = Some(value);
                        scalar_values[register] = None;
                        scalar_immediate[register] = None;
                        scalar_from_buffer[register] = false;
                        scalar_pending[register] = true;
                    }
                    continue;
                }
                let binding = abi
                    .scalar_buffers
                    .iter()
                    .find(|binding| binding.sgpr == resource)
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
                let descriptor_base = usize::from(resource);
                if descriptor_base + 4 > scalar_values.len()
                    || scalar_values[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_immediate[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_computed[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(Option::is_some)
                    || scalar_pending[descriptor_base..descriptor_base + 4]
                        .iter()
                        .any(|v| *v)
                {
                    return Err(error("V46 scalar buffer descriptor overwritten or pending"));
                }
                // Register-offset SMEM consumes a bounded draw-time CBV snapshot.
                // Do not interpret descriptor words as arbitrary guest pointers.
                if let Some(reg) = soffset {
                    if synthetic
                        || buffer.size != 65536
                        || offset % 4 != 0
                        || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                        || reg > 105
                        || u16::from(dst) + u16::from(dwords) > 106
                    {
                        return Err(error("V65 dynamic scalar CBV shape"));
                    }
                    let r = usize::from(reg);
                    if scalar_pending[r] {
                        return Err(error("V65 dynamic CBV offset pending"));
                    }
                    let address = if let Some(v) = scalar_computed[r] {
                        v
                    } else if let Some(bits) = scalar_immediate[r] {
                        ir.push(None, Op::Constant(bits))
                    } else if let Some((slot, word)) = scalar_values[r] {
                        if scalar_from_buffer[r] {
                            ir.push(None, Op::BufferLoad { slot, word })
                        } else {
                            ir.push(None, Op::UniformConstant { slot, word })
                        }
                    } else {
                        return Err(error("V65 dynamic CBV offset unbound"));
                    };
                    let first = usize::from(dst);
                    let end = first + usize::from(dwords);
                    if scalar_pending[first..end].iter().any(|p| *p) {
                        return Err(error("V65 overlapping pending dynamic CBV"));
                    }
                    for (i, d) in (first..end).enumerate() {
                        let displacement = offset
                            .checked_add(i as u32 * 4)
                            .ok_or_else(|| error("V65 CBV displacement overflow"))?;
                        scalar_computed[d] = Some(ir.push(
                            None,
                            Op::DynamicCbvWord {
                                slot: buffer.slot,
                                byte_offset: address,
                                displacement,
                            },
                        ));
                        scalar_values[d] = None;
                        scalar_immediate[d] = None;
                        scalar_from_buffer[d] = false;
                        scalar_pending[d] = true;
                    }
                    continue;
                }
                if offset % 4 != 0 || !matches!(dwords, 1 | 2 | 4 | 8 | 16) {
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
                    if scalar_pending[register] {
                        return Err(error("V47 overlapping pending scalar load"));
                    }
                    scalar_immediate[register] = None;
                    scalar_computed[register] = None;
                    scalar_values[register] = Some((buffer.slot, word));
                    scalar_from_buffer[register] = true;
                    scalar_pending[register] = true;
                }
            }
            Instruction::WaitScalarLoad | Instruction::NativeWaitCounts { lgkm: 0, .. }
                if !exporting =>
            {
                for pending in &mut scalar_pending {
                    *pending = false;
                }
            }
            Instruction::MoveB32 { dst, src } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let value = match src {
                    VectorSource::Register(register) => read!(register)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite() => {
                        push!(Some(offset), Op::Constant(bits))
                    }
                    VectorSource::Immediate(_) => {
                        return Err(error("graphics move requires finite FP32 bits"));
                    }
                    VectorSource::Scalar(register) => scalar_operand!(register)?,
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP-modified source is unsupported in MSL"));
                    }
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if !exporting
                && matches!(src0, VectorSource::Register(_) | VectorSource::Scalar(_))
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_float()) =>
            {
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                // Explicit graphics SSA has the same per-lane FP32 arithmetic
                // in both stages. The synthetic ABI keeps float arithmetic in
                // the vertex stage, with the historical multiplication
                // exception in the fragment stage.
                if synthetic && stage == Stage::Pixel && operation != VectorBinary::MulF32 {
                    return Err(error(
                        "graphics binary32 arithmetic other than multiplication is supported in the vertex stage only",
                    ));
                }
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                if op.writes_vcc() {
                    return Err(error("V49 arithmetic writes wave state"));
                }
                // PHOENIX_FIRST_LIGHT_V13: checked floating register/constant sources.
                let first = match src0 {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) if f32::from_bits(bits).is_finite() => {
                        push!(Some(offset), Op::Constant(bits))
                    }
                    VectorSource::Immediate(_) => {
                        return Err(error("nonfinite graphics inline FP32"));
                    }
                    VectorSource::Scalar(r) => scalar_operand!(r)?,
                    VectorSource::Dpp(_) => {
                        return Err(error("DPP requires native wave execution"));
                    }
                };
                let second = read!(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (second, first)
                } else {
                    (first, second)
                };
                let value = if matches!(
                    operation,
                    VectorBinary::MinF32 | VectorBinary::MaxF32 | VectorBinary::MulLegacyF32
                ) {
                    push!(Some(offset), Op::IntegerBinary(operation, left, right))
                } else {
                    push!(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right)
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0: VectorSource::Register(src0),
                src1,
            } if !exporting
                && matches!(op.lowering(), VectorLowering::Binary(operation) if operation.is_f16()) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let (left, right) = if op.swaps_sources() {
                    (read!(src1)?, read!(src0)?)
                } else {
                    (read!(src0)?, read!(src1)?)
                };
                let value = if operation.is_accumulator() {
                    let accumulator = read!(dst)?;
                    push!(Some(offset), Op::F16Fma(left, right, accumulator))
                } else {
                    push!(
                        Some(offset),
                        Op::Binary(Binary::Vector(operation), left, right),
                    )
                };
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if !exporting
                && matches!(
                    op.lowering(),
                    VectorLowering::Binary(VectorBinary::CvtPkrtzF16F32)
                ) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let first = match src0 {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V47 pack reads pending SGPR"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V47 pack reads unbound SGPR"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    VectorSource::Dpp(_) => return Err(error("V47 pack requires wave execution")),
                };
                let second = read!(src1)?;
                let (l, r) = if op.swaps_sources() {
                    (second, first)
                } else {
                    (first, second)
                };
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32, l, r),
                ));
            }
            // PHOENIX_FIRST_LIGHT_V11: integer source classes retain their ABI.
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } if !exporting
                && matches!(
                    src0,
                    VectorSource::Register(_)
                        | VectorSource::Scalar(_)
                        | VectorSource::Immediate(_)
                )
                && matches!(op.lowering(), VectorLowering::Binary(operation) if !operation.is_float()
                    && !operation.is_f16()
                    && !operation.is_pkrtz()
                    && !operation.is_pack_f16()) =>
            {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("pixel VGPRs 0 and 1 are reserved for interpolation"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    unreachable!("the guard selected a binary lowering");
                };
                let first = match src0 {
                    VectorSource::Register(register) => read!(register)?,
                    VectorSource::Immediate(bits) => push!(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(register) => scalar_operand!(register)?,
                    VectorSource::Dpp(_) => {
                        return Err(error("graphics DPP source requires wave execution"));
                    }
                };
                let second = read!(src1)?;
                let (left, right) = if op.swaps_sources() {
                    (second, first)
                } else {
                    (first, second)
                };
                let value = push!(Some(offset), Op::IntegerBinary(operation, left, right));
                registers[usize::from(dst)] = Some(value);
            }
            Instruction::WaitLoad if !exporting && sampled_since_wait => {
                // MSL samples synchronously. Accept the explicit RDNA vector
                // memory wait after a sample without adding an IR operation.
                sampled_since_wait = false;
            }
            // PHOENIX_FIRST_LIGHT_V12: integer VOP3 with explicit SGPR sources.
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst,
                src0,
                src1,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let VectorLowering::Binary(operation) = op.lowering() else {
                    return Err(error("unsupported mixed integer operation"));
                };
                if operation.is_float() || operation.is_f16() {
                    return Err(error("not an integer VOP3"));
                }
                let mut operands = Vec::with_capacity(2);
                for source in [src0, src1] {
                    let value = match source {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("scalar load read before wait"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("unbound scalar source"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP requires native wave execution"));
                        }
                    };
                    operands.push(value);
                }
                let value = ir.push(
                    Some(offset),
                    Op::IntegerBinary(operation, operands[0], operands[1]),
                );
                registers[usize::from(dst)] = Some(value);
            }
            // PHOENIX_FIRST_LIGHT_V31: integer VOP3 in both graphics stages.
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let (a, b, c) = (read!(src0)?, read!(src1)?, read!(src2)?);
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::IntegerTernary(op.lowering(), a, b, c)));
            }
            Instruction::VectorIntegerMixedVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let mut operands = Vec::with_capacity(3);
                for source in [src0, src1, src2] {
                    let value = match source {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("scalar load read before wait"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("unbound scalar source"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        VectorSource::Dpp(_) => {
                            return Err(error("DPP requires native wave execution"));
                        }
                    };
                    operands.push(value);
                }
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::IntegerTernary(op.lowering(), operands[0], operands[1], operands[2]),
                ));
            }
            // PHOENIX_V59_LEGACY: route the existing typed DX9 multiply
            // through the established legacy semantics, not ordinary fmul.
            Instruction::VectorFloatAluVop3 {
                dst,
                src0,
                src1,
                abs,
                neg,
                ..
            } if !exporting && abs < 4 && neg < 4 => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let mut operands = Vec::with_capacity(2);
                for src in [src0, src1] {
                    let v = match src {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("legacy multiply reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("legacy multiply reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("legacy multiply unsupported source")),
                    };
                    operands.push(v);
                }
                let a = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[0], abs & 1 != 0, neg & 1 != 0),
                );
                let b = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[1], abs & 2 != 0, neg & 2 != 0),
                );
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::IntegerBinary(VectorBinary::MulLegacyF32, a, b),
                ));
            }
            Instruction::NativeRcpF32 { dst, src } if !exporting => {
                if synthetic || stage == Stage::Pixel && dst < 2 {
                    return Err(error(
                        "V54 reciprocal requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V54 reciprocal reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V54 reciprocal reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V54 reciprocal unsupported source")),
                };
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::F32Reciprocal(a)));
            }
            Instruction::VectorCompare { op, src0, src1 }
                if !exporting
                    && matches!(
                        op,
                        xenora_decoder::VectorCompareOp::CmpLtF32
                            | xenora_decoder::VectorCompareOp::CmpGtF32
                            | xenora_decoder::VectorCompareOp::CmpLgF32
                    ) =>
            {
                let a = match src0 {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("compare reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("compare reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("unsupported compare source")),
                };
                let b = read!(src1)?;
                lane_vcc = Some(ir.push(Some(offset), Op::F32Predicate(op, a, b)));
            }
            Instruction::NativeCndmaskImmediate { dst, src0, src1 } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("reserved pixel VGPR"));
                }
                let p = lane_vcc.ok_or_else(|| error("conditional mask reads unbound VCC"))?;
                let a = ir.push(Some(offset), Op::Constant(src0));
                let b = ir.push(Some(offset), Op::Constant(src1));
                registers[usize::from(dst)] = Some(ir.push(Some(offset), Op::LaneSelect(p, a, b)));
            }

            // PHOENIX_V62_MIXED_F32: lane-local arithmetic, ordinary sources only.
            Instruction::NativeBinaryF32Vop3 {
                op,
                dst,
                src0,
                src1,
                abs,
                neg,
            } if !exporting => {
                if stage == Stage::Pixel && dst < 2 {
                    return Err(error("V62 reserved pixel VGPR"));
                }
                if abs >= 4 || neg >= 4 {
                    return Err(error("V62 invalid modifiers"));
                }
                let base = op.base();
                let VectorLowering::Binary(operation) = base.lowering() else {
                    return Err(error("V62 not binary"));
                };
                if !matches!(
                    operation,
                    VectorBinary::AddF32
                        | VectorBinary::SubF32
                        | VectorBinary::MulF32
                        | VectorBinary::MinF32
                        | VectorBinary::MaxF32
                ) {
                    return Err(error("V62 not supported FP32"));
                }
                let mut operands = Vec::with_capacity(2);
                for src in [src0, src1] {
                    let v = match src {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V62 reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V62 reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V62 unsupported source")),
                    };
                    operands.push(v);
                }
                // ABS then NEG affect raw binary32 bits, including signed zero.
                let a = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[0], abs & 1 != 0, neg & 1 != 0),
                );
                let b = ir.push(
                    Some(offset),
                    Op::F32SourceModifier(operands[1], abs & 2 != 0, neg & 2 != 0),
                );
                let (a, b) = if base.swaps_sources() { (b, a) } else { (a, b) };
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::IntegerBinary(operation, a, b)));
            }
            Instruction::NativeFmaF32 {
                dst,
                sources,
                abs,
                neg,
            } if !exporting => {
                if synthetic || stage == Stage::Pixel && dst < 2 {
                    return Err(error(
                        "V50 FMA requires explicit ABI and nonreserved destination",
                    ));
                }
                let mut operands = Vec::with_capacity(3);
                for source in sources {
                    let value = match source {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V50 FMA reads pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V50 FMA reads unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V50 FMA unsupported source")),
                    };
                    operands.push(value);
                }
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::F32Fma(operands[0], operands[1], operands[2], abs, neg),
                ));
            }
            Instruction::NativeFmacF32 { dst, src0, src1 } if !exporting => {
                if synthetic || stage == Stage::Pixel && dst < 2 {
                    return Err(error(
                        "V50 FMAC requires explicit ABI and nonreserved destination",
                    ));
                }
                let a = match src0 {
                    VectorSource::Register(r) => read!(r)?,
                    VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                    VectorSource::Scalar(r) if r <= 105 => {
                        let r = usize::from(r);
                        if scalar_pending[r] {
                            return Err(error("V50 FMAC reads pending scalar"));
                        }
                        if let Some(value) = scalar_computed[r] {
                            value
                        } else if let Some(bits) = scalar_immediate[r] {
                            ir.push(Some(offset), Op::Constant(bits))
                        } else {
                            let Some((slot, word)) = scalar_values[r] else {
                                return Err(error("V50 FMAC reads unbound scalar"));
                            };
                            if scalar_from_buffer[r] {
                                ir.push(Some(offset), Op::BufferLoad { slot, word })
                            } else {
                                ir.push(Some(offset), Op::UniformConstant { slot, word })
                            }
                        }
                    }
                    _ => return Err(error("V50 FMAC unsupported source")),
                };
                let b = read!(src1)?;
                let c = read!(dst)?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::F32Fma(a, b, c, 0, 0)));
            }
            Instruction::NativeFloatTriple { dst, sources, mode } if !exporting => {
                if synthetic || stage == Stage::Pixel && dst < 2 || mode > 2 {
                    return Err(error("V51 triple ABI"));
                }
                let a = read!(sources[0])?;
                let b = read!(sources[1])?;
                let c = read!(sources[2])?;
                registers[usize::from(dst)] =
                    Some(ir.push(Some(offset), Op::F32Triple(a, b, c, mode, 0, 0)));
            }
            Instruction::NativeFloatTripleMixed {
                dst,
                sources,
                mode,
                abs,
                neg,
            } if !exporting => {
                if synthetic || stage == Stage::Pixel && dst < 2 || mode > 2 {
                    return Err(error("V51 triple ABI"));
                }
                let mut values = Vec::with_capacity(3);
                for source in sources {
                    let value = match source {
                        VectorSource::Register(r) => read!(r)?,
                        VectorSource::Immediate(bits) => ir.push(Some(offset), Op::Constant(bits)),
                        VectorSource::Scalar(r) if r <= 105 => {
                            let r = usize::from(r);
                            if scalar_pending[r] {
                                return Err(error("V51 triple pending scalar"));
                            }
                            if let Some(value) = scalar_computed[r] {
                                value
                            } else if let Some(bits) = scalar_immediate[r] {
                                ir.push(Some(offset), Op::Constant(bits))
                            } else {
                                let Some((slot, word)) = scalar_values[r] else {
                                    return Err(error("V51 triple unbound scalar"));
                                };
                                if scalar_from_buffer[r] {
                                    ir.push(Some(offset), Op::BufferLoad { slot, word })
                                } else {
                                    ir.push(Some(offset), Op::UniformConstant { slot, word })
                                }
                            }
                        }
                        _ => return Err(error("V51 triple source")),
                    };
                    values.push(value);
                }
                registers[usize::from(dst)] = Some(ir.push(
                    Some(offset),
                    Op::F32Triple(values[0], values[1], values[2], mode, abs, neg),
                ));
            }
            Instruction::InterpolateMove { .. } => {
                return Err(error("primitive parameter coefficients are not yet bound"));
            }
            // V27: explicit raw pointer binding. The host resolves its live
            // root and supplies the shader-derived byte extent before draw.
            // Do not treat a pointer overwritten by a scalar load as the root.
            Instruction::ScalarPointerLoad {
                dst,
                base,
                offset: byte_offset,
                dwords,
            } if !exporting => {
                if synthetic {
                    let slot = cbv_descriptor_slot(base).ok_or_else(|| {
                        error("SMEM resource descriptor is outside the graphics CBV ABI s[28:43]")
                    })?;
                    if overlaps_cbv_descriptors(dst, dwords) {
                        return Err(error(
                            "SMEM constant-buffer load overwrites a graphics CBV descriptor",
                        ));
                    }
                    let byte_end = u64::from(byte_offset)
                        .checked_add(u64::from(dwords) * 4)
                        .ok_or_else(|| error("SMEM constant-buffer range overflows"))?;
                    if byte_offset % 4 != 0 {
                        return Err(error(
                            "SMEM constant-buffer offset is not a nonnegative aligned dword offset",
                        ));
                    }
                    if byte_end > 4096 {
                        return Err(error(
                            "SMEM constant-buffer range exceeds the bounded 4096-byte ABI",
                        ));
                    }
                    let required = usize::try_from(byte_end)
                        .map_err(|_| error("SMEM constant-buffer range exceeds host usize"))?;
                    let slot_index = usize::from(slot);
                    ir.constant_buffers[slot_index] = Some(
                        ir.constant_buffers[slot_index].map_or(required, |old| old.max(required)),
                    );
                    if u16::from(dst) + u16::from(dwords) > 256 {
                        return Err(error("scalar buffer load destination exceeds s255"));
                    }
                    let instruction_offset = decoded[index].offset;
                    for component in 0..dwords {
                        let register = usize::from(dst) + usize::from(component);
                        if scalar_pending[register] {
                            return Err(error(
                                "SMEM constant-buffer load overwrites an incomplete scalar load",
                            ));
                        }
                        let value = ir.push(
                            Some(instruction_offset),
                            Op::ConstantBufferLoad {
                                slot,
                                byte_offset: byte_offset + u32::from(component) * 4,
                            },
                        );
                        scalar_computed[register] = Some(value);
                        scalar_values[register] = None;
                        scalar_immediate[register] = None;
                        scalar_from_buffer[register] = false;
                        scalar_pending[register] = true;
                    }
                    continue;
                }
                let b = usize::from(base);
                let d = usize::from(dst);
                let n = usize::from(dwords);
                if b % 2 != 0
                    || b + 2 > 106
                    || d + n > 106
                    || byte_offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                {
                    return Err(error("invalid V27 raw scalar pointer load"));
                }
                if scalar_values[b..b + 2].iter().any(Option::is_some)
                    || scalar_immediate[b..b + 2].iter().any(Option::is_some)
                    || scalar_computed[b..b + 2].iter().any(Option::is_some)
                    || scalar_pending[b..b + 2].iter().any(|v| *v)
                {
                    return Err(error("raw pointer has been overwritten"));
                }
                let binding = abi
                    .scalar_buffers
                    .iter()
                    .find(|binding| binding.sgpr == base)
                    .ok_or_else(|| error("raw pointer has no explicit ABI binding"))?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "raw pointer buffer missing",
                    })?;
                let end = byte_offset
                    .checked_add(u32::from(dwords) * 4)
                    .ok_or_else(|| error("raw pointer load overflows"))?;
                if end > buffer.size {
                    return Err(error("raw pointer load outside declared buffer"));
                }
                for i in 0..n {
                    if scalar_pending[d + i] {
                        return Err(error("overlapping pending scalar load"));
                    }
                }
                for i in 0..n {
                    scalar_immediate[d + i] = None;
                    scalar_computed[d + i] = None;
                    scalar_values[d + i] = Some((binding.slot, byte_offset / 4 + i as u32));
                    scalar_from_buffer[d + i] = true;
                    scalar_pending[d + i] = true;
                }
            }
            Instruction::ScalarPointerLoad { .. } => {
                return Err(error("raw pointer load after export"));
            }
            // PHOENIX_V66_DYNAMIC_SMEM: register-offset load through an entry
            // root pointer. The host binds the live root as a 64 KiB window
            // holding only the guest resource's real bytes; each destination
            // SGPR becomes `window[base + soffset + offset + 4i]`, evaluated
            // with the runtime value of `soffset`. No pointer chasing.
            Instruction::NativeScalarPointerLoadReg {
                dst,
                base,
                offset: byte_offset,
                soffset,
                dwords,
            } if !exporting => {
                let b = usize::from(base);
                let d = usize::from(dst);
                let n = usize::from(dwords);
                if synthetic
                    || b % 2 != 0
                    || b + 2 > 106
                    || d + n > 106
                    || soffset > 105
                    || byte_offset % 4 != 0
                    || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                {
                    return Err(error("invalid V66 dynamic scalar pointer load"));
                }
                if scalar_values[b..b + 2].iter().any(Option::is_some)
                    || scalar_immediate[b..b + 2].iter().any(Option::is_some)
                    || scalar_computed[b..b + 2].iter().any(Option::is_some)
                    || scalar_pending[b..b + 2].iter().any(|v| *v)
                {
                    return Err(error("V66 dynamic pointer has been overwritten"));
                }
                let binding = abi
                    .scalar_buffers
                    .iter()
                    .find(|binding| binding.sgpr == base)
                    .ok_or_else(|| error("V66 dynamic pointer has no explicit ABI binding"))?;
                let buffer = abi
                    .constant_buffers
                    .iter()
                    .find(|buffer| buffer.slot == binding.slot)
                    .ok_or(CompileError::GraphicsAbi {
                        reason: "V66 dynamic pointer buffer missing",
                    })?;
                if buffer.size != 65536 {
                    return Err(error("V66 dynamic pointer requires a 64 KiB root window"));
                }
                let r = usize::from(soffset);
                if scalar_pending[r] {
                    return Err(error("V66 dynamic pointer offset pending"));
                }
                let address = if let Some(v) = scalar_computed[r] {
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
                    return Err(error("V66 dynamic pointer offset unbound"));
                };
                if scalar_pending[d..d + n].iter().any(|p| *p) {
                    return Err(error("overlapping pending scalar load"));
                }
                for i in 0..n {
                    let displacement = byte_offset
                        .checked_add(i as u32 * 4)
                        .ok_or_else(|| error("V66 displacement overflow"))?;
                    scalar_computed[d + i] = Some(ir.push(
                        Some(offset),
                        Op::DynamicCbvWord {
                            slot: binding.slot,
                            byte_offset: address,
                            displacement,
                        },
                    ));
                    scalar_values[d + i] = None;
                    scalar_immediate[d + i] = None;
                    scalar_from_buffer[d + i] = false;
                    scalar_pending[d + i] = true;
                }
            }
            Instruction::NativeScalarPointerLoadReg { .. } => {
                return Err(error("dynamic pointer load after export"));
            }
            Instruction::Interpolate {
                phase: InterpolationPhase::First,
                dst,
                coordinate: 0,
                attribute: attribute @ 0..=7,
                component,
            } if stage == Stage::Pixel && dst >= 2 && !exporting => {
                // Accept only an adjacent, matching pair. The intermediate
                // interpolation result is never observable independently.
                let expected = Instruction::Interpolate {
                    phase: InterpolationPhase::Second,
                    dst,
                    coordinate: 1,
                    attribute,
                    component,
                };
                let second = decoded
                    .get(pc)
                    .ok_or_else(|| error("missing matching second interpolation phase"))?;
                pc += 1;
                if second.instruction != expected {
                    return Err(CompileError::Verify {
                        offset: second.offset,
                        reason: "expected matching second interpolation phase",
                    });
                }
                registers[usize::from(dst)] =
                    Some(push!(Some(offset), Op::Interpolate(attribute, component)));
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
            }
            | Instruction::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Instruction::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } if !exporting
                && (stage == Stage::Vertex
                    && matches!(
                        instruction,
                        Instruction::ImageSampleLz { .. } | Instruction::ImageSampleL { .. }
                    )
                    || stage == Stage::Pixel && dst >= 2) =>
            {
                // The ABI maps the resource and sampler register pair to the
                // Metal texture and sampler slots. The synthetic ABI keeps the
                // historical four-slot register mapping.
                let binding = if synthetic {
                    // The synthetic ABI resolves slots independently so a
                    // mismatched pair reports the precise diagnostic.
                    let texture_index = graphics_texture_slot(resource).ok_or_else(|| {
                        error(
                            "sampling outside synthetic four-slot resource or sampler binding ABI",
                        )
                    })?;
                    let sampler_index = graphics_sampler_slot(sampler).ok_or_else(|| {
                        error(
                            "sampling outside synthetic four-slot resource or sampler binding ABI",
                        )
                    })?;
                    if texture_index != sampler_index {
                        return Err(error(
                            "image sampling requires matching texture and sampler slots",
                        ));
                    }
                    abi.texture_bindings
                        .iter()
                        .find(|binding| binding.resource == resource && binding.sampler == sampler)
                        .expect("the synthetic ABI maps every matched slot pair")
                } else {
                    abi.texture_bindings
                        .iter()
                        .find(|binding| binding.resource == resource && binding.sampler == sampler)
                        .ok_or_else(|| {
                            error("sampling register pair is not mapped by the graphics ABI")
                        })?
                };
                // No mutable/raw descriptor register is silently treated as an
                // unchanged Metal texture binding.
                for (base, count) in [
                    (usize::from(resource), 8usize),
                    (usize::from(sampler), 4usize),
                ] {
                    if base + count > scalar_values.len()
                        || scalar_values[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_immediate[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_computed[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_pending[base..base + count]
                            .iter()
                            .any(|pending| *pending)
                    {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                }
                let texture_index = binding.texture;
                let sampler_index = binding.sampler_index;
                let gather = matches!(instruction, Instruction::ImageGather4 { .. });
                if !(1..=15).contains(&dmask) || (gather && !dmask.is_power_of_two()) {
                    return Err(error("image sample requires a valid RGBA mask"));
                }
                let address_count = match instruction {
                    Instruction::ImageSampleD { .. } => 6,
                    Instruction::ImageSampleL { .. } => 3,
                    _ => 2,
                };
                coord.checked_add(address_count - 1).ok_or_else(|| {
                    error(match address_count {
                        2 => "image sample coordinate pair exceeds v255",
                        3 => "image sample coordinate triple exceeds v255",
                        _ => "image sample coordinate tuple exceeds v255",
                    })
                })?;
                let result_count = if gather { 4 } else { dmask.count_ones() as u8 };
                let dst_end = dst
                    .checked_add(result_count - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let (u, v, kind) = match instruction {
                    Instruction::ImageSampleD { .. } => (
                        read!(coord + 4)?,
                        read!(coord + 5)?,
                        SampleKind::Derivatives([
                            read!(coord)?,
                            read!(coord + 1)?,
                            read!(coord + 2)?,
                            read!(coord + 3)?,
                        ]),
                    ),
                    Instruction::ImageSampleL { .. } => (
                        read!(coord)?,
                        read!(coord + 1)?,
                        SampleKind::Lod(Some(read!(coord + 2)?)),
                    ),
                    Instruction::ImageGather4 { .. } => (
                        read!(coord)?,
                        read!(coord + 1)?,
                        SampleKind::Gather(dmask.trailing_zeros() as u8),
                    ),
                    _ => (read!(coord)?, read!(coord + 1)?, SampleKind::Lod(None)),
                };
                sampled_since_wait = true;
                let sample = push!(
                    Some(offset),
                    Op::Sample2d {
                        kind,
                        u,
                        v,
                        texture_index,
                        sampler_index,
                    },
                );
                let channels = (0..4).filter(|c| gather || dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register = Some(push!(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::ImageSampleGraphics {
                dst,
                coord,
                resource,
                sampler,
                dmask,
                dimension,
                mode,
            } if !exporting
                && (stage == Stage::Pixel && dst >= 2
                    || stage == Stage::Vertex
                        && matches!(mode, GraphicsSampleMode::Lz | GraphicsSampleMode::L)) =>
            {
                let texture_index = graphics_texture_slot(resource)
                    .ok_or_else(|| error("sampling outside synthetic texture binding ABI"))?;
                let sampler_index = graphics_sampler_slot(sampler)
                    .ok_or_else(|| error("sampling outside synthetic sampler binding ABI"))?;
                if texture_index != sampler_index {
                    return Err(error(
                        "image sampling requires matching texture and sampler slots",
                    ));
                }
                let gather = mode == GraphicsSampleMode::Gather;
                let count = dimension.coordinate_count()
                    + u8::from(mode.comparison())
                    + u8::from(mode.explicit_lod());
                if coord.checked_add(count - 1).is_none()
                    || !(1..=15).contains(&dmask)
                    || (gather && !dmask.is_power_of_two())
                    || mode.comparison() && dmask != 1
                {
                    return Err(error("invalid image sample tuple or mask"));
                }
                let result_count = if gather { 4 } else { dmask.count_ones() as u8 };
                let dst_end = dst
                    .checked_add(result_count - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let comparison = if mode.comparison() {
                    Some(read!(coord)?)
                } else {
                    None
                };
                let base = coord + u8::from(mode.comparison());
                let u = read!(base)?;
                let v = read!(base + 1)?;
                let w = if dimension == ImageDimension::D2 {
                    u
                } else {
                    read!(base + 2)?
                };
                let lod = if mode.explicit_lod() {
                    Some(read!(base + dimension.coordinate_count())?)
                } else {
                    None
                };
                let sample = push!(
                    Some(offset),
                    Op::SampleGraphics {
                        mode,
                        dimension,
                        coordinates: [u, v, w],
                        comparison,
                        lod,
                        component: dmask.trailing_zeros() as u8,
                        texture_index,
                        sampler_index
                    }
                );
                sampled_since_wait = true;
                let channels = (0..4).filter(|c| gather || dmask & (1 << c) != 0);
                for (register, component) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .zip(channels)
                {
                    *register = Some(push!(Some(offset), Op::SampleChannel { sample, component }));
                }
            }
            Instruction::ImageGetResInfoGraphics {
                dst,
                coord,
                resource,
                dmask,
                dimension,
            } if stage == Stage::Pixel && dst >= 2 && !exporting => {
                let texture_index = graphics_texture_slot(resource).ok_or_else(|| {
                    error("resource information outside synthetic resource binding ABI")
                })?;
                if dmask != 0xf {
                    return Err(error("resource-information queries require dmask:0xf"));
                }
                let dst_end = dst
                    .checked_add(3)
                    .ok_or_else(|| error("resource-information result span exceeds v255"))?;
                let mip = read!(coord)?;
                sampled_since_wait = true;
                for (component, register) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .enumerate()
                {
                    *register = Some(push!(
                        Some(offset),
                        Op::ResourceInfoGraphics {
                            mip,
                            dimension,
                            texture_index,
                            component: component as u8
                        }
                    ));
                }
            }
            Instruction::GraphicsCompareX {
                relation,
                src0,
                src1,
            } if stage == Stage::Pixel && !exporting => {
                let left = read!(src0)?;
                let right = read!(src1)?;
                push!(Some(offset), Op::DiscardUnless(relation, left, right));
            }
            Instruction::ExportNull if stage == Stage::Pixel && ir.null_export.is_none() => {
                ir.null_export = Some(offset);
                exporting = true;
            }
            Instruction::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } if stage == Stage::Pixel && dst >= 2 && !exporting => {
                let texture_index = graphics_texture_slot(resource).ok_or_else(|| {
                    error("resource information outside synthetic resource binding ABI")
                })?;
                if dmask != 0xf {
                    return Err(error("resource-information queries require dmask:0xf"));
                }
                let dst_end = dst
                    .checked_add(3)
                    .ok_or_else(|| error("resource-information result span exceeds v255"))?;
                let mip = read!(coord)?;
                sampled_since_wait = true;
                for (component, register) in registers[usize::from(dst)..=usize::from(dst_end)]
                    .iter_mut()
                    .enumerate()
                {
                    *register = Some(push!(
                        Some(offset),
                        Op::ResourceInfo {
                            mip,
                            texture_index,
                            component: component as u8
                        }
                    ));
                }
            }
            Instruction::NativeImageSample2d {
                dst,
                coords,
                resource,
                sampler,
                dmask,
            } if stage == Stage::Pixel && dst >= 2 && !exporting => {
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
                for (base, count) in [
                    (usize::from(resource), 8usize),
                    (usize::from(sampler), 4usize),
                ] {
                    if base + count > scalar_values.len()
                        || scalar_values[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_immediate[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_computed[base..base + count]
                            .iter()
                            .any(Option::is_some)
                        || scalar_pending[base..base + count].iter().any(|v| *v)
                    {
                        return Err(error("V46 sampled descriptor overwritten or pending"));
                    }
                }
                let texture_index = binding.texture;
                let sampler_index = binding.sampler_index;
                if !(1..=15).contains(&dmask) {
                    return Err(error("image sample requires a nonempty RGBA mask"));
                }
                let dst_end = dst
                    .checked_add(dmask.count_ones() as u8 - 1)
                    .ok_or_else(|| error("image sample result span exceeds v255"))?;
                let u = read!(coords[0])?;
                let v = read!(coords[1])?;
                let sample = ir.push(
                    Some(offset),
                    Op::Sample2dImplicit {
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
            // PHOENIX_V41_PACKED_EXPORT: lower the documented full RGBA
            // packed binary16 color export in the ordinary graphics compiler.
            Instruction::NativeCompressedExport {
                target,
                sources,
                done,
                valid_mask,
            } => {
                if stage != Stage::Pixel || target >= 4 || !valid_mask {
                    return Err(error("invalid packed color export"));
                }
                if ir.colors[usize::from(target)].is_some() {
                    return Err(error("export target is written more than once"));
                }
                let rg = read!(sources[0])?;
                let ba = read!(sources[1])?;
                let values = [
                    ir.push(Some(offset), Op::ExportHalf(rg, false)),
                    ir.push(Some(offset), Op::ExportHalf(rg, true)),
                    ir.push(Some(offset), Op::ExportHalf(ba, false)),
                    ir.push(Some(offset), Op::ExportHalf(ba, true)),
                ];
                ir.colors[usize::from(target)] = Some(Export {
                    offset,
                    values,
                    done,
                });
                exporting = true;
            }
            Instruction::Export {
                target,
                sources: [a, b, c, d],
            } => {
                if ir.null_export.is_some() {
                    return Err(error("export follows null DONE export"));
                }
                let values = [read!(a)?, read!(b)?, read!(c)?, read!(d)?];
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
                    values,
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
            Instruction::ScalarNop { cycles } if cycles & 0xf000 == 0x8000 => {
                if synthetic || exporting {
                    return Err(error("V58 internal transfer requires explicit stage ABI"));
                }
                let dst = (cycles & 127) as usize;
                let words = ((cycles >> 7) & 31) as usize;
                if !matches!(words, 4 | 8 | 16) || dst % 4 != 0 || dst + words > 106 {
                    return Err(error("V58 invalid descriptor transfer tag"));
                }
                let mut cursor = dst;
                while cursor < dst + words {
                    let cb = abi
                        .scalar_buffers
                        .iter()
                        .any(|b| usize::from(b.sgpr) == cursor);
                    let tex = abi
                        .texture_bindings
                        .iter()
                        .any(|b| usize::from(b.resource) == cursor);
                    let samp = abi
                        .texture_bindings
                        .iter()
                        .any(|b| usize::from(b.sampler) == cursor);
                    let span = match (cb, tex, samp) {
                        (true, false, false) | (false, false, true) => 4,
                        (false, true, false) => 8,
                        _ => {
                            return Err(error(
                                "V58 transfer lacks unique typed descriptor binding",
                            ));
                        }
                    };
                    if cursor + span > dst + words {
                        return Err(error("V58 incomplete descriptor transfer"));
                    }
                    cursor += span;
                }
                for r in dst..dst + words {
                    if scalar_pending[r] {
                        return Err(error("V58 overlapping pending scalar transfer"));
                    }
                    scalar_values[r] = None;
                    scalar_immediate[r] = None;
                    scalar_from_buffer[r] = false;
                    scalar_computed[r] = None;
                    scalar_pending[r] = true;
                }
            }
            // PHOENIX_V59_SYNCHRONOUS_WAITS: SSA samples and exports have
            // no asynchronous VM/EXP queue. A nonzero LGKM count must not
            // release pending scalar loads. Only the existing LGKM=0 path does.
            Instruction::WaitLoad | Instruction::WaitStore if !synthetic => {}
            Instruction::NativeWaitCounts { lgkm, .. } if lgkm != 0 => {}
            Instruction::ScalarNop { .. }
            | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. } => {}
            Instruction::EndProgram => {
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
            _ => {
                return Err(error(
                    "instruction is unsupported at this point in the graphics stage",
                ));
            }
        }
    }
    Err(CompileError::Verify {
        offset: length,
        reason: "missing program termination",
    })
}

fn emit_values(stage: &StageIr, ir: &mut String, msl: &mut String) {
    let live = stage.live_values();
    if stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Binary(..)))
    {
        msl.push_str("    #pragma clang fp contract(off)\n    #pragma clang fp reassociate(off)\n");
    }

    for (index, &(offset, op)) in stage.values.iter().enumerate() {
        let value = Value(index);
        let mut sampling_guard = None;
        let (operation, expression) = match op {
            Op::VertexInput(input, component) => {
                let buffer = match input {
                    Float4Input::Position => "positions",
                    Float4Input::Color => "colors",
                    Float4Input::Instance => "instances",
                };
                let index = match input {
                    Float4Input::Instance => "instance_id",
                    _ => "vertex_id",
                };
                (
                    format!("load.vertex.f32 {buffer}[{component}]"),
                    format!("{buffer}[{index}][{component}]"),
                )
            }
            Op::InstanceId => (
                "load.instance_id.u32".to_string(),
                "as_type<float>(instance_id)".to_string(),
            ),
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
                let word = offset / 4
                    + if format.is_packed_rgba8() {
                        0
                    } else {
                        u32::from(component)
                    };
                let load = format!("vertex_buffer{buffer}[{index} * {stride_words}u + {word}u]");
                (
                    format!("load.vertex.{format:?} {load}"),
                    format
                        .packed_rgba8_component_msl(&load, component)
                        .unwrap_or_else(|| format!("as_type<float>({load})")),
                )
            }
            Op::UniformConstant { slot, word } => (
                format!("load.uniform scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::ScalarAlu(op, left, right) => {
                let a = format!("as_type<uint>({left})");
                let b = format!("as_type<uint>({right})");
                let raw = match op {
                    xenora_decoder::ScalarAluOp::LshlB32 => format!("({a} << ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::LshrB32 => format!("({a} >> ({b} & 31u))"),
                    xenora_decoder::ScalarAluOp::AshrI32 => {
                        format!("as_type<uint>(as_type<int>({a}) >> ({b} & 31u))")
                    }
                    xenora_decoder::ScalarAluOp::AddU32 => format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::AddI32 => format!("({a} + {b})"),
                    xenora_decoder::ScalarAluOp::SubU32 => format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::SubI32 => format!("({a} - {b})"),
                    xenora_decoder::ScalarAluOp::AndB32 => format!("({a} & {b})"),
                    xenora_decoder::ScalarAluOp::OrB32 => format!("({a} | {b})"),
                    xenora_decoder::ScalarAluOp::XorB32 => format!("({a} ^ {b})"),
                    xenora_decoder::ScalarAluOp::Andn2B32 => format!("({a} & ~{b})"),
                    xenora_decoder::ScalarAluOp::MulI32 => format!("({a} * {b})"),
                    xenora_decoder::ScalarAluOp::MinU32 => format!("min({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MaxU32 => format!("max({a}, {b})"),
                    xenora_decoder::ScalarAluOp::MinI32 => {
                        format!("as_type<uint>(min(as_type<int>({a}), as_type<int>({b})))")
                    }
                    xenora_decoder::ScalarAluOp::MaxI32 => {
                        format!("as_type<uint>(max(as_type<int>({a}), as_type<int>({b})))")
                    }
                    xenora_decoder::ScalarAluOp::Lshl1AddU32 => format!("(({a} << 1u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl2AddU32 => format!("(({a} << 2u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl3AddU32 => format!("(({a} << 3u) + {b})"),
                    xenora_decoder::ScalarAluOp::Lshl4AddU32 => format!("(({a} << 4u) + {b})"),
                    _ => unreachable!("V65 scalar op was not admitted"),
                };
                (
                    format!("scalar.{op:?} {left}, {right}"),
                    format!("as_type<float>({raw})"),
                )
            }
            Op::DynamicCbvWord {
                slot,
                byte_offset,
                displacement,
            } => {
                let addr = format!("(ulong(as_type<uint>({byte_offset}))+{displacement}ul)");
                (
                    format!(
                        "s_buffer_load.dynamic slot={slot} offset={byte_offset}+{displacement}"
                    ),
                    format!(
                        "as_type<float>((({addr}&3ul)==0ul && {addr}<=65532ul) ? scalar_buffer{slot}[uint({addr}>>2)] : 0u)"
                    ),
                )
            }
            Op::IndexedCbvLoad {
                slot,
                index,
                component,
            } => (
                format!("buffer_load_dwordx4.cbv scalar_buffer{slot}[{index}][{component}]"),
                format!(
                    "as_type<float>(as_type<uint>({index}) < 4096u ? scalar_buffer{slot}[as_type<uint>({index}) * 4u + {component}u] : 0u)"
                ),
            ),
            Op::BufferLoad { slot, word } => (
                format!("s_buffer_load scalar_buffer{slot}[{word}]"),
                format!("as_type<float>(scalar_buffer{slot}[{word}])"),
            ),
            Op::Constant(bits) => (
                format!("const.f32 0x{bits:08x}"),
                format!("as_type<float>(0x{bits:08x}u)"),
            ),
            Op::ConstantBufferLoad { slot, byte_offset } => (
                format!("load.cbv{slot}.u32 byte 0x{byte_offset:x}"),
                format!("as_type<float>(xenora_cbv{slot}[{}])", byte_offset / 4),
            ),
            Op::ExportHalf(source, high) => {
                let shift = if high { 16 } else { 0 };
                (
                    format!("unpack.export.f16 {source}, {shift}"),
                    format!(
                        "float(as_type<half>(ushort((as_type<uint>({source}) >> {shift}u) & 0xffffu)))"
                    ),
                )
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
            Op::F32Triple(a, b, c, mode, abs, neg) => {
                let modifier = |value: Value, i: u8| {
                    let mut raw = format!("as_type<uint>({value})");
                    if abs & (1 << i) != 0 {
                        raw = format!("({raw} & 0x7fffffffu)");
                    }
                    if neg & (1 << i) != 0 {
                        raw = format!("({raw} ^ 0x80000000u)");
                    }
                    format!("as_type<float>({raw})")
                };
                let (a, b, c) = (modifier(a, 0), modifier(b, 1), modifier(c, 2));
                let expr = match mode {
                    0 => format!("fmin(fmin({a},{b}),{c})"),
                    1 => format!("fmax(fmax({a},{b}),{c})"),
                    _ => format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),
                };
                (format!("triple.f32 mode={mode}"), expr)
            }
            Op::F32Reciprocal(a) => (format!("rcp.f32 {a}"), format!("(1.0f / {a})")),
            Op::F32Predicate(op, a, b) => {
                let test = match op {
                    xenora_decoder::VectorCompareOp::CmpLtF32 => format!("({a} < {b})"),
                    xenora_decoder::VectorCompareOp::CmpGtF32 => format!("({a} > {b})"),
                    xenora_decoder::VectorCompareOp::CmpLgF32 => {
                        format!("(({a} < {b}) || ({a} > {b}))")
                    }
                    _ => unreachable!("unsupported lane predicate"),
                };
                (
                    format!("compare.{op:?} {a}, {b}"),
                    format!("({test} ? 1.0f : 0.0f)"),
                )
            }
            Op::LaneSelect(p, a, b) => (
                format!("select {p}, {a}, {b}"),
                format!("(({p} != 0.0f) ? {b} : {a})"),
            ),
            Op::F32SourceModifier(value, abs, neg) => {
                let mut bits = format!("as_type<uint>({value})");
                if abs {
                    bits = format!("({bits} & 0x7fffffffu)");
                }
                if neg {
                    bits = format!("({bits} ^ 0x80000000u)");
                }
                (
                    format!("fp32.source.mod {value} abs={abs} neg={neg}"),
                    format!("as_type<float>({bits})"),
                )
            }
            Op::F32Fma(a, b, c, abs, neg) => {
                let modifier = |value: Value, i: u8| {
                    let mut raw = format!("as_type<uint>({value})");
                    if abs & (1 << i) != 0 {
                        raw = format!("({raw} & 0x7fffffffu)");
                    }
                    if neg & (1 << i) != 0 {
                        raw = format!("({raw} ^ 0x80000000u)");
                    }
                    format!("as_type<float>({raw})")
                };
                (
                    format!("fma.f32 {a}, {b}, {c}"),
                    format!(
                        "fma({}, {}, {})",
                        modifier(a, 0),
                        modifier(b, 1),
                        modifier(c, 2)
                    ),
                )
            }
            Op::F16Fma(first, second, third) => (
                format!("fmac.f16 {first}, {second}, {third}"),
                format!(
                    "as_type<float>(xenora_f16_fma(as_type<uint>({first}), as_type<uint>({second}), as_type<uint>({third})))"
                ),
            ),
            Op::IntegerTernary(operator, a, b, c) => (
                format!("ternary.{operator:?} {a}, {b}, {c}"),
                format!(
                    "as_type<float>({})",
                    super::native_wave64::ternary(
                        operator,
                        &format!("(as_type<uint>({a}))"),
                        &format!("(as_type<uint>({b}))"),
                        &format!("(as_type<uint>({c}))")
                    )
                    .expect("integer VOP3 decoder has a complete integer lowering")
                ),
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
            Op::IntegerTernary(operator, first, second, third) => (
                format!("ternary.{operator:?} {first}, {second}, {third}"),
                format!(
                    "as_type<float>({})",
                    ternary_expression(
                        operator,
                        &format!("as_type<uint>({first})"),
                        &format!("as_type<uint>({second})"),
                        &format!("as_type<uint>({third})"),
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
            Op::Sample2d {
                u,
                v,
                kind,
                texture_index,
                sampler_index,
            } => {
                let operands = format!("tex{texture_index}, samp{sampler_index}, ({u}, {v})");
                let tex = format!("tex{texture_index}");
                let samp = format!("samp{sampler_index}");
                let bias = format!("xenora_lod_bias[{sampler_index}]");
                let mut checks = vec![
                    format!("xenora_graphics_finite({u})"),
                    format!("xenora_graphics_finite({v})"),
                ];
                let (description, level) = match kind {
                    SampleKind::Lod(Some(value)) => {
                        checks.push(format!("xenora_graphics_finite({value})"));
                        (
                            format!("sample_l.2d.f32 {operands}, {value}"),
                            value.to_string(),
                        )
                    }
                    SampleKind::Lod(None) => {
                        (format!("sample_lz.2d.f32 {operands}"), String::from("0.0f"))
                    }
                    SampleKind::Derivatives([dudx, dvdx, dudy, dvdy]) => {
                        for derivative in [dudx, dvdx, dudy, dvdy] {
                            checks.push(format!("xenora_graphics_finite({derivative})"));
                        }
                        let footprint = format!(
                            "max(max(abs({dudx}) * float({tex}.get_width()), abs({dvdx}) * float({tex}.get_height())), max(abs({dudy}) * float({tex}.get_width()), abs({dvdy}) * float({tex}.get_height())))"
                        );
                        checks.push(format!("xenora_graphics_finite({footprint})"));
                        (
                            format!("sample_d.2d.f32 {operands}, ({dudx}, {dvdx}, {dudy}, {dvdy})"),
                            format!("log2(max(1.17549435e-38f, {footprint}))"),
                        )
                    }
                    SampleKind::Gather(component) => (
                        format!("gather4.2d.f32 {operands}[{component}]"),
                        String::new(),
                    ),
                };
                let expression = if let SampleKind::Gather(component) = kind {
                    let component = ["x", "y", "z", "w"][usize::from(component)];
                    format!(
                        "{tex}.gather(xenora_gather_sampler{sampler_index}, float2({u}, {v}), int2(0), component::{component})"
                    )
                } else {
                    let level = format!("{level} + {bias}");
                    checks.push(format!("xenora_graphics_finite({level})"));
                    format!("{tex}.sample({samp}, float2({u}, {v}), level({level}))")
                };
                sampling_guard = Some(checks.join(" && "));
                (description, expression)
            }
            Op::DiscardUnless(relation, left, right) => {
                let comparison = super::float_compare_expression(
                    relation,
                    &format!("as_type<uint>({left})"),
                    &format!("as_type<uint>({right})"),
                );
                (
                    format!("discard.unless.{relation:?} {left}, {right}"),
                    comparison,
                )
            }
            Op::SampleGraphics {
                mode,
                dimension,
                coordinates: [u, v, w],
                comparison,
                lod,
                component,
                texture_index,
                sampler_index,
            } => {
                let tex = format!("tex{texture_index}");
                let samp = format!("samp{sampler_index}");
                let mut checks = vec![
                    format!("xenora_graphics_finite({u})"),
                    format!("xenora_graphics_finite({v})"),
                ];
                let address = match dimension {
                    ImageDimension::D2 => format!("float2({u}, {v})"),
                    ImageDimension::D2Array => {
                        checks.push(format!("xenora_graphics_finite({w}) && {w} >= 0.0f && {w} == floor({w}) && {w} < float({tex}.get_array_size())"));
                        format!("float2({u}, {v}), uint({w})")
                    }
                    ImageDimension::Cube => {
                        checks.push(format!("xenora_graphics_finite({w}) && any(float3({u}, {v}, {w}) != float3(0.0f))"));
                        format!("float3({u}, {v}, {w})")
                    }
                };
                let expression = if let Some(compare) = comparison {
                    checks.push(format!("xenora_graphics_finite({compare})"));
                    let level = if mode == GraphicsSampleMode::Compare {
                        String::new()
                    } else {
                        let base_level =
                            lod.map_or_else(|| "0.0f".to_string(), |value| value.to_string());
                        let level = format!("{base_level} + xenora_lod_bias[{sampler_index}]");
                        checks.push(format!("xenora_graphics_finite({level})"));
                        format!(", level({level})")
                    };
                    format!("float4({tex}.sample_compare({samp}, {address}, {compare}{level}))")
                } else if mode == GraphicsSampleMode::Gather {
                    let component = ["x", "y", "z", "w"][usize::from(component)];
                    let offset = if dimension == ImageDimension::Cube {
                        ""
                    } else {
                        ", int2(0)"
                    };
                    format!(
                        "{tex}.gather(xenora_gather_sampler{sampler_index}, {address}{offset}, component::{component})"
                    )
                } else {
                    let level = lod.map_or_else(|| "0.0f".to_string(), |value| value.to_string());
                    let level = format!("{level} + xenora_lod_bias[{sampler_index}]");
                    checks.push(format!("xenora_graphics_finite({level})"));
                    format!("{tex}.sample({samp}, {address}, level({level}))")
                };
                sampling_guard = Some(checks.join(" && "));
                (
                    format!(
                        "{}.{}.f32 {tex}, {samp}, ({u}, {v}, {w})",
                        mode.mnemonic(),
                        dimension.name()
                    ),
                    expression,
                )
            }
            Op::ResourceInfoGraphics {
                mip,
                dimension,
                texture_index,
                component,
            } => {
                let tex = format!("tex{texture_index}");
                let mip = format!("as_type<uint>({mip})");
                let value = match component {
                    0 => format!("{tex}.get_width({mip})"),
                    1 => format!("{tex}.get_height({mip})"),
                    2 if dimension == ImageDimension::D2Array => format!("{tex}.get_array_size()"),
                    2 => "1u".to_string(),
                    3 => format!("{tex}.get_num_mip_levels()"),
                    _ => unreachable!("resource-information component"),
                };
                (
                    format!(
                        "image_get_resinfo.{}.u32 {tex}[{component}], {mip}",
                        dimension.name()
                    ),
                    format!("as_type<float>(({mip} < {tex}.get_num_mip_levels()) ? {value} : 0u)"),
                )
            }
            Op::ResourceInfo {
                mip,
                texture_index,
                component,
            } => {
                let tex = format!("tex{texture_index}");
                let mip = format!("as_type<uint>({mip})");
                let value = match component {
                    0 => format!("{tex}.get_width({mip})"),
                    1 => format!("{tex}.get_height({mip})"),
                    2 => "1u".to_string(),
                    3 => format!("{tex}.get_num_mip_levels()"),
                    _ => unreachable!("resource-information component"),
                };
                (
                    format!("image_get_resinfo.2d.u32 {tex}[{component}], {mip}"),
                    format!("as_type<float>(({mip} < {tex}.get_num_mip_levels()) ? {value} : 0u)"),
                )
            }
            Op::Sample2dImplicit {
                u,
                v,
                texture_index,
                sampler_index,
            } => (
                format!("sample.2d.f32 tex{texture_index}, samp{sampler_index}, ({u}, {v})"),
                format!("tex{texture_index}.sample(samp{sampler_index}, float2({u}, {v}))"),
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
        let ty = if matches!(
            op,
            Op::Sample2d { .. } | Op::SampleGraphics { .. } | Op::Sample2dImplicit { .. }
        ) {
            "float4"
        } else {
            "float"
        };
        if matches!(op, Op::DiscardUnless(..)) {
            let _ = writeln!(msl, "    if (!({expression})) {{ discard_fragment(); }}");
        } else if live[index] {
            if let Some(guard) = sampling_guard {
                let _ = writeln!(
                    msl,
                    "    float4 {value} = float4(0.0f);\n    if ({guard}) {{\n        {value} = {expression};\n    }} else {{\n        atomic_store_explicit(xenora_sampling_fault, 1u, memory_order_relaxed);\n    }}"
                );
            } else {
                let _ = writeln!(msl, "    {ty} {value} = {expression};");
            }
        }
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
        let make = |target, done, valid_mask| {
            [
                instruction(
                    0,
                    Instruction::MoveB32 {
                        dst: 8,
                        src: VectorSource::Immediate(0x34003800),
                    },
                ),
                instruction(
                    8,
                    Instruction::MoveB32 {
                        dst: 9,
                        src: VectorSource::Immediate(0x3c003a00),
                    },
                ),
                instruction(
                    16,
                    Instruction::NativeCompressedExport {
                        target,
                        sources: [8, 9],
                        done,
                        valid_mask,
                    },
                ),
                instruction(24, Instruction::EndProgram),
            ]
        };
        let program = make(0, true, true);
        let p = lift(Stage::Pixel, &program, 28).unwrap();
        assert!(p.colors[0].as_ref().unwrap().done);
        assert!(matches!(p.values[2].1, Op::ExportHalf(Value(0), false)));
        assert!(matches!(p.values[3].1, Op::ExportHalf(Value(0), true)));
        assert!(matches!(p.values[4].1, Op::ExportHalf(Value(1), false)));
        assert!(matches!(p.values[5].1, Op::ExportHalf(Value(1), true)));
        let mut ir = String::new();
        let mut msl = String::new();
        emit_values(&p, &mut ir, &mut msl);
        assert!(msl.contains(">> 16u"));
        assert!(msl.contains("as_type<half>(ushort("));
        assert!(lift(Stage::Pixel, &make(4, true, true), 28).is_err());
        assert!(lift(Stage::Pixel, &make(0, true, false), 28).is_err());
        assert!(lift(Stage::Vertex, &program, 28).is_err());
        let mut duplicate = program.to_vec();
        duplicate.insert(
            3,
            instruction(
                24,
                Instruction::NativeCompressedExport {
                    target: 0,
                    sources: [8, 9],
                    done: true,
                    valid_mask: true,
                },
            ),
        );
        duplicate[4].offset = 32;
        assert!(lift(Stage::Pixel, &duplicate, 36).is_err());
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
    fn phoenix_v32_graphics_unary_immediate() {
        let instructions = vec![
            instruction(
                0,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::NotB32,
                    dst: 8,
                    src: VectorSource::Immediate(0x12345678),
                },
            ),
            instruction(
                4,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [8, 8, 8, 8],
                },
            ),
            instruction(8, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 12).unwrap();
        assert!(matches!(ir.values[0].1, Op::Constant(0x12345678)));
        assert!(matches!(
            ir.values[1].1,
            Op::Unary(VectorUnary::Not, Value(0))
        ));
    }

    #[test]
    fn phoenix_v31_graphics_integer_ternary() {
        use xenora_decoder::VectorIntegerTernaryVop3Op as T;
        let instructions = vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x12345678),
                },
            ),
            instruction(
                4,
                Instruction::VectorIntegerMixedVop3 {
                    op: T::BfeU32,
                    dst: 9,
                    src0: VectorSource::Register(8),
                    src1: VectorSource::Immediate(4),
                    src2: VectorSource::Immediate(8),
                },
            ),
            instruction(
                12,
                Instruction::VectorIntegerTernaryVop3 {
                    op: T::Med3U32,
                    dst: 10,
                    src0: 8,
                    src1: 9,
                    src2: 9,
                },
            ),
            instruction(
                20,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [10, 10, 10, 10],
                },
            ),
            instruction(24, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 28).expect("integer ternary stage");
        assert!(ir.values.iter().any(|(_, v)| matches!(
            v,
            Op::IntegerTernary(super::super::VectorTernary::BfeU32, ..)
        )));
        assert!(ir.values.iter().any(|(_, v)| matches!(
            v,
            Op::IntegerTernary(super::super::VectorTernary::Med3U32, ..)
        )));
        let mut text = String::new();
        let mut msl = String::new();
        emit_values(&ir, &mut text, &mut msl);
        assert!(text.contains("BfeU32"));
        assert!(text.contains("Med3U32"));
        assert!(msl.contains("as_type<float>"));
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
                    kind: SampleKind::Lod(None),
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
            indexed_cbvs: Vec::new(),
            vertex_buffers: vec![VertexBuffer {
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
        for format in [
            VertexFormat::Unorm8x4,
            VertexFormat::Uint8x4,
            VertexFormat::Snorm8x4,
            VertexFormat::Sint8x4,
        ] {
            assert_eq!(format.byte_width(), 4);
            assert_eq!(format.components(), 4);
            let mut abi = abi_with_attributes();
            abi.vertex_buffers[0].stride = 4;
            abi.vertex_attributes.truncate(1);
            abi.vertex_attributes[0].format = format;
            super::validate_graphics_abi(&abi).expect("packed attribute fits one dword");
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
            for component in 0..4 {
                let expr = format
                    .packed_rgba8_component_msl("vertex_buffer0[vertex_id * 1u + 0u]", component)
                    .unwrap();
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
        assert!(
            msl.contains("vertex_buffer0[instance_id * 5u + 0u]"),
            "{msl}"
        );
    }

    #[test]
    fn initialized_scalar_constant_moves_succeed() {
        let abi = GraphicsAbi {
            indexed_cbvs: Vec::new(),
            constant_buffers: vec![ConstantBuffer { slot: 3, size: 16 }],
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
            indexed_cbvs: Vec::new(),
            constant_buffers: vec![ConstantBuffer { slot: 2, size: 16 }],
            scalar_buffers: vec![ScalarBuffer { sgpr: 8, slot: 2 }],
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
            (252, 2, 0, "source VGPR is uninitialized or reserved"),
            (
                253,
                255,
                4,
                "sampling outside synthetic four-slot resource or sampler binding ABI",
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
fn phoenix_v28_scalar_descriptor_overlap() {
    let mut abi = GraphicsAbi::default();
    abi.constant_buffers = vec![
        ConstantBuffer { slot: 1, size: 64 },
        ConstantBuffer { slot: 2, size: 64 },
    ];
    abi.scalar_buffers = vec![
        ScalarBuffer { sgpr: 4, slot: 1 },
        ScalarBuffer { sgpr: 6, slot: 2 },
    ];
    assert!(validate_graphics_abi(&abi).is_err());
    abi.scalar_buffers[1].sgpr = 8;
    assert!(validate_graphics_abi(&abi).is_ok());
}

// PHOENIX_FIRST_LIGHT_V28

// PHOENIX_V37_4_NATIVE_BINDINGS
// Textures and samplers occupy independent binding namespaces. A shader
// may sample two textures with one sampler, or one texture with two samplers.
fn phoenix_v374_sample_parameters(bindings: &[TextureBinding]) -> Vec<String> {
    let textures: std::collections::BTreeSet<_> = bindings.iter().map(|b| b.texture).collect();
    let samplers: std::collections::BTreeSet<_> =
        bindings.iter().map(|b| b.sampler_index).collect();
    textures
        .into_iter()
        .map(|texture| {
            format!("texture2d<float, access::sample> tex{texture} [[texture({texture})]]")
        })
        .chain(
            samplers
                .into_iter()
                .map(|sampler| format!("sampler samp{sampler} [[sampler({sampler})]]")),
        )
        .collect()
}
#[cfg(test)]
#[test]
fn phoenix_v37_4_shared_sampler_and_texture_declarations() {
    let bindings = [
        TextureBinding {
            resource: 0,
            sampler: 16,
            texture: 1,
            sampler_index: 2,
        },
        TextureBinding {
            resource: 8,
            sampler: 16,
            texture: 6,
            sampler_index: 2,
        },
        TextureBinding {
            resource: 0,
            sampler: 20,
            texture: 1,
            sampler_index: 3,
        },
    ];
    let p = phoenix_v374_sample_parameters(&bindings);
    assert_eq!(p.len(), 4);
    for tag in [
        "[[texture(1)]]",
        "[[texture(6)]]",
        "[[sampler(2)]]",
        "[[sampler(3)]]",
    ] {
        assert_eq!(p.iter().filter(|s| s.contains(tag)).count(), 1);
    }
}

// PHOENIX_V47_SHADER_EXECUTION
#[cfg(test)]
#[test]
fn phoenix_v47_scalar_mov_preserves_literal_and_rejects_pending() {
    use xenora_decoder::{ScalarSource, ScalarUnaryOp};
    let d = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        d(
            0,
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 8,
                src: ScalarSource::Immediate(0x3f800000),
            },
        ),
        d(
            4,
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 9,
                src: ScalarSource::Register(8),
            },
        ),
        d(
            8,
            Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Scalar(9),
            },
        ),
        d(
            12,
            Instruction::Export {
                target: ExportTarget::Position0,
                sources: [0; 4],
            },
        ),
        d(16, Instruction::EndProgram),
    ];
    let abi = GraphicsAbi::default();
    let result = lift(Stage::Vertex, &nodes, 20, &abi, false).unwrap();
    assert!(
        result
            .values
            .iter()
            .any(|(_, op)| matches!(op, Op::Constant(0x3f800000)))
    );
    let mut bad = nodes;
    bad[0].instruction = Instruction::ScalarUnary {
        op: ScalarUnaryOp::MovB32,
        dst: 8,
        src: ScalarSource::Register(10),
    };
    assert!(lift(Stage::Vertex, &bad, 20, &abi, false).is_err());
    bad[0].instruction = Instruction::ScalarUnary {
        op: ScalarUnaryOp::MovB32,
        dst: 126,
        src: ScalarSource::Immediate(0),
    };
    assert!(lift(Stage::Vertex, &bad, 20, &abi, false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v47_packed_color_conversion_uses_bitwise_helper() {
    use xenora_decoder::VectorAluOp;
    let d = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        d(
            0,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x3f800000),
            },
        ),
        d(
            4,
            Instruction::MoveB32 {
                dst: 3,
                src: VectorSource::Immediate(0),
            },
        ),
        d(
            8,
            Instruction::VectorAlu {
                op: VectorAluOp::CvtPkrtzF16F32,
                dst: 4,
                src0: VectorSource::Register(2),
                src1: 3,
            },
        ),
        d(
            12,
            Instruction::NativeCompressedExport {
                target: 0,
                sources: [4, 4],
                done: true,
                valid_mask: true,
            },
        ),
        d(16, Instruction::EndProgram),
    ];
    let result = lift(Stage::Pixel, &nodes, 20, &GraphicsAbi::default(), false).unwrap();
    assert!(
        result
            .values
            .iter()
            .any(|(_, op)| matches!(op, Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32, _, _)))
    );
    let mut ir = String::new();
    let mut msl = String::new();
    emit_values(&result, &mut ir, &mut msl);
    assert!(msl.contains("xenora_pkrtz_f16(as_type<uint>"));
}

// PHOENIX_V49_SIGNATURE_RECOVERY
#[cfg(test)]
#[test]
fn phoenix_v49_fragment_float_arithmetic_explicit_only() {
    use xenora_decoder::VectorAluOp;
    let d = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        d(
            0,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0.25f32.to_bits()),
            },
        ),
        d(
            4,
            Instruction::MoveB32 {
                dst: 3,
                src: VectorSource::Immediate(0.5f32.to_bits()),
            },
        ),
        d(
            8,
            Instruction::VectorAlu {
                op: VectorAluOp::AddF32,
                dst: 4,
                src0: VectorSource::Register(2),
                src1: 3,
            },
        ),
        d(
            12,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [4, 4, 4, 4],
            },
        ),
        d(16, Instruction::EndProgram),
    ];
    let out = lift(Stage::Pixel, &nodes, 20, &GraphicsAbi::default(), false).unwrap();
    let mut ir = String::new();
    let mut msl = String::new();
    emit_values(&out, &mut ir, &mut msl);
    assert!(
        out.values
            .iter()
            .any(|(_, op)| matches!(op, Op::Binary(Binary::Vector(VectorBinary::AddF32), _, _)))
    );
    assert!(msl.contains(" + "));
    assert!(lift(Stage::Pixel, &nodes, 20, &GraphicsAbi::synthetic(), true).is_err());
    let mut bad = nodes;
    bad[2].instruction = Instruction::VectorAlu {
        op: VectorAluOp::AddF32,
        dst: 1,
        src0: VectorSource::Register(2),
        src1: 3,
    };
    assert!(lift(Stage::Pixel, &bad, 20, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v50_explicit_fma_is_fused() {
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        n(
            0,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x3f800000),
            },
        ),
        n(
            4,
            Instruction::NativeFmaF32 {
                dst: 3,
                sources: [
                    VectorSource::Register(2),
                    VectorSource::Immediate(0x40000000),
                    VectorSource::Immediate(0x40400000),
                ],
                abs: 0,
                neg: 0,
            },
        ),
        n(
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [3; 4],
            },
        ),
        n(12, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 16, &GraphicsAbi::default(), false).unwrap();
    let mut text = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut text, &mut msl);
    assert!(msl.contains("fma("));
    assert!(ir.values.iter().any(|(_, o)| matches!(o, Op::F32Fma(..))));
    let mut bad = nodes;
    bad[1].instruction = Instruction::NativeFmaF32 {
        dst: 3,
        sources: [VectorSource::Scalar(50); 3],
        abs: 0,
        neg: 0,
    };
    assert!(lift(Stage::Pixel, &bad, 16, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_mask_raster_proof() {
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let mut nodes = [
        n(
            0,
            Instruction::NativeMaskPair {
                dst: 14,
                src: 126,
                wqm: false,
            },
        ),
        n(
            4,
            Instruction::NativeMaskPair {
                dst: 126,
                src: 126,
                wqm: true,
            },
        ),
        n(
            8,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x3f800000),
            },
        ),
        n(
            12,
            Instruction::NativeMaskPair {
                dst: 126,
                src: 14,
                wqm: false,
            },
        ),
        n(
            16,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [2; 4],
            },
        ),
        n(20, Instruction::EndProgram),
    ];
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_ok());
    nodes[3].instruction = Instruction::ScalarNop { cycles: 0 };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_err());
    nodes[3].instruction = Instruction::NativeMaskPair {
        dst: 126,
        src: 16,
        wqm: false,
    };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_err());
    nodes[3].instruction = Instruction::NativeMaskPair {
        dst: 126,
        src: 14,
        wqm: false,
    };
    nodes[2].instruction = Instruction::MoveB32 {
        dst: 2,
        src: VectorSource::Scalar(14),
    };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v53_raster_mask_and() {
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let mut nodes = [
        n(
            0,
            Instruction::NativeMaskPair {
                dst: 14,
                src: 126,
                wqm: false,
            },
        ),
        n(
            4,
            Instruction::NativeMaskPair {
                dst: 126,
                src: 126,
                wqm: true,
            },
        ),
        n(
            8,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x3f800000),
            },
        ),
        n(
            12,
            Instruction::NativeMaskLogic {
                dst: 126,
                src0: 126,
                src1: 14,
                op: 0,
            },
        ),
        n(
            16,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [2; 4],
            },
        ),
        n(20, Instruction::EndProgram),
    ];
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_ok());
    nodes[3].instruction = Instruction::NativeMaskLogic {
        dst: 126,
        src0: 14,
        src1: 126,
        op: 0,
    };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_ok());
    nodes[3].instruction = Instruction::NativeMaskLogic {
        dst: 126,
        src0: 126,
        src1: 16,
        op: 0,
    };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_err());
    nodes[3].instruction = Instruction::NativeMaskLogic {
        dst: 126,
        src0: 126,
        src1: 14,
        op: 1,
    };
    assert!(lift(Stage::Pixel, &nodes, 24, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v55_implicit_sample_emission() {
    // Isolate emission from the separate descriptor-binding proof.
    let mut stage = StageIr::default();
    let u = stage.push(Some(0), Op::Constant(0x3e800000));
    let v = stage.push(Some(4), Op::Constant(0x3f000000));
    stage.push(
        Some(8),
        Op::Sample2dImplicit {
            u,
            v,
            texture_index: 0,
            sampler_index: 0,
        },
    );
    let mut ir = String::new();
    let mut msl = String::new();
    emit_values(&stage, &mut ir, &mut msl);
    assert!(msl.contains(".sample(samp0, float2("));
    assert!(!msl.contains("level("));
}

#[cfg(test)]
#[test]
fn phoenix_v58_timed_descriptor_lift() {
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        constant_buffers: vec![ConstantBuffer { slot: 1, size: 16 }],
        scalar_buffers: vec![ScalarBuffer { sgpr: 8, slot: 1 }],
        ..GraphicsAbi::default()
    };
    let node = |offset, byte_len, instruction| DecodedInstruction {
        offset,
        byte_len,
        instruction,
    };
    let nodes = [
        node(
            0,
            4,
            Instruction::ScalarUnary {
                op: xenora_decoder::ScalarUnaryOp::MovB32,
                dst: 9,
                src: xenora_decoder::ScalarSource::Immediate(0),
            },
        ),
        node(4, 4, Instruction::ScalarNop { cycles: 0x8208 }),
        node(8, 4, Instruction::ScalarNop { cycles: 0 }),
        node(12, 4, Instruction::WaitScalarLoad),
        node(
            16,
            8,
            Instruction::ScalarBufferLoad {
                dst: 12,
                resource: 8,
                offset: 0,
                soffset: None,
                dwords: 4,
            },
        ),
        node(24, 4, Instruction::WaitScalarLoad),
        node(
            28,
            4,
            Instruction::MoveB32 {
                dst: 8,
                src: VectorSource::Scalar(12),
            },
        ),
        node(
            32,
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [8, 8, 8, 8],
            },
        ),
        node(40, 4, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 44, &abi, false).unwrap();
    assert!(
        ir.values
            .iter()
            .any(|(_, op)| matches!(op, Op::BufferLoad { slot: 1, word: 0 }))
    );
    let mut bad = nodes.clone();
    bad[3].instruction = Instruction::ScalarNop { cycles: 0 };
    assert!(lift(Stage::Pixel, &bad, 44, &abi, false).is_err());
    let mut bad = nodes.clone();
    bad[1].instruction = Instruction::ScalarNop { cycles: 0 };
    assert!(lift(Stage::Pixel, &bad, 44, &abi, false).is_err());
    assert!(lift(Stage::Pixel, &nodes, 44, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_wait_lift() {
    let node = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        node(
            0,
            Instruction::MoveB32 {
                dst: 8,
                src: VectorSource::Immediate(0x3f800000),
            },
        ),
        node(4, Instruction::WaitLoad),
        node(
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [8; 4],
            },
        ),
        node(
            12,
            Instruction::NativeWaitCounts {
                vm: 63,
                exp: 0,
                lgkm: 63,
            },
        ),
        node(16, Instruction::EndProgram),
    ];
    assert!(lift(Stage::Pixel, &nodes, 20, &GraphicsAbi::default(), false).is_ok());
}

#[cfg(test)]
#[test]
fn phoenix_v59_legacy_lift() {
    let raw = |w: &[u32]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    let code = raw(&[0xbe820381, 0xbe830382, 0xd5070002, 0x00000602, 0xbf810000]);
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, &code).unwrap();
    let ir = lift(
        Stage::Pixel,
        &nodes,
        code.len(),
        &GraphicsAbi::default(),
        false,
    )
    .unwrap();
    assert!(
        ir.values
            .iter()
            .any(|(_, o)| matches!(o, Op::IntegerBinary(VectorBinary::MulLegacyF32, _, _)))
    );
}

#[cfg(test)]
#[test]
fn phoenix_v59_rcp_graphics_ir() {
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        n(
            0,
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x40000000),
            },
        ),
        n(
            4,
            Instruction::NativeRcpF32 {
                dst: 3,
                src: VectorSource::Register(2),
            },
        ),
        n(
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [3; 4],
            },
        ),
        n(12, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 16, &GraphicsAbi::default(), false).unwrap();
    assert!(
        ir.values
            .iter()
            .any(|(_, o)| matches!(o, Op::F32Reciprocal(..)))
    );
    let mut text = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut text, &mut msl);
    assert!(msl.contains("1.0f /"));
}

#[cfg(test)]
#[test]
fn phoenix_v59_masks_lift() {
    let node = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        node(
            0,
            Instruction::MoveB32 {
                dst: 7,
                src: VectorSource::Immediate(0x40000000),
            },
        ),
        node(
            4,
            Instruction::VectorCompare {
                op: xenora_decoder::VectorCompareOp::CmpLtF32,
                src0: VectorSource::Immediate(0),
                src1: 7,
            },
        ),
        node(
            8,
            Instruction::NativeCndmaskImmediate {
                dst: 8,
                src0: 0x3f800000,
                src1: 0,
            },
        ),
        node(
            12,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [8, 8, 8, 8],
            },
        ),
        node(16, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 20, &GraphicsAbi::default(), false).unwrap();
    let mut text = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut text, &mut msl);
    assert!(msl.contains(" < "));
    assert!(msl.contains(" != 0.0f"));
    let mut bad = nodes;
    bad[1].instruction = Instruction::VectorNop;
    assert!(lift(Stage::Pixel, &bad, 20, &GraphicsAbi::default(), false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v60_indexed_cbv_lift() {
    let abi = GraphicsAbi {
        constant_buffers: vec![ConstantBuffer {
            slot: 1,
            size: 65536,
        }],
        scalar_buffers: vec![ScalarBuffer { sgpr: 0, slot: 1 }],
        indexed_cbvs: vec![0],
        ..GraphicsAbi::default()
    };
    let n = |offset, byte_len, instruction| DecodedInstruction {
        offset,
        byte_len,
        instruction,
    };
    let nodes = [
        n(
            0,
            4,
            Instruction::MoveB32 {
                dst: 6,
                src: VectorSource::Immediate(3),
            },
        ),
        n(
            4,
            8,
            Instruction::BufferLoad {
                data: 6,
                index: 6,
                resource: 0,
                width: xenora_decoder::BufferLoadWidth::Dwordx4,
            },
        ),
        n(12, 4, Instruction::WaitLoad),
        n(
            16,
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [6, 7, 8, 9],
            },
        ),
        n(24, 4, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 28, &abi, false).unwrap();
    let mut txt = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut txt, &mut msl);
    assert!(msl.contains("< 4096u"));
    assert!(msl.contains("* 4u + 3u"));
    assert_eq!(
        ir.values
            .iter()
            .filter(|(_, x)| matches!(x, Op::IndexedCbvLoad { .. }))
            .count(),
        4
    );
    let mut bad = abi.clone();
    bad.indexed_cbvs.clear();
    assert!(lift(Stage::Pixel, &nodes, 28, &bad, false).is_err());
    let mut bad = abi;
    bad.constant_buffers[0].size = 16;
    assert!(lift(Stage::Pixel, &nodes, 28, &bad, false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v62_mixed_f32_lift() {
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        n(
            0,
            Instruction::MoveB32 {
                dst: 4,
                src: VectorSource::Immediate(0xc0000000),
            },
        ),
        n(
            4,
            Instruction::NativeBinaryF32Vop3 {
                op: xenora_decoder::VectorAluVop3Op::SubF32,
                dst: 5,
                src0: VectorSource::Immediate(0x3f800000),
                src1: VectorSource::Register(4),
                abs: 2,
                neg: 0,
            },
        ),
        n(
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [5; 4],
            },
        ),
        n(12, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 16, &GraphicsAbi::default(), false).unwrap();
    assert!(
        ir.values
            .iter()
            .any(|(_, o)| matches!(o, Op::F32SourceModifier(_, true, false)))
    );
    assert!(
        ir.values
            .iter()
            .any(|(_, o)| matches!(o, Op::IntegerBinary(VectorBinary::SubF32, _, _)))
    );
    let mut text = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut text, &mut msl);
    assert!(msl.contains("0x7fffffffu"));
}

#[cfg(test)]
#[test]
fn phoenix_v65_scalar_ssa_and_dynamic_cbv() {
    use xenora_decoder::{ScalarAluOp, ScalarSource, ScalarUnaryOp};
    let abi = GraphicsAbi {
        constant_buffers: vec![
            ConstantBuffer {
                slot: 1,
                size: 65536,
            },
            ConstantBuffer { slot: 2, size: 4 },
        ],
        scalar_buffers: vec![ScalarBuffer { sgpr: 0, slot: 1 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 12,
            slot: 2,
            word: 0,
        }],
        ..GraphicsAbi::default()
    };
    let n = |offset, instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let nodes = [
        n(
            0,
            Instruction::ScalarAlu {
                op: ScalarAluOp::LshlB32,
                dst: 14,
                src0: ScalarSource::Register(12),
                src1: ScalarSource::Immediate(4),
            },
        ),
        n(
            4,
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst: 15,
                src: ScalarSource::Register(14),
            },
        ),
        n(
            8,
            Instruction::ScalarBufferLoad {
                dst: 8,
                resource: 0,
                offset: 0,
                soffset: Some(15),
                dwords: 4,
            },
        ),
        n(12, Instruction::WaitScalarLoad),
        n(
            16,
            Instruction::MoveB32 {
                dst: 6,
                src: VectorSource::Scalar(8),
            },
        ),
        n(
            20,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [6; 4],
            },
        ),
        n(24, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 28, &abi, false).unwrap();
    assert!(
        ir.values
            .iter()
            .any(|(_, op)| matches!(op, Op::ScalarAlu(ScalarAluOp::LshlB32, ..)))
    );
    assert_eq!(
        ir.values
            .iter()
            .filter(|(_, op)| matches!(op, Op::DynamicCbvWord { .. }))
            .count(),
        4
    );
    let mut txt = String::new();
    let mut msl = String::new();
    emit_values(&ir, &mut txt, &mut msl);
    assert!(msl.contains("<<"));
    assert!(msl.contains("65532ul"));
    let mut bad = nodes;
    bad[3].instruction = Instruction::VectorNop;
    assert!(lift(Stage::Pixel, &bad, 28, &abi, false).is_err());
    let mut bad = nodes;
    bad[1].instruction = Instruction::ScalarUnary {
        op: ScalarUnaryOp::MovB32,
        dst: 2,
        src: ScalarSource::Register(14),
    };
    assert!(lift(Stage::Pixel, &bad, 28, &abi, false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_root_pointer_lift() {
    use xenora_decoder::{ScalarAluOp, ScalarSource};
    let abi = GraphicsAbi {
        constant_buffers: vec![
            ConstantBuffer {
                slot: 1,
                size: 65536,
            },
            ConstantBuffer { slot: 2, size: 4 },
        ],
        scalar_buffers: vec![ScalarBuffer { sgpr: 16, slot: 1 }],
        scalar_constants: vec![ScalarConstant {
            sgpr: 2,
            slot: 2,
            word: 0,
        }],
        ..GraphicsAbi::default()
    };
    let n = |offset, byte_len, instruction| DecodedInstruction {
        offset,
        byte_len,
        instruction,
    };
    let nodes = [
        n(
            0,
            4,
            Instruction::ScalarAlu {
                op: ScalarAluOp::LshlB32,
                dst: 14,
                src0: ScalarSource::Register(2),
                src1: ScalarSource::Immediate(4),
            },
        ),
        n(
            4,
            8,
            Instruction::NativeScalarPointerLoadReg {
                dst: 0,
                base: 16,
                offset: 8,
                soffset: 14,
                dwords: 4,
            },
        ),
        n(12, 4, Instruction::WaitScalarLoad),
        n(
            16,
            4,
            Instruction::MoveB32 {
                dst: 6,
                src: VectorSource::Scalar(3),
            },
        ),
        n(
            20,
            8,
            Instruction::Export {
                target: ExportTarget::RenderTarget {
                    index: 0,
                    done: true,
                },
                sources: [6; 4],
            },
        ),
        n(28, 4, Instruction::EndProgram),
    ];
    let ir = lift(Stage::Pixel, &nodes, 32, &abi, false).unwrap();
    let words: Vec<u32> = ir
        .values
        .iter()
        .filter_map(|(_, op)| match op {
            Op::DynamicCbvWord {
                slot: 1,
                displacement,
                ..
            } => Some(*displacement),
            _ => None,
        })
        .collect();
    assert_eq!(words, [8, 12, 16, 20]);
    // Reading the result before s_waitcnt is rejected.
    let mut bad = nodes;
    bad[2].instruction = Instruction::VectorNop;
    assert!(lift(Stage::Pixel, &bad, 32, &abi, false).is_err());
    // A static-extent (non-window) binding is not a dynamic root.
    let mut small = abi.clone();
    small.constant_buffers[0].size = 256;
    assert!(lift(Stage::Pixel, &nodes, 32, &small, false).is_err());
    // An unbound base pair is never treated as a root.
    let mut unbound = abi;
    unbound.scalar_buffers[0].sgpr = 20;
    assert!(lift(Stage::Pixel, &nodes, 32, &unbound, false).is_err());
}
