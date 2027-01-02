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
        // Field-wise comparison against the synthetic table instead of
        // constructing (allocating) a fresh `synthetic()` ABI per call;
        // this runs on every graphics compilation.
        self.vertex_buffers.as_slice()
            == [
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
            ]
            .as_slice()
            && self.vertex_attributes.as_slice()
                == [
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
                ]
                .as_slice()
            && self.texture_bindings.as_slice()
                == [TextureBinding {
                    resource: 0,
                    sampler: 8,
                    texture: 0,
                    sampler_index: 0,
                }]
                .as_slice()
            && self.constant_buffers.is_empty()
            && self.scalar_constants.is_empty()
            && self.scalar_buffers.is_empty()
            && self.indexed_cbvs.is_empty()
            && self.descriptor_origin_slots.is_empty()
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
    for binding in &abi.texture_bindings {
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
    /// Flat (P0, first-vertex) read of an attribute that is also read with
    /// perspective interpolation. Produced only by the link-stage split
    /// rewrite in
    /// [`compile_graphics_with_stage_abi_and_enabled_color_targets_uncached`]
    /// (the lifter emits mode-agnostic `Interpolate` for both read forms);
    /// emitted against the split `<attribute>_flat` stage-in field, which
    /// the vertex stage writes with the same values as the perspective
    /// field.
    InterpolateFlat(u8, u8),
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
    F32Exp2(Value),       // AMD v_exp_f32: 2^x, lane-local
    F32Log2(Value),       // AMD v_log_f32: log2(x), lane-local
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
    colors: [Option<Export>; 8],
    depth: Option<Export>,
}

impl StageIr {
    fn push(&mut self, offset: Option<usize>, op: Op) -> Value {
        let value = Value(self.values.len());
        self.values.push((offset, op));
        value
    }
}

/// Compiles a linked synthetic gfx1030 pipeline with one through eight
/// contiguous RGBA8 color attachments.
///
/// Vertex VGPRs 0–3 receive one clip-space position from buffer 0 and VGPRs 4–7
/// receive one color from buffer 1. Each buffer contains one float4 per
/// vertex. Pixel VGPRs 0 and 1 are reserved for the I and J barycentric
/// coordinates. Adjacent interpolation pairs for PARAM0 lower to Metal's
/// center-perspective interpolation under this ABI. Single-phase P0
/// parameter reads (`v_interp_mov_f32`, selector 2) lower to flat
/// interpolation of that attribute. An attribute read both ways (one per
/// shader, the documented content shape) is split: the original field
/// stays center-perspective and a flat copy at `locn8` carries the same
/// vertex values; at most one attribute may split. Vertex FP32 addition and
/// multiplication use separate operations and require the backend's safe and
/// precise Metal math modes.
pub fn compile_graphics(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
) -> Result<CompiledShader, CompileError> {
    compile_graphics_with_abi(architecture, vertex, pixel, &SYNTHETIC_ABI)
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
/// no export get no output field (direct subset mapping). A zero mask
/// is refused. The mask is
/// caller-supplied; this translator does not read any guest register, so
/// plumbing an actual CB_SHADER_MASK snapshot into this argument is the
/// caller's responsibility. [`compile_graphics_with_stage_abi_and_cb_shader_mask`]
/// decodes the raw guest dword into this argument.
pub fn compile_graphics_with_stage_abi_and_enabled_color_targets(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    vertex_abi: &GraphicsAbi,
    pixel_abi: &GraphicsAbi,
    enabled_color_targets: Option<u8>,
) -> Result<CompiledShader, CompileError> {
    // Memoized like the compute path (see `cached_translation`): pipelines
    // routinely recompile the same stage bytecode under the same ABI.
    // The key is a SHA-256 digest streamed over the inputs (the ABI
    // serializations are small retained buffers fed in length-prefixed);
    // no concatenated copy of the shader bytes is built. See
    // `TranslationCache` in lib.rs for why digest keys replace the
    // former full-bytes `Vec<u8>` keys.
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(crate::translation_architecture_tag(architecture));
    hasher.update([0u8]);
    hasher.update((vertex.len() as u32).to_le_bytes());
    hasher.update(vertex);
    hasher.update((pixel.len() as u32).to_le_bytes());
    hasher.update(pixel);
    // Both stages still contribute a length-prefixed key, even when they
    // share the same immutable ABI. Keep scratch storage local for custom ABIs.
    let mut scratch = Vec::new();
    let vertex_key = if std::ptr::eq(vertex_abi, &*SYNTHETIC_ABI) {
        SYNTHETIC_KEY.as_slice()
    } else {
        push_graphics_abi_cache_key(vertex_abi, &mut scratch);
        &scratch
    };
    hasher.update((vertex_key.len() as u32).to_le_bytes());
    hasher.update(vertex_key);
    if std::ptr::eq(vertex_abi, pixel_abi) {
        hasher.update((vertex_key.len() as u32).to_le_bytes());
        hasher.update(vertex_key);
    } else {
        scratch.clear();
        push_graphics_abi_cache_key(pixel_abi, &mut scratch);
        hasher.update((scratch.len() as u32).to_le_bytes());
        hasher.update(&scratch);
    }
    match enabled_color_targets {
        None => hasher.update([0u8]),
        Some(mask) => {
            hasher.update([1u8]);
            hasher.update([mask]);
        }
    }
    push_translation_cache_env(&mut hasher);
    cached_translation(hasher.finalize().into(), || {
        compile_graphics_with_stage_abi_and_enabled_color_targets_uncached(
            architecture,
            vertex,
            pixel,
            vertex_abi,
            pixel_abi,
            enabled_color_targets,
        ).map(|linked| linked.reference)
    })
}

static SYNTHETIC_ABI: std::sync::LazyLock<GraphicsAbi> =
    std::sync::LazyLock::new(GraphicsAbi::synthetic);
static SYNTHETIC_KEY: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    let mut key = Vec::new();
    push_graphics_abi_cache_key(&SYNTHETIC_ABI, &mut key);
    key
});

/// Exact serialization of every ABI field, for the translation cache key:
/// two ABIs share a key iff they are equal.
fn push_graphics_abi_cache_key(abi: &GraphicsAbi, key: &mut Vec<u8>) {
    let len = |key: &mut Vec<u8>, n: usize| key.extend_from_slice(&(n as u32).to_le_bytes());
    len(key, abi.vertex_buffers.len());
    for buffer in &abi.vertex_buffers {
        key.push(buffer.slot);
        key.extend_from_slice(&buffer.stride.to_le_bytes());
        key.push(match buffer.step_rate {
            InputRate::PerVertex => 0,
            InputRate::PerInstance => 1,
        });
    }
    len(key, abi.vertex_attributes.len());
    for attribute in &abi.vertex_attributes {
        key.push(attribute.vgpr);
        key.push(attribute.buffer);
        key.extend_from_slice(&attribute.offset.to_le_bytes());
        key.push(match attribute.format {
            VertexFormat::Float32 => 0,
            VertexFormat::Float32x2 => 1,
            VertexFormat::Float32x3 => 2,
            VertexFormat::Float32x4 => 3,
            VertexFormat::Uint32 => 4,
            VertexFormat::Uint32x2 => 5,
            VertexFormat::Uint32x3 => 6,
            VertexFormat::Uint32x4 => 7,
            VertexFormat::Unorm8x4 => 8,
            VertexFormat::Uint8x4 => 9,
            VertexFormat::Snorm8x4 => 10,
            VertexFormat::Sint8x4 => 11,
        });
    }
    len(key, abi.constant_buffers.len());
    for buffer in &abi.constant_buffers {
        key.push(buffer.slot);
        key.extend_from_slice(&buffer.size.to_le_bytes());
    }
    len(key, abi.scalar_constants.len());
    for constant in &abi.scalar_constants {
        key.push(constant.sgpr);
        key.push(constant.slot);
        key.extend_from_slice(&constant.word.to_le_bytes());
    }
    len(key, abi.scalar_buffers.len());
    for buffer in &abi.scalar_buffers {
        key.push(buffer.sgpr);
        key.push(buffer.slot);
    }
    len(key, abi.indexed_cbvs.len());
    key.extend_from_slice(&abi.indexed_cbvs);
    len(key, abi.texture_bindings.len());
    for binding in &abi.texture_bindings {
        key.push(binding.resource);
        key.push(binding.sampler);
        key.push(binding.texture);
        key.push(binding.sampler_index);
    }
    len(key, abi.descriptor_origin_slots.len());
    for (sgpr, tag, slot) in &abi.descriptor_origin_slots {
        key.push(*sgpr);
        key.push(*tag);
        key.push(*slot);
    }
}

struct LinkedGraphics {
    reference: CompiledShader,
    vertex: StageIr,
    pixel: StageIr,
    flat_attributes: u16,
    split_attribute: Option<u8>,
}

fn compile_graphics_with_stage_abi_and_enabled_color_targets_uncached(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    vertex_abi: &GraphicsAbi,
    pixel_abi: &GraphicsAbi,
    enabled_color_targets: Option<u8>,
) -> Result<LinkedGraphics, CompileError> {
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
        // Native stages can exceed the synthetic fixture budget. Validate
        // their instruction boundaries and lift only the executable prefix.
        let stage_code = if !synthetic && bytes.len() > super::MAX_CODE_BYTES {
            super::decode_native_graphics(architecture, bytes)
                .map_err(|reason| CompileError::GraphicsAbi { reason })
        } else {
            decode_fixture(architecture, bytes).map(|decoded| (bytes, decoded.into()))
        };
        let result = stage_code.and_then(|(bytes, decoded)| {
            let lifted = lift(stage, &decoded, bytes.len(), abi, synthetic)?;
            Ok((decoded, lifted))
        });
        result.map_err(|error| CompileError::GraphicsStage {
            stage: stage.name(),
            error: Box::new(error),
        })
    };
    let (vertex_decoded, vertex) = compile_stage(Stage::Vertex, vertex, vertex_abi)?;
    let (pixel_decoded, mut pixel) = compile_stage(Stage::Pixel, pixel, pixel_abi)?;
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
            if color_mask & (color_mask.wrapping_add(1)) != 0 {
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
    // perspective correction. One Metal stage-in field carries one
    // qualifier, so an attribute read both ways cannot stay a single
    // field. Split it instead (duplicate the attribute at the vertex
    // stage with its original values, the native reference port shape): the
    // original PARAM field stays center-perspective for the p1/p2
    // reads, and a `<index>_flat` copy at the spare locn8 carries the
    // identical float4 with Metal `flat` for the P0 reads. Metal flat
    // interpolation yields the first vertex's value, matching the P0
    // first-vertex semantics the flat-only path already relies on, so
    // no value changes. Only one attribute may split — locn8 is the
    // single spare slot — so a second split attribute is refused
    // loudly rather than approximated. (No SPI/interp-mode record is
    // plumbed into this compiler: GraphicsAbi carries no such field,
    // so the read form in the pixel stream is the mode signal
    // available here.) With no split present nothing below runs and
    // the emitted shader is byte-identical to the historical form.
    let mut flat_attributes = 0u16;
    let mut perspective_attributes = 0u16;
    for node in pixel_decoded.iter() {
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
    let split_attributes = flat_attributes & perspective_attributes;
    let split_attribute: Option<u8> = if split_attributes == 0 {
        None
    } else if split_attributes.is_power_of_two() {
        Some(split_attributes.trailing_zeros() as u8)
    } else {
        return Err(CompileError::GraphicsLink {
            reason: "pixel attribute is read with both flat and perspective interpolation for multiple attributes; flat/perspective split lowering supports a single attribute",
        });
    };
    if let Some(split) = split_attribute {
        // The lifter cannot tell the two read forms apart (both push
        // `Op::Interpolate` at the P0-move / second-phase offset), so
        // re-derive each split attribute read's mode from the decoded
        // stream at the op's own offset: only a P0 move for this
        // attribute and component becomes `InterpolateFlat`; a
        // second-phase pair stays perspective. Any other producer (or
        // a missing offset) is refused rather than guessed.
        for (offset, op) in &mut pixel.values {
            let Op::Interpolate(attribute, component) = *op else {
                continue;
            };
            if attribute != split {
                continue;
            }
            let at_offset = offset.and_then(|offset| {
                // Both decoders return instructions in byte-offset order.
                pixel_decoded
                    .binary_search_by_key(&offset, |node| node.offset)
                    .ok()
                    .map(|index| pixel_decoded[index].instruction)
            });
            match at_offset {
                Some(Instruction::InterpolateMove {
                    parameter: 2,
                    attribute: move_attribute,
                    component: move_component,
                    ..
                }) if move_attribute == split && move_component == component => {
                    *op = Op::InterpolateFlat(attribute, component);
                }
                Some(Instruction::Interpolate {
                    phase: InterpolationPhase::Second,
                    attribute: pair_attribute,
                    component: pair_component,
                    ..
                }) if pair_attribute == split && pair_component == component => {}
                _ => {
                    return Err(CompileError::GraphicsLink {
                        reason: "split flat/perspective attribute read has no matching P0 move or interpolation pair at its offset",
                    });
                }
            }
        }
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

    let mut disassembly =
        String::with_capacity((vertex_decoded.len() + pixel_decoded.len()) * 40 + 16);
    for (name, instructions) in [("vertex", vertex_decoded), ("pixel", pixel_decoded)] {
        let _ = writeln!(disassembly, "{name}:");
        for instruction in instructions.iter() {
            let _ = writeln!(disassembly, "{instruction}");
        }
    }

    let mut ir = String::with_capacity((vertex.values.len() + pixel.values.len()) * 48 + 16);
    ir.push_str("vertex:\n");
    let mut msl = String::with_capacity((vertex.values.len() + pixel.values.len()) * 64 + 2048);
    msl.push_str("#include <metal_stdlib>\nusing namespace metal;\n\n");
    // One classification pass per stage replaces the per-helper scans.
    let vertex_flags = helper_flags(&vertex);
    let pixel_flags = helper_flags(&pixel);
    let packed_f16 = vertex_flags.packed_f16 || pixel_flags.packed_f16;
    let integer_to_half = vertex_flags.integer_to_half || pixel_flags.integer_to_half;
    let half_fract = vertex_flags.half_fract || pixel_flags.half_fract;
    let half_binary = vertex_flags.half_binary || pixel_flags.half_binary;
    if packed_f16 || integer_to_half || half_fract || half_binary {
        msl.push_str(super::F16_CLASSIFY_HELPERS);
        msl.push('\n');
    }
    if packed_f16 || half_binary {
        msl.push_str(super::F16_ARITHMETIC_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.half_ldexp || pixel_flags.half_ldexp {
        msl.push_str(super::F16_LDEXP_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.half_med3 || pixel_flags.half_med3 {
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
    if vertex_flags.half_conversion || pixel_flags.half_conversion {
        msl.push_str(super::F16_CONVERSION_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.half_rounding || pixel_flags.half_rounding {
        msl.push_str(super::F16_ROUNDING_HELPERS);
        msl.push('\n');
    }
    if half_fract {
        msl.push_str(super::F16_FRACT_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.f32_fract || pixel_flags.f32_fract {
        msl.push_str(super::F32_FRACT_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.float_int || pixel_flags.float_int {
        msl.push_str(super::FLOAT_INT_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.pkrtz || pixel_flags.pkrtz {
        msl.push_str(super::PKRTZ_HELPERS);
        msl.push('\n');
    }
    if vertex_flags.dots || pixel_flags.dots {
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
            // A split attribute's original field stays perspective; its
            // flat copy below (identical values, written by the vertex
            // stage) takes the flat qualifier at the spare locn8.
            let qualifier = if split_attribute == Some(index as u8) {
                "center_perspective"
            } else if flat_attributes & (1 << index) != 0 {
                "flat"
            } else {
                "center_perspective"
            };
            let _ = writeln!(
                msl,
                "    float4 parameter{index} [[user(locn{index}), {qualifier}]];"
            );
            if split_attribute == Some(index as u8) {
                let _ =
                    writeln!(msl, "    float4 parameter{index}_flat [[user(locn8), flat]];");
            }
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
            if split_attribute == Some(index as u8) {
                // Split copy: the same export values, so the flat
                // field's first-vertex value is the original P0 value.
                let flat_target = format!("param{index}_flat");
                let flat_field = format!("output.parameter{index}_flat");
                emit_export(parameter, &flat_target, &flat_field, &mut ir, &mut msl);
            }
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
    let reference = CompiledShader {
        disassembly: disassembly.into(),
        ir: ir.into(),
        msl: msl.into(),
        compute_output: None,
        used_sampler_slots,
    };
    Ok(LinkedGraphics { reference, vertex, pixel, flat_attributes, split_attribute })
}

/// Offset of `CB_SHADER_MASK` within a pixel stage's stage-data slice. The
/// slice starts at the end of the stage record (`record + 0x54` in the FSSM
/// payload); at `+0x138` sits `DB_SHADER_CONTROL` and at `+0x13c` the mask.
pub const PS_STAGE_DATA_CB_SHADER_MASK_OFFSET: usize = 0x13c;

/// A guest `CB_SHADER_MASK` dword decoded into this translator's vocabulary.
///
/// The dword carries one four-bit channel mask per logical MRT row (rows
/// 0-7, row 0 in the lowest nibble): a row with a nonzero nibble is an
/// enabled color target, and the set bits name the exported channels.
/// An all-zero dword is refused. A nonzero nibble below `0xf` enables its row (the same
/// nonzero test the reference consumer applies for routing) but is also
/// reported through `partial_channel_targets`: per-channel suppression is
/// recorded, never applied, because no Metal color-attachment write mask is
/// plumbed into this translator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CbShaderMask {
    /// The raw dword, as read from the captured stream.
    pub raw: u32,
    /// Channel nibble per logical MRT row 0-7 (bit `c` set: channel `c` of
    /// that row's export reaches its color buffer).
    pub channel_masks: [u8; 8],
    /// Bit N set when row N (MRT0-MRT7) has a nonzero nibble. This is the
    /// `enabled_color_targets` argument of
    /// [`compile_graphics_with_stage_abi_and_enabled_color_targets`].
    pub enabled_color_targets: u8,
    /// Bits of rows 0-7 whose nibble is nonzero but not `0xf`: the row is
    /// routed, but its missing channels are not suppressed anywhere.
    pub partial_channel_targets: u8,
}

impl CbShaderMask {
    /// Decode one captured `CB_SHADER_MASK` dword.
    pub fn decode(raw: u32) -> Result<Self, CompileError> {
        let mut channel_masks = [0u8; 8];
        for (row, nibble) in channel_masks.iter_mut().enumerate() {
            *nibble = ((raw >> (4 * row)) & 0xf) as u8;
        }
        let mut enabled_color_targets = 0u8;
        let mut partial_channel_targets = 0u8;
        for (row, &nibble) in channel_masks.iter().enumerate() {
            if nibble != 0 {
                enabled_color_targets |= 1 << row;
                if nibble != 0xf {
                    partial_channel_targets |= 1 << row;
                }
            }
        }
        if enabled_color_targets == 0 {
            return Err(CompileError::GraphicsLink {
                reason: "CB_SHADER_MASK is empty; sparse MRT routing is ambiguous",
            });
        }
        Ok(Self {
            raw,
            channel_masks,
            enabled_color_targets,
            partial_channel_targets,
        })
    }
}

/// Read `CB_SHADER_MASK` from a pixel stage-data slice (the bytes after the
/// stage record), at [`PS_STAGE_DATA_CB_SHADER_MASK_OFFSET`]. A slice too
/// short to hold the dword is refused; no other stage-data field is read.
pub fn cb_shader_mask_from_ps_stage_data(stage_data: &[u8]) -> Result<u32, CompileError> {
    let end = PS_STAGE_DATA_CB_SHADER_MASK_OFFSET + 4;
    let Some(bytes) = stage_data.get(PS_STAGE_DATA_CB_SHADER_MASK_OFFSET..end) else {
        return Err(CompileError::GraphicsLink {
            reason: "PS stage data is too short for CB_SHADER_MASK",
        });
    };
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("four-byte CB_SHADER_MASK slice"),
    ))
}

/// Translate a linked pipeline against a captured guest `CB_SHADER_MASK`
/// dword.
///
/// [`CbShaderMask::decode`] turns the dword's per-row channel nibbles into
/// the guest target-bit mask the caller-supplied variant already routes on:
/// present exports keep their guest target index, exports to disabled
/// targets are refused, and enabled targets without exports get no output.
/// Routing (direct guest indexing, never larp-style compact renumbering) is
/// therefore identical to `Some(decoded.enabled_color_targets)`; the only
/// additions are the decode refusals above and the record line prepended to
/// the IR. A partial channel nibble is logged by name
/// (`[PHOENIX-CB-SHADER-MASK-WARN]`) and recorded in that line, but channel
/// suppression itself is not applied at the Metal level: that needs a
/// color-attachment write mask in the backend, which is not plumbed here.
///
/// This function takes the dword itself; extracting it from a captured FSSM
/// payload (stage-data slice at `record + 0x54`, then
/// [`cb_shader_mask_from_ps_stage_data`]) is the loader census's job.
pub fn compile_graphics_with_stage_abi_and_cb_shader_mask(
    architecture: Architecture,
    vertex: &[u8],
    pixel: &[u8],
    vertex_abi: &GraphicsAbi,
    pixel_abi: &GraphicsAbi,
    cb_shader_mask: u32,
) -> Result<CompiledShader, CompileError> {
    let decoded = CbShaderMask::decode(cb_shader_mask)?;
    if decoded.partial_channel_targets != 0 {
        eprintln!(
            "[PHOENIX-CB-SHADER-MASK-WARN] raw=0x{:08x} partial_channel_targets=0b{:04b}: \
             per-channel CB_SHADER_MASK suppression is recorded in the IR but not applied \
             (no Metal color-attachment write mask is plumbed); row-enable routing is applied",
            decoded.raw, decoded.partial_channel_targets
        );
    }
    let mut compiled = compile_graphics_with_stage_abi_and_enabled_color_targets(
        architecture,
        vertex,
        pixel,
        vertex_abi,
        pixel_abi,
        Some(decoded.enabled_color_targets),
    )?;
    // Copy-on-write: the cached translation shares this `Arc`, and
    // this header line is per-call, so it must never reach the cache.
    compiled.ir = std::sync::Arc::from(format!(
        "; CB_SHADER_MASK raw=0x{:08x} enabled_targets=0b{:04b} \
         partial_channel_targets=0b{:04b} (row-enable routing applied; \
         per-channel suppression not applied)\n{}",
        decoded.raw,
        decoded.enabled_color_targets,
        decoded.partial_channel_targets,
        compiled.ir
    ));
    Ok(compiled)
}

#[cfg(test)]
mod sparse_mrt_tests {
    use crate::Architecture;

    use super::{
        CbShaderMask, CompileError, GraphicsAbi, PS_STAGE_DATA_CB_SHADER_MASK_OFFSET,
        cb_shader_mask_from_ps_stage_data, compile_graphics_with_stage_abi,
        compile_graphics_with_stage_abi_and_cb_shader_mask,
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
        assert!(wide.to_string().contains("disabled by CB_SHADER_MASK"), "{wide}");
    }

    fn compile_cb(
        pixel: &[u8],
        cb_shader_mask: u32,
    ) -> Result<crate::CompiledShader, CompileError> {
        let synthetic = GraphicsAbi::synthetic();
        compile_graphics_with_stage_abi_and_cb_shader_mask(
            Architecture::Gfx1030,
            &bytes(&VERTEX),
            pixel,
            &synthetic,
            &synthetic,
            cb_shader_mask,
        )
    }

    #[test]
    fn cb_shader_mask_nibbles_decode_to_guest_target_bits() {
        // Row 0 and row 2 export all four channels; the rest are disabled.
        let decoded = CbShaderMask::decode(0x0000_0f0f).expect("mrt0+mrt2 full channels");
        assert_eq!(decoded.raw, 0x0000_0f0f);
        assert_eq!(decoded.channel_masks, [0xf, 0, 0xf, 0, 0, 0, 0, 0]);
        assert_eq!(decoded.enabled_color_targets, 0b0101);
        assert_eq!(decoded.partial_channel_targets, 0);

        // A nonzero nibble below 0xf still enables its row, as a partial row.
        let partial = CbShaderMask::decode(0x0000_007f).expect("partial nibble decodes");
        assert_eq!(partial.channel_masks[1], 0x7);
        assert_eq!(partial.enabled_color_targets, 0b0011);
        assert_eq!(partial.partial_channel_targets, 0b0010);

        let high = CbShaderMask::decode(0x700f_000f).unwrap();
        assert_eq!(high.enabled_color_targets, 0x91);
        assert_eq!(high.partial_channel_targets, 0x80);

        let empty = CbShaderMask::decode(0).unwrap_err();
        assert!(
            empty.to_string().contains("CB_SHADER_MASK is empty"),
            "{empty}"
        );
    }

    #[test]
    fn cb_shader_mask_is_read_from_ps_stage_data_offset() {
        let mut stage_data = vec![0u8; PS_STAGE_DATA_CB_SHADER_MASK_OFFSET + 4];
        stage_data[PS_STAGE_DATA_CB_SHADER_MASK_OFFSET..]
            .copy_from_slice(&0x0000_0f0fu32.to_le_bytes());
        assert_eq!(
            cb_shader_mask_from_ps_stage_data(&stage_data).unwrap(),
            0x0000_0f0f
        );

        let short = &stage_data[..PS_STAGE_DATA_CB_SHADER_MASK_OFFSET];
        let error = cb_shader_mask_from_ps_stage_data(short).unwrap_err();
        assert!(
            error.to_string().contains("too short for CB_SHADER_MASK"),
            "{error}"
        );
    }

    #[test]
    fn cb_shader_mask_routes_sparse_mrt_identically_to_target_mask() {
        let mut sparse = MRT0.to_vec();
        sparse.extend_from_slice(&MRT2_DONE);
        let ps = pixel(&sparse);

        let via_cb =
            compile_cb(&ps, 0x0000_0f0f).expect("mrt0+mrt2 under CB mask 0x00000f0f compiles");
        let via_target_mask =
            compile(&ps, Some(0b101)).expect("mrt0+mrt2 under target mask 0b101 compiles");
        assert_eq!(via_cb.msl, via_target_mask.msl);
        assert!(
            via_cb.ir.contains(
                "; CB_SHADER_MASK raw=0x00000f0f enabled_targets=0b0101 \
                 partial_channel_targets=0b0000"
            ),
            "{}",
            via_cb.ir
        );
        // The IR differs from the target-mask entry point only by that record.
        assert!(
            via_cb.ir.ends_with(&*via_target_mask.ir),
            "{}",
            via_cb.ir
        );
    }

    #[test]
    fn cb_shader_mask_partial_channels_are_recorded_not_applied() {
        let mut sparse = MRT0.to_vec();
        sparse.extend_from_slice(&MRT2_DONE);
        // MRT0 exports RGB only (nibble 0x7); MRT2 exports all channels.
        let compiled = compile_cb(&pixel(&sparse), 0x0000_0f07)
            .expect("partial MRT0 nibble still routes both rows");
        assert!(
            compiled.ir.contains("partial_channel_targets=0b0001"),
            "{}",
            compiled.ir
        );
        assert!(
            compiled.ir.contains("per-channel suppression not applied"),
            "{}",
            compiled.ir
        );
        // Row routing is applied; no float4 channel is dropped from either
        // export, because channel suppression is not applied anywhere.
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
    }

    #[test]
    fn cb_shader_mask_entry_refuses_disabled_rows_even_with_high_targets() {
        let mut sparse = MRT0.to_vec();
        sparse.extend_from_slice(&MRT2_DONE);
        let ps = pixel(&sparse);

        // Only MRT0 is enabled, but the pixel stage also exports MRT2.
        let disabled = compile_cb(&ps, 0x0000_000f).unwrap_err();
        assert!(
            disabled.to_string().contains("disabled by CB_SHADER_MASK"),
            "{disabled}"
        );

        let high = compile_cb(&ps, 0x000f_000f).unwrap_err();
        assert!(high.to_string().contains("disabled by CB_SHADER_MASK"), "{high}");

        let empty = compile_cb(&ps, 0).unwrap_err();
        assert!(
            empty.to_string().contains("CB_SHADER_MASK is empty"),
            "{empty}"
        );
    }
}

#[cfg(test)]
mod flat_perspective_split_tests {
    use super::{CompileError, GraphicsAbi, compile_graphics_with_stage_abi};
    use crate::Architecture;

    // EXP encodings: target index in bits 4.., enable 0xf, DONE bit 11,
    // VM bit 12. POS0 = target 12 + DONE; PARAMn = target 32 + n;
    // MRT0 DONE+VM = target 0 + DONE + VM.
    const END: u32 = 0xbf81_0000;
    const POS0: [u32; 2] = [0xf800_08cf, 0x0302_0100];
    const PARAM0: [u32; 2] = [0xf800_020f, 0x0706_0504];
    const PARAM1: [u32; 2] = [0xf800_021f, 0x0706_0504];
    const MRT0_DONE: u32 = 0xf800_180f;

    // v_interp_mov_f32 forms: base | dst<<18 | attr<<10 | comp<<8 | coord,
    // with the P0 selector base 0xc802_0000 (flat read, coord field 2),
    // the p1 base 0xc800_0000 (coord 0) and the p2 base 0xc801_0000
    // (coord 1).
    const fn interp_move(dst: u32, attr: u32) -> u32 {
        0xc802_0000 | dst << 18 | attr << 10 | 2
    }
    const fn interp_p1(dst: u32, attr: u32) -> u32 {
        0xc800_0000 | dst << 18 | attr << 10
    }
    const fn interp_p2(dst: u32, attr: u32) -> u32 {
        0xc801_0000 | dst << 18 | attr << 10 | 1
    }

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn vertex(params: &[u32]) -> Vec<u8> {
        let mut words = POS0.to_vec();
        words.extend_from_slice(params);
        words.push(END);
        bytes(&words)
    }

    fn pixel(body: &[u32], sources: u32) -> Vec<u8> {
        let mut words = body.to_vec();
        words.push(MRT0_DONE);
        words.push(sources);
        words.push(END);
        bytes(&words)
    }

    fn compile(
        vertex: &[u8],
        pixel: &[u8],
    ) -> Result<crate::CompiledShader, CompileError> {
        let synthetic = GraphicsAbi::synthetic();
        compile_graphics_with_stage_abi(
            Architecture::Gfx1030,
            vertex,
            pixel,
            &synthetic,
            &synthetic,
        )
    }

    #[test]
    fn attribute_read_flat_and_perspective_splits_into_two_fields() {
        // PARAM0 read flat into v8 (P0 move) and with perspective into
        // v9 (p1/p2 pair); both feed the single MRT0 export.
        let ps = pixel(
            &[interp_move(8, 0), interp_p1(9, 0), interp_p2(9, 0)],
            0x0809_0908,
        );
        let compiled = compile(&vertex(&PARAM0), &ps).expect("split shader compiles");
        assert!(
            compiled
                .msl
                .contains("float4 parameter0 [[user(locn0), center_perspective]]"),
            "{}",
            compiled.msl
        );
        assert!(
            compiled
                .msl
                .contains("float4 parameter0_flat [[user(locn8), flat]]"),
            "{}",
            compiled.msl
        );
        assert!(compiled.msl.contains("input.parameter0[0]"), "{}", compiled.msl);
        assert!(
            compiled.msl.contains("input.parameter0_flat[0]"),
            "{}",
            compiled.msl
        );
        // The vertex stage writes the identical values to both fields.
        let perspective = compiled
            .msl
            .lines()
            .find(|line| line.contains("output.parameter0 ="))
            .expect("perspective field written");
        let flat = compiled
            .msl
            .lines()
            .find(|line| line.contains("output.parameter0_flat ="))
            .expect("flat field written");
        assert_eq!(
            perspective.split('=').nth(1),
            flat.split('=').nth(1),
            "split copies carry identical values"
        );
        assert!(
            compiled.ir.contains("interpolate.flat.f32 attr0[0]"),
            "{}",
            compiled.ir
        );
        assert!(
            compiled
                .ir
                .contains("interpolate.center_perspective.f32 attr0[0]"),
            "{}",
            compiled.ir
        );
        assert!(compiled.ir.contains("export.f32x4 param0_flat,"), "{}", compiled.ir);
    }

    #[test]
    fn flat_only_and_perspective_only_outputs_are_unchanged() {
        let flat_only = pixel(&[interp_move(8, 0)], 0x0808_0808);
        let compiled = compile(&vertex(&PARAM0), &flat_only).expect("flat-only compiles");
        assert!(
            compiled
                .msl
                .contains("float4 parameter0 [[user(locn0), flat]]"),
            "{}",
            compiled.msl
        );
        assert!(!compiled.msl.contains("_flat"), "{}", compiled.msl);
        assert!(!compiled.msl.contains("locn8"), "{}", compiled.msl);
        assert!(compiled.msl.contains("input.parameter0[0]"), "{}", compiled.msl);

        let perspective_only = pixel(&[interp_p1(9, 0), interp_p2(9, 0)], 0x0909_0909);
        let compiled =
            compile(&vertex(&PARAM0), &perspective_only).expect("perspective-only compiles");
        assert!(
            compiled
                .msl
                .contains("float4 parameter0 [[user(locn0), center_perspective]]"),
            "{}",
            compiled.msl
        );
        assert!(!compiled.msl.contains("_flat"), "{}", compiled.msl);
        assert!(!compiled.msl.contains("locn8"), "{}", compiled.msl);
        assert!(compiled.msl.contains("input.parameter0[0]"), "{}", compiled.msl);
    }

    #[test]
    fn two_split_attributes_are_refused_loudly() {
        // PARAM0 and PARAM1 are each read both flat and perspective.
        let ps = pixel(
            &[
                interp_move(8, 0),
                interp_move(10, 1),
                interp_p1(9, 0),
                interp_p2(9, 0),
                interp_p1(11, 1),
                interp_p2(11, 1),
            ],
            0x0b0a_0908,
        );
        let mut params = PARAM0.to_vec();
        params.extend_from_slice(&PARAM1);
        let error = compile(&vertex(&params), &ps).unwrap_err();
        assert!(
            matches!(error, CompileError::GraphicsLink { .. }),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("both flat and perspective interpolation for multiple attributes"),
            "{error}"
        );
    }
}
