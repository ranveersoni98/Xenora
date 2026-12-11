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
        let duplicate = abi
            .scalar_buffers
            .iter()
            .filter(|b| b.sgpr == buffer.sgpr)
            .count()
            > 1;
        if duplicate
            && !abi
                .descriptor_origin_slots
                .iter()
                .any(|(sgpr, _, slot)| *sgpr == buffer.sgpr && *slot == buffer.slot)
        {
            return fail("scalar buffer descriptor overlaps an initialized scalar");
        }
        for register in usize::from(buffer.sgpr)..usize::from(buffer.sgpr) + 4 {
            if scalars[register] {
                let from_constant = abi
                    .scalar_constants
                    .iter()
                    .any(|c| usize::from(c.sgpr) == register);
                // PHOENIX_V70_DESC_LIFETIME: overlaps between two timed
                // descriptor entries (identical or partially overlapping
                // quads from sequential rematerialization) are resolved by
                // timed tags; untimed overlaps still reject.
                let timed = |slot: u8| {
                    abi.descriptor_origin_slots
                        .iter()
                        .any(|&(_, _, s)| s == slot)
                };
                let other_timed = abi.scalar_buffers.iter().any(|b| {
                    b.slot != buffer.slot
                        && usize::from(b.sgpr) <= register
                        && register < usize::from(b.sgpr) + 4
                        && timed(b.slot)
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
    F32Sqrt(Value),       // PHOENIX_V70_SQRT
    F32Cos(Value),        // V77-D: v_cos_f32 (radians)
    F32Sin(Value),        // V77-D: v_sin_f32 (radians)
    /// PHOENIX_V71_OMOD: VOP3 CLAMP output modifier (applied after OMOD):
    /// clamp to [0,1] with NaN -> 0, matching AMD float clamp semantics.
    F32ClampUnit(Value),
    // PHOENIX_V59_LANE_MASK: full EXEC, lane-local predicate only.
    F32Predicate(xenora_decoder::VectorCompareOp, Value, Value),
    LaneSelect(Value, Value, Value),
    // V77-D loop support: a backward conditional branch lowers to a
    // structured MSL do-while. LoopPhi declares a mutable variable before
    // the loop (init value), LoopBegin opens the block, LoopUpdate assigns
    // carried values at the backedge, LoopBackedge breaks or repeats.
    LoopPhi {
        init: Value,
    },
    LoopBegin,
    LoopUpdate {
        target: Value,
        source: Value,
    },
    LoopBackedge {
        predicate: Value,
        continue_when_nonzero: bool,
    },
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
        lod: Option<Value>,
        u: Value,
        v: Value,
        texture_index: u8,
        sampler_index: u8,
    },
    // PHOENIX_V55_OPERANDS: implicit derivatives are evaluated by the fragment pipeline.
    Sample2dImplicit {
        u: Value,
        v: Value,
        texture_index: u8,
        sampler_index: u8,
    },
    // V77-D: NSA2 implicit-LOD sample of a 2D-array texture.
    Sample2dArray {
        u: Value,
        v: Value,
        array: Value,
        texture_index: u8,
        sampler_index: u8,
    },
    // PHOENIX_V70_IMAGE_LOAD: integer texel read (MIMG image_load), no
    // sampler or filtering; coordinates are raw texel indices.
    TexelLoad {
        u: Value,
        v: Value,
        slice: Option<Value>,
        texture_index: u8,
    },
    /// PHOENIX_V70_DIM5_ARRAY: TFE fail flag for a 2D-array texel load
    /// (1.0 when any coordinate is out of bounds, else 0.0).
    TexelLoadFail {
        u: Value,
        v: Value,
        slice: Value,
        texture_index: u8,
    },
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
/// center-perspective interpolation under this ABI. Single-phase P0
/// parameter reads (`v_interp_mov_f32`, selector 2) lower to flat
/// interpolation of that attribute. Vertex FP32 addition and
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
    compile_graphics_with_stage_abi_and_enabled_color_targets(
        architecture,
        vertex,
        pixel,
        vertex_abi,
        pixel_abi,
        None,
    )
}

/// Translate a linked pipeline against an optional enabled-color-target
/// mask (bit N set: guest render target N is enabled, as in a snapshot of
/// the CB_SHADER_MASK register).
///
/// `None` preserves the historical contract byte-for-byte: the pixel stage
/// must export a contiguous MRT0..MRTn-1 set. `Some(mask)` admits sparse
/// guest-indexed exports (for example MRT0 and MRT2 under mask `0b101`):
/// each present export is emitted at its guest target index
/// (`[[color(N)]]` with N equal to the export index), an export whose
/// target bit is clear in the mask is refused, and enabled targets with
/// no export get no output field (direct subset mapping). A zero mask or
/// bits above MRT3 are refused rather than guessed at. The mask is
/// caller-supplied; this translator does not read any guest register, so
/// plumbing an actual CB_SHADER_MASK snapshot into this argument is the
/// caller's responsibility.
pub fn compile_graphics_with_stage_abi_and_enabled_color_targets(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    vertex_abi: &GraphicsAbi,
    pixel_abi: &GraphicsAbi,
    enabled_color_targets: Option<u8>,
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
    match enabled_color_targets {
        None => {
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
        }
        Some(mask) => {
            if mask == 0 {
                return Err(CompileError::GraphicsLink {
                    reason: "enabled color target mask is empty; sparse MRT routing is ambiguous",
                });
            }
            if mask & !0x0f != 0 {
                return Err(CompileError::GraphicsLink {
                    reason: "enabled color target mask exceeds MRT0-MRT3",
                });
            }
            if color_mask == 0 {
                return Err(CompileError::GraphicsLink {
                    reason: "pixel stage requires a color MRT export",
                });
            }
            if color_mask & !mask != 0 {
                return Err(CompileError::GraphicsLink {
                    reason: "pixel MRT export targets a render target disabled by CB_SHADER_MASK",
                });
            }
        }
    }
    let final_export_offset = pixel
        .colors
        .iter()
        .flatten()
        .chain(&pixel.depth)
        .map(|export| export.offset)
        .max()
        .expect("present color or depth export");
    for export in pixel.colors.iter().flatten().chain(&pixel.depth) {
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
    // Flat single-phase reads (v_interp_mov_f32 P0, the first-vertex
    // parameter) interpolate flat; p1/p2 pairs interpolate with
    // perspective correction. The same attribute must not be read both
    // ways: one Metal qualifier cannot describe it. (No SPI/interp-mode
    // record is plumbed into this compiler: GraphicsAbi carries no such
    // field, so the read form in the pixel stream is the mode signal
    // available here.)
    let mut flat_attributes = 0u16;
    let mut perspective_attributes = 0u16;
    for node in &pixel_decoded {
        match node.instruction {
            Instruction::Interpolate {
                phase: InterpolationPhase::First,
                attribute,
                ..
            } if attribute <= 7 => perspective_attributes |= 1 << attribute,
            Instruction::InterpolateMove {
                parameter: 2,
                attribute,
                ..
            } if attribute <= 7 => flat_attributes |= 1 << attribute,
            _ => {}
        }
    }
    if flat_attributes & perspective_attributes != 0 {
        return Err(CompileError::GraphicsLink {
            reason: "pixel attribute is read with both flat and perspective interpolation",
        });
    }
    let interpolates = interpolated_attributes != 0;
    let uses_barycentric = pixel
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::Barycentric(_)));

    let has_sampling = pixel.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Sample2d { .. }
                | Op::Sample2dImplicit { .. }
                | Op::Sample2dArray { .. }
                | Op::TexelLoad { .. }
        )
    });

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
            // Flat attributes carry Metal's `flat` interpolation
            // qualifier; all others keep center-perspective. Syntax
            // verified against the on-machine Metal compiler, which
            // accepts `[[user(locnN), flat]]` on a stage-in varying.
            let qualifier = if flat_attributes & (1 << index) != 0 {
                "flat"
            } else {
                "center_perspective"
            };
            let _ = writeln!(
                msl,
                "    float4 parameter{index} [[user(locn{index}), {qualifier}]];"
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
    for (index, export) in pixel.colors.iter().enumerate() {
        if export.is_some() {
            let _ = writeln!(msl, "    float4 color{index} [[color({index})]];");
        }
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
                    Op::TexelLoad {
                        slice: Some(_),
                        texture_index,
                        ..
                    } => Some(*texture_index),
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

#[cfg(test)]
mod sparse_mrt_tests {
    use crate::Architecture;

    use super::{
        CompileError, GraphicsAbi, compile_graphics_with_stage_abi,
        compile_graphics_with_stage_abi_and_enabled_color_targets,
    };

    // Byte encodings follow the x9-constant-vs / x9-constant-ps /
    // x9-mrt-ps fixtures: the two leading moves initialize v8/v9, each
    // export is an uncompressed VM-marked word pair (target bits step by
    // 0x10 per MRT index, DONE adds 0x08), and s_endpgm terminates.
    const VERTEX: [u32; 3] = [0xf800_08cf, 0x0302_0100, 0xbf81_0000];
    const PIXEL_PREFIX: [u32; 2] = [0x7e10_02f2, 0x7e12_0280];
    const MRT0: [u32; 2] = [0xf800_100f, 0x0809_0908];
    const MRT1: [u32; 2] = [0xf800_101f, 0x0809_0809];
    const MRT2_DONE: [u32; 2] = [0xf800_182f, 0x0808_0909];
    const END: u32 = 0xbf81_0000;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn pixel(exports: &[u32]) -> Vec<u8> {
        let mut words = PIXEL_PREFIX.to_vec();
        words.extend_from_slice(exports);
        words.push(END);
        bytes(&words)
    }

    fn compile(pixel: &[u8], mask: Option<u8>) -> Result<crate::CompiledShader, CompileError> {
        let synthetic = GraphicsAbi::synthetic();
        compile_graphics_with_stage_abi_and_enabled_color_targets(
            Architecture::Gfx1030,
            &bytes(&VERTEX),
            pixel,
            &synthetic,
            &synthetic,
            mask,
        )
    }

    #[test]
    fn sparse_mrt_exports_route_to_guest_color_indices_under_mask() {
        let mut sparse = MRT0.to_vec();
        sparse.extend_from_slice(&MRT2_DONE);
        let compiled =
            compile(&pixel(&sparse), Some(0b101)).expect("mrt0+mrt2 under mask 0b101 compiles");
        assert!(
            compiled.msl.contains("float4 color0 [[color(0)]]"),
            "{}",
            compiled.msl
        );
        assert!(
            compiled.msl.contains("float4 color2 [[color(2)]]"),
            "{}",
            compiled.msl
        );
        assert!(!compiled.msl.contains("[[color(1)]]"), "{}", compiled.msl);
        assert!(!compiled.msl.contains("[[color(3)]]"), "{}", compiled.msl);
        assert!(
            compiled.ir.contains("export.f32x4 mrt0,"),
            "{}",
            compiled.ir
        );
        assert!(
            compiled.ir.contains("export.f32x4 mrt2,"),
            "{}",
            compiled.ir
        );

        // Without a mask the historical contiguity refusal is unchanged.
        let error = compile(&pixel(&sparse), None).unwrap_err();
        assert!(
            matches!(error, CompileError::GraphicsLink { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("contiguous"), "{error}");
        let legacy = compile_graphics_with_stage_abi(
            Architecture::Gfx1030,
            &bytes(&VERTEX),
            &pixel(&sparse),
            &GraphicsAbi::synthetic(),
            &GraphicsAbi::synthetic(),
        )
        .unwrap_err();
        assert_eq!(legacy.to_string(), error.to_string());

        // A superset mask still maps the present subset directly.
        let subset = compile(&pixel(&sparse), Some(0b1111)).expect("subset exports compile");
        assert!(
            subset.msl.contains("float4 color2 [[color(2)]]"),
            "{}",
            subset.msl
        );
        assert!(!subset.msl.contains("[[color(1)]]"), "{}", subset.msl);

        // MRT0 is not required when the mask enables only a later target.
        let only_mrt2 = compile(&pixel(&MRT2_DONE), Some(0b100)).expect("mrt2-only compiles");
        assert!(
            only_mrt2.msl.contains("float4 color2 [[color(2)]]"),
            "{}",
            only_mrt2.msl
        );
        assert!(!only_mrt2.msl.contains("[[color(0)]]"), "{}", only_mrt2.msl);
    }

    #[test]
    fn contiguous_mrt_output_is_identical_with_and_without_mask() {
        let mut contiguous = MRT0.to_vec();
        contiguous.extend_from_slice(&MRT1);
        contiguous.extend_from_slice(&MRT2_DONE);
        let ps = pixel(&contiguous);
        let without_mask = compile(&ps, None).expect("contiguous exports compile");
        let with_mask = compile(&ps, Some(0b111)).expect("contiguous exports compile");
        assert_eq!(without_mask.msl, with_mask.msl);
        assert_eq!(without_mask.ir, with_mask.ir);
        for index in 0..3 {
            assert!(
                without_mask
                    .msl
                    .contains(&format!("float4 color{index} [[color({index})]]")),
                "{}",
                without_mask.msl
            );
        }
    }

    #[test]
    fn exports_for_disabled_targets_and_bad_masks_are_refused() {
        let mut sparse = MRT0.to_vec();
        sparse.extend_from_slice(&MRT2_DONE);
        let disabled = compile(&pixel(&sparse), Some(0b001)).unwrap_err();
        assert!(
            matches!(disabled, CompileError::GraphicsLink { .. }),
            "{disabled}"
        );
        assert!(
            disabled.to_string().contains("disabled by CB_SHADER_MASK"),
            "{disabled}"
        );

        let empty = compile(&pixel(&sparse), Some(0)).unwrap_err();
        assert!(empty.to_string().contains("mask is empty"), "{empty}");

        let wide = compile(&pixel(&sparse), Some(0b1_0000)).unwrap_err();
        assert!(wide.to_string().contains("exceeds MRT0-MRT3"), "{wide}");
    }
}
