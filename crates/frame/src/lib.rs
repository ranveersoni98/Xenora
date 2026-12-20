// SPDX-License-Identifier: GPL-3.0-or-later

//! Backend-independent description of Xenora's synthetic frame pipeline, and
//! its software reference renderer.
//!
//! The pipeline is shaped like Direct3D 12 (heaps, views, pipeline states,
//! command lists) but it is synthetic. Its shaders are the fixed programs
//! documented on [`Program`], authored for Xenora; they are not translated
//! console shaders and nothing here establishes Xbox behaviour. The loader
//! plans a guest command list into a sequence of [`Op`]s and a
//! [`FrameBackend`] executes them: [`SoftwareBackend`] in this crate is the
//! reference, and `xenora-metal` provides the native implementation.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

mod formats;
mod reference;
mod sampling;

pub use reference::SoftwareBackend;
pub use xenora_texture::{AddressMode, BorderColor, FilterMode, SamplerDesc};

/// Largest render-target width.
pub const MAX_RENDER_WIDTH: u32 = 1920;
/// Largest render-target height.
pub const MAX_RENDER_HEIGHT: u32 = 1080;
/// Largest texture width or height.
pub const MAX_TEXTURE_DIMENSION: u32 = 2048;
/// Alignment of a constant buffer view offset and size, in bytes.
pub const CONSTANT_BUFFER_ALIGNMENT: u32 = 256;
/// Largest constant buffer view.
pub const MAX_CONSTANT_BUFFER_BYTES: u32 = 4096;
/// Smallest vertex stride: a `float4` position and a `float4` attribute.
pub const MIN_VERTEX_STRIDE: u32 = 32;
/// Largest vertex stride.
pub const MAX_VERTEX_STRIDE: u32 = 2048;
/// Most vertices or indices one draw may fetch.
pub const MAX_DRAW_ELEMENTS: u32 = 1 << 18;
/// Most instances one draw may emit.
pub const MAX_DRAW_INSTANCES: u32 = 4096;
/// Most draws one render pass may hold.
pub const MAX_PASS_DRAWS: usize = 256;
/// Fragments one software reference submission may shade.
pub const MAX_REFERENCE_FRAGMENTS: u64 = 64 << 20;

/// A texel format of the frame pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// `DXGI_FORMAT_R8G8B8A8_UNORM`.
    Rgba8Unorm,
    /// `DXGI_FORMAT_B8G8R8A8_UNORM`.
    Bgra8Unorm,
    /// `DXGI_FORMAT_A8_UNORM`: one alpha byte per texel, sampled as
    /// `(0, 0, 0, a)`.
    A8Unorm,
    /// `DXGI_FORMAT_R16G16B16A16_FLOAT`.
    Rgba16Float,
    /// `DXGI_FORMAT_D32_FLOAT`.
    D32Float,
    /// `DXGI_FORMAT_D24_UNORM_S8_UINT`. Apple GPUs have no 24-bit depth
    /// format, so both backends keep the depth as `float` and convert to the
    /// 24-bit layout only when the texture is read back.
    D24UnormS8Uint,
    /// `DXGI_FORMAT_D32_FLOAT_S8X24_UINT`: 32-bit float depth with an
    /// 8-bit stencil byte at texel byte 4 (eight bytes per texel). The
    /// Metal equivalent is `MTLPixelFormat::Depth32Float_Stencil8`.
    D32FloatS8X24Uint,
}

impl Format {
    /// The format a DXGI code names, if the pipeline supports it.
    pub const fn from_dxgi(value: u32) -> Option<Self> {
        match value {
            10 => Some(Self::Rgba16Float),
            20 => Some(Self::D32FloatS8X24Uint),
            28 => Some(Self::Rgba8Unorm),
            65 => Some(Self::A8Unorm),
            40 => Some(Self::D32Float),
            45 => Some(Self::D24UnormS8Uint),
            87 => Some(Self::Bgra8Unorm),
            _ => None,
        }
    }

    /// The DXGI code of the format.
    pub const fn dxgi(self) -> u32 {
        match self {
            Self::Rgba16Float => 10,
            Self::D32FloatS8X24Uint => 20,
            Self::Rgba8Unorm => 28,
            Self::A8Unorm => 65,
            Self::D32Float => 40,
            Self::D24UnormS8Uint => 45,
            Self::Bgra8Unorm => 87,
        }
    }

    /// Bytes of one texel as a readback or upload lays it out.
    pub const fn bytes_per_texel(self) -> usize {
        match self {
            Self::A8Unorm => 1,
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::D32Float | Self::D24UnormS8Uint => 4,
            // `D32_FLOAT_S8X24_UINT` is an eight-byte texel: the stencil
            // byte sits at offset 4 beside the 32 depth bits and padding.
            Self::Rgba16Float | Self::D32FloatS8X24Uint => 8,
        }
    }

    /// Whether the format is a depth format.
    pub const fn is_depth(self) -> bool {
        matches!(
            self,
            Self::D32Float | Self::D24UnormS8Uint | Self::D32FloatS8X24Uint
        )
    }

    /// Whether the format carries a stencil plane.
    pub const fn has_stencil(self) -> bool {
        matches!(self, Self::D24UnormS8Uint | Self::D32FloatS8X24Uint)
    }
}

/// A single-slice two-dimensional texture with a mip chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureDesc {
    /// Width of level 0 in texels.
    pub width: u32,
    /// Height of level 0 in texels.
    pub height: u32,
    /// Levels, from 1 to the full chain down to one texel.
    pub mip_levels: u32,
    /// Texel format.
    pub format: Format,
    /// Whether level 0 may be bound as a render target.
    pub render_target: bool,
    /// Whether the texture may be bound as a depth-stencil target. Depth
    /// formats require it and have one level.
    pub depth_stencil: bool,
}

impl TextureDesc {
    /// Check the extent and the level count against the pipeline limits. A
    /// render target is also bounded by [`MAX_RENDER_WIDTH`] and
    /// [`MAX_RENDER_HEIGHT`].
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::Invalid`] for an empty or oversized extent, or a
    /// level count outside the chain of that extent.
    pub fn validate(&self) -> Result<(), FrameError> {
        if self.depth_stencil != self.format.is_depth()
            || (self.depth_stencil && (self.render_target || self.mip_levels != 1))
        {
            return Err(FrameError::Invalid("texture usage of the format"));
        }
        let (max_width, max_height) = if self.render_target || self.depth_stencil {
            (MAX_RENDER_WIDTH, MAX_RENDER_HEIGHT)
        } else {
            (MAX_TEXTURE_DIMENSION, MAX_TEXTURE_DIMENSION)
        };
        if self.width == 0 || self.height == 0 || self.width > max_width || self.height > max_height
        {
            return Err(FrameError::Invalid("texture extent"));
        }
        if self.mip_levels == 0 || self.mip_levels > Self::full_chain(self.width, self.height) {
            return Err(FrameError::Invalid("mip levels"));
        }
        Ok(())
    }

    /// Levels of the full mip chain of an extent.
    pub const fn full_chain(width: u32, height: u32) -> u32 {
        let larger = if width > height { width } else { height };
        u32::BITS - larger.leading_zeros()
    }

    /// Width and height of `level`; each halves, rounding down, to at least
    /// one texel.
    pub fn level_extent(&self, level: u32) -> (u32, u32) {
        let halve = |size: u32| size.checked_shr(level).unwrap_or(0).max(1);
        (halve(self.width), halve(self.height))
    }

    /// Bytes of one tightly packed row of `level`.
    pub fn row_bytes(&self, level: u32) -> usize {
        self.level_extent(level).0 as usize * self.format.bytes_per_texel()
    }

    /// Bytes of the tightly packed `level`.
    pub fn level_bytes(&self, level: u32) -> usize {
        self.row_bytes(level) * self.level_extent(level).1 as usize
    }

    /// Bytes of every level together.
    pub fn byte_len(&self) -> usize {
        (0..self.mip_levels)
            .map(|level| self.level_bytes(level))
            .sum()
    }
}

/// A rectangle of texels in one mip level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    /// Mip level.
    pub level: u32,
    /// First column.
    pub x: u32,
    /// First row.
    pub y: u32,
    /// Columns.
    pub width: u32,
    /// Rows.
    pub height: u32,
}

impl Region {
    /// The whole of `level` of a texture.
    pub fn whole(desc: &TextureDesc, level: u32) -> Self {
        let (width, height) = desc.level_extent(level);
        Self {
            level,
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Whether the rectangle is non-empty and inside its level of `desc`.
    pub fn fits(&self, desc: &TextureDesc) -> bool {
        if self.level >= desc.mip_levels {
            return false;
        }
        let (width, height) = desc.level_extent(self.level);
        let inside = |start: u32, length: u32, limit: u32| {
            length > 0 && start.checked_add(length).is_some_and(|end| end <= limit)
        };
        inside(self.x, self.width, width) && inside(self.y, self.height, height)
    }
}

/// The levels of a texture a draw samples, as a shader resource view names
/// them. Level 0 of the view is `first_level` of the texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBinding {
    /// Texture.
    pub id: u64,
    /// Most detailed level.
    pub first_level: u32,
    /// Levels in the view.
    pub levels: u32,
}

/// The viewport of a draw, as in `D3D12_VIEWPORT`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    /// Left edge in pixels.
    pub x: f32,
    /// Top edge in pixels.
    pub y: f32,
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
    /// Depth that clip-space zero maps to.
    pub min_depth: f32,
    /// Depth that clip-space one maps to.
    pub max_depth: f32,
}

impl Viewport {
    /// Check that the viewport is finite, non-empty and bounded.
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::Invalid`] otherwise.
    pub fn validate(&self) -> Result<(), FrameError> {
        let values = [
            self.x,
            self.y,
            self.width,
            self.height,
            self.min_depth,
            self.max_depth,
        ];
        if values.iter().any(|value| !value.is_finite())
            || self.x.abs() > 16384.0
            || self.y.abs() > 16384.0
            || !(self.width > 0.0 && self.width <= 16384.0)
            || !(self.height > 0.0 && self.height <= 16384.0)
            || !(0.0..=1.0).contains(&self.min_depth)
            || !(0.0..=1.0).contains(&self.max_depth)
            || self.min_depth > self.max_depth
        {
            return Err(FrameError::Invalid("viewport"));
        }
        Ok(())
    }
}

/// A scissor rectangle in pixels; right and bottom are exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scissor {
    /// First column.
    pub left: i32,
    /// First row.
    pub top: i32,
    /// One past the last column.
    pub right: i32,
    /// One past the last row.
    pub bottom: i32,
}

/// An immutable snapshot of a byte range of a guest buffer.
#[derive(Clone, Debug)]
pub struct BufferSlice {
    /// Identity and content version of a buffer whose bytes only the runtime
    /// writes, so that a backend may keep a native copy. `None` for a
    /// snapshot of guest-writable memory.
    pub cache_key: Option<(u64, u64)>,
    /// The bytes of the buffer, or of the snapshot.
    pub bytes: Arc<Vec<u8>>,
    /// Start of the range inside `bytes`.
    pub offset: usize,
    /// Length of the range.
    pub len: usize,
}

impl BufferSlice {
    /// A snapshot that owns exactly its range.
    pub fn snapshot(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        Self {
            cache_key: None,
            bytes: Arc::new(bytes),
            offset: 0,
            len,
        }
    }

    /// The bytes of the range.
    ///
    /// # Panics
    ///
    /// Panics if the range lies outside the buffer; the planner and
    /// [`validate_op`] reject that first.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.offset..self.offset + self.len]
    }

    fn in_bounds(&self) -> bool {
        self.offset
            .checked_add(self.len)
            .is_some_and(|end| end <= self.bytes.len())
    }
}

/// A vertex stream: records of `stride` bytes.
#[derive(Clone, Debug)]
pub struct VertexStream {
    /// The bytes of the stream, starting at the first record.
    pub data: BufferSlice,
    /// Bytes from one record to the next.
    pub stride: u32,
}

impl VertexStream {
    /// Whether record `index` lies wholly inside the stream. A record is the
    /// first [`MIN_VERTEX_STRIDE`] bytes of its stride.
    pub fn holds(&self, index: u64) -> bool {
        index
            .checked_mul(u64::from(self.stride))
            .and_then(|start| start.checked_add(u64::from(MIN_VERTEX_STRIDE)))
            .is_some_and(|end| end <= self.data.len as u64)
    }
}

/// The vertices a draw assembles into triangles.
#[derive(Clone, Debug)]
pub enum Elements {
    /// Consecutive vertices.
    Range {
        /// First vertex.
        first: u32,
        /// Number of vertices.
        count: u32,
    },
    /// Indexed vertices.
    Indexed {
        /// The indices, already narrowed to the draw's range.
        indices: Arc<Vec<u32>>,
        /// Value added to every index.
        base_vertex: i32,
    },
}

impl Elements {
    /// Number of vertices the draw assembles.
    pub fn count(&self) -> u32 {
        match self {
            Self::Range { count, .. } => *count,
            Self::Indexed { indices, .. } => u32::try_from(indices.len()).unwrap_or(u32::MAX),
        }
    }

    /// The vertex number of element `position`, if it is not negative.
    pub fn vertex(&self, position: u32) -> Option<u64> {
        match self {
            Self::Range { first, .. } => Some(u64::from(*first) + u64::from(position)),
            Self::Indexed {
                indices,
                base_vertex,
            } => {
                let index = i64::from(*indices.get(position as usize)?);
                u64::try_from(index + i64::from(*base_vertex)).ok()
            }
        }
    }
}

/// The fixed programs of the pipeline.
///
/// Every program reads a vertex stream of `{float4 position, float4
/// attribute}` records, an optional instance stream of `{float4 offset and
/// scale, float4 tint}` records, and two constant buffers. Vertex constants
/// (b0): four `float4` rows of the matrix at byte 0, a `float4` instance step
/// at byte 64 and four rows of a light matrix at byte 80. Pixel constants
/// (b1): `float4 tint` at byte 0 and `float4 sampling` at byte 16.
///
/// For instance `i` (`SV_InstanceID`) with record `r` (offset zero, scale one
/// and white tint without a stream) and vertex position `p`, the local
/// position is `(p.xyz * r.w + r.xyz + i * step.xyz, p.w)`; the clip and
/// light positions are the dot products of the matrix rows with it. Every
/// program multiplies its result by the instance tint and the pixel tint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Program {
    /// The pixel is the interpolated attribute multiplied by the tint.
    Color,
    /// The pixel is texture t0 sampled with sampler s0 at the attribute's
    /// `xy`, multiplied by the tint. A non-negative `sampling.x` is an
    /// explicit level of detail (`SampleLevel`); a negative one selects the
    /// implicit level from the screen-space derivatives (`Sample`).
    Textured,
    /// As [`Self::Textured`], then shadowed against depth texture t1: the
    /// light-space position `l` (the vertex constants' light matrix applied
    /// to the vertex) is divided by `l.w`, and when its texel of t1 holds a
    /// depth less than `l.z - sampling.y`, the colour is multiplied by
    /// `sampling.z`. Positions outside the light's view are lit.
    Shadowed,
}

/// A `D3D12_COMPARISON_FUNC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompareFunction {
    /// Never passes.
    Never,
    /// Passes when the new depth is less.
    Less,
    /// Passes when the depths are equal.
    Equal,
    /// Passes when the new depth is less or equal.
    LessEqual,
    /// Passes when the new depth is greater.
    Greater,
    /// Passes when the depths differ.
    NotEqual,
    /// Passes when the new depth is greater or equal.
    GreaterEqual,
    /// Always passes.
    Always,
}

impl CompareFunction {
    /// The function a D3D12 code names.
    pub const fn from_d3d12(value: u32) -> Option<Self> {
        Some(match value {
            1 => Self::Never,
            2 => Self::Less,
            3 => Self::Equal,
            4 => Self::LessEqual,
            5 => Self::Greater,
            6 => Self::NotEqual,
            7 => Self::GreaterEqual,
            8 => Self::Always,
            _ => return None,
        })
    }

    /// Whether `new` passes against `held`.
    pub fn passes(self, new: f32, held: f32) -> bool {
        match self {
            Self::Never => false,
            Self::Less => new < held,
            Self::Equal => new == held,
            Self::LessEqual => new <= held,
            Self::Greater => new > held,
            Self::NotEqual => new != held,
            Self::GreaterEqual => new >= held,
            Self::Always => true,
        }
    }
}

/// What the stencil plane does, a bounded subset of the D3D12 stencil state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StencilMode {
    /// The stencil plane is ignored.
    Disabled,
    /// A pixel that passes the depth test replaces the stencil value with the
    /// reference.
    Replace,
    /// A pixel passes only where the stencil value equals the reference; the
    /// plane is unchanged.
    TestEqual,
}

/// Depth and stencil state of a pipeline that has a depth target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepthState {
    /// Format of the depth target.
    pub format: Format,
    /// Whether the depth test runs.
    pub test: bool,
    /// Whether passing pixels write their depth. Requires the test.
    pub write: bool,
    /// The comparison.
    pub compare: CompareFunction,
    /// The stencil behaviour; needs a stencil plane unless disabled.
    pub stencil: StencilMode,
}

/// Which faces a pipeline discards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CullMode {
    /// None.
    None,
    /// Front faces.
    Front,
    /// Back faces.
    Back,
}

/// Everything a backend compiles into one pipeline state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineDesc {
    /// The program.
    pub program: Program,
    /// Format of the colour target; `None` renders depth only.
    pub color_format: Option<Format>,
    /// Depth and stencil state; `None` when no depth target is bound.
    pub depth: Option<DepthState>,
    /// Face culling.
    pub cull: CullMode,
    /// Whether counter-clockwise triangles on screen face front.
    pub front_counter_clockwise: bool,
}

impl PipelineDesc {
    /// A pipeline of `program` into one colour target, without depth or
    /// culling.
    pub const fn color(program: Program, format: Format) -> Self {
        Self {
            program,
            color_format: Some(format),
            depth: None,
            cull: CullMode::None,
            front_counter_clockwise: false,
        }
    }

    /// Check that the targets and states agree.
    ///
    /// # Errors
    ///
    /// Returns [`FrameError::Invalid`] otherwise.
    pub fn validate(&self) -> Result<(), FrameError> {
        if self.color_format.is_some_and(Format::is_depth) {
            return Err(FrameError::Invalid("depth format as a colour target"));
        }
        if self.color_format.is_none() && (self.depth.is_none() || self.program != Program::Color) {
            return Err(FrameError::Invalid("pipeline without a colour target"));
        }
        if let Some(depth) = self.depth
            && (!depth.format.is_depth()
                || (depth.write && !depth.test)
                || (depth.stencil != StencilMode::Disabled && !depth.format.has_stencil()))
        {
            return Err(FrameError::Invalid("depth-stencil state"));
        }
        Ok(())
    }
}

/// One draw of a triangle list.
#[derive(Clone, Debug)]
pub struct Draw {
    /// Pipeline state.
    pub pipeline: PipelineDesc,
    /// Viewport.
    pub viewport: Viewport,
    /// Scissor rectangle, when one is set.
    pub scissor: Option<Scissor>,
    /// Vertex stream.
    pub vertices: VertexStream,
    /// Assembled vertices; a trailing partial triangle is discarded.
    pub elements: Elements,
    /// Vertex constant buffer (b0).
    pub vertex_constants: BufferSlice,
    /// Pixel constant buffer (b1).
    pub pixel_constants: BufferSlice,
    /// Texture t0, for the programs that sample one.
    pub texture: Option<TextureBinding>,
    /// Sampler s0, for the programs that sample.
    pub sampler: Option<SamplerDesc>,
    /// Depth texture t1 of the shadowed program.
    pub occluders: Option<TextureBinding>,
    /// Per-instance records `{float4 offset and scale, float4 tint}`.
    pub instances: Option<VertexStream>,
    /// Instances, from 1.
    pub instance_count: u32,
    /// First record of the instance stream. `SV_InstanceID` still starts at
    /// zero, as in Direct3D.
    pub start_instance: u32,
    /// Stencil reference value.
    pub stencil_reference: u8,
}

/// One step of a submission. Ops execute in order.
#[derive(Clone, Debug)]
pub enum Op {
    /// Replace a rectangle of one level with tightly packed rows.
    UploadTexture {
        /// Texture.
        id: u64,
        /// Rectangle.
        region: Region,
        /// Texels.
        bytes: Arc<Vec<u8>>,
    },
    /// Fill level 0 of a render target with one colour.
    ClearColor {
        /// Texture.
        id: u64,
        /// Linear colour.
        color: [f32; 4],
    },
    /// Fill the planes of a depth-stencil target that are given.
    ClearDepthStencil {
        /// Texture.
        id: u64,
        /// Depth value in `[0, 1]`.
        depth: Option<f32>,
        /// Stencil value.
        stencil: Option<u8>,
    },
    /// Draw into targets, preserving what they held. At least one is given.
    RenderPass {
        /// Colour target.
        color: Option<u64>,
        /// Depth-stencil target.
        depth: Option<u64>,
        /// Draws in order.
        draws: Vec<Draw>,
    },
    /// Copy a whole level of a texture out, tightly packed. Each such op
    /// appends one entry to the submission's results.
    ReadTexture {
        /// Texture.
        id: u64,
        /// Mip level.
        level: u32,
    },
}

/// Why a frame operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A description or argument outside the supported subset.
    Invalid(&'static str),
    /// A range outside its buffer, texture or limit.
    OutOfRange(&'static str),
    /// A backend failure.
    Backend(String),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(what) => write!(f, "unsupported frame operation: {what}"),
            Self::OutOfRange(what) => write!(f, "frame operation out of range: {what}"),
            Self::Backend(message) => write!(f, "frame backend error: {message}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Which implementation executes the ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// The software reference.
    SoftwareReference,
    /// Native Metal.
    MetalNative,
}

/// Pipeline-state cache counters of a backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineCacheStats {
    /// Draws that found their pipeline state.
    pub hits: u64,
    /// Pipeline states built.
    pub misses: u64,
}

/// The tightly packed texels one [`Op::ReadTexture`] produced. A native
/// backend may expose its own shared staging memory here.
pub type Readback = Box<dyn AsRef<[u8]> + Send>;

/// A submitted sequence of ops.
pub trait Submission: Send {
    /// Wait at most `timeout` for the submission. `Ok(None)` means it is
    /// still running. The results of its [`Op::ReadTexture`] ops are returned
    /// once, in order.
    ///
    /// # Errors
    ///
    /// Returns the execution failure, or an error if the results were already
    /// taken.
    fn wait(&mut self, timeout: Duration) -> Result<Option<Vec<Readback>>, FrameError>;
}

/// An implementation of the pipeline that owns the texture contents.
pub trait FrameBackend: Send {
    /// Which implementation this is.
    fn kind(&self) -> BackendKind;

    /// Create a texture whose texels are all zero.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid description, a reused identity or a
    /// device failure.
    fn create_texture(&mut self, id: u64, desc: TextureDesc) -> Result<(), FrameError>;

    /// Release a texture. Submissions already made keep their own reference.
    fn destroy_texture(&mut self, id: u64);

    /// Give backends an opportunity to compile a validated pipeline at creation.
    ///
    /// # Errors
    ///
    /// Returns a native compilation error if eager preparation is enabled.
    fn prepare_pipeline(&mut self, _desc: PipelineDesc) -> Result<(), FrameError> {
        Ok(())
    }

    /// Execute `ops` after every earlier submission. Nothing executes if the
    /// ops do not validate.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid op or a device failure.
    fn submit(&mut self, ops: &[Op]) -> Result<Box<dyn Submission>, FrameError>;

    /// Pipeline-state cache counters.
    fn pipeline_cache(&self) -> PipelineCacheStats;
}

/// Check one op against the descriptions of the textures it names, so that
/// every backend refuses the same inputs before executing anything.
///
/// # Errors
///
/// Returns an error for an unknown texture, a wrong length or format, or a
/// draw that reads outside its streams or constant buffers.
pub fn validate_op(
    op: &Op,
    texture: impl Fn(u64) -> Option<TextureDesc>,
) -> Result<(), FrameError> {
    let named = |id| texture(id).ok_or(FrameError::Invalid("unknown texture"));
    match op {
        Op::UploadTexture { id, region, bytes } => {
            let desc = named(*id)?;
            if desc.depth_stencil {
                return Err(FrameError::Invalid("upload into a depth texture"));
            }
            if !region.fits(&desc) {
                return Err(FrameError::OutOfRange("texture upload region"));
            }
            let length =
                region.width as usize * region.height as usize * desc.format.bytes_per_texel();
            if bytes.len() != length {
                return Err(FrameError::OutOfRange("texture upload length"));
            }
        }
        Op::ClearColor { id, color } => {
            if !named(*id)?.render_target {
                return Err(FrameError::Invalid("clear of a non-render-target"));
            }
            if color.iter().any(|value| !value.is_finite()) {
                return Err(FrameError::Invalid("clear colour"));
            }
        }
        Op::ClearDepthStencil { id, depth, stencil } => {
            let desc = named(*id)?;
            if !desc.depth_stencil
                || (depth.is_none() && stencil.is_none())
                || (stencil.is_some() && !desc.format.has_stencil())
                || depth.is_some_and(|value| !(0.0..=1.0).contains(&value))
            {
                return Err(FrameError::Invalid("depth-stencil clear"));
            }
        }
        Op::RenderPass {
            color,
            depth,
            draws,
        } => {
            let color_desc = color.map(&named).transpose()?;
            let depth_desc = depth.map(&named).transpose()?;
            if color_desc.is_none() && depth_desc.is_none() {
                return Err(FrameError::Invalid("pass without a target"));
            }
            if color_desc.is_some_and(|desc| !desc.render_target)
                || depth_desc.is_some_and(|desc| !desc.depth_stencil)
            {
                return Err(FrameError::Invalid("draw into a non-target"));
            }
            if let (Some(color), Some(depth)) = (color_desc, depth_desc)
                && (color.width, color.height) != (depth.width, depth.height)
            {
                return Err(FrameError::Invalid("targets of different extents"));
            }
            if draws.is_empty() || draws.len() > MAX_PASS_DRAWS {
                return Err(FrameError::OutOfRange("draws in a pass"));
            }
            for draw in draws {
                if draw.pipeline.color_format != color_desc.map(|desc| desc.format)
                    || draw.pipeline.depth.map(|state| state.format)
                        != depth_desc.map(|desc| desc.format)
                {
                    return Err(FrameError::Invalid("pipeline formats differ from targets"));
                }
                validate_draw(draw)?;
                let bound = [(draw.texture, false), (draw.occluders, true)];
                for (binding, occluder) in bound {
                    let Some(binding) = binding else { continue };
                    if Some(binding.id) == *color || Some(binding.id) == *depth {
                        return Err(FrameError::Invalid("sampling a bound target"));
                    }
                    let desc = named(binding.id)?;
                    let end = binding.first_level.checked_add(binding.levels);
                    if binding.levels == 0 || end.is_none_or(|end| end > desc.mip_levels) {
                        return Err(FrameError::OutOfRange("shader resource view levels"));
                    }
                    // Only depth textures occlude, and only colour textures
                    // are filtered.
                    if occluder && desc.format != Format::D32Float
                        || !occluder && desc.format.is_depth()
                    {
                        return Err(FrameError::Invalid("shader resource view format"));
                    }
                }
            }
        }
        Op::ReadTexture { id, level } => {
            if *level >= named(*id)?.mip_levels {
                return Err(FrameError::OutOfRange("texture readback level"));
            }
        }
    }
    Ok(())
}

fn validate_draw(draw: &Draw) -> Result<(), FrameError> {
    draw.pipeline.validate()?;
    let (samples, shadows) = match draw.pipeline.program {
        Program::Color => (false, false),
        Program::Textured => (true, false),
        Program::Shadowed => (true, true),
    };
    if draw.texture.is_some() != samples
        || draw.sampler.is_some() != samples
        || draw.occluders.is_some() != shadows
    {
        return Err(FrameError::Invalid("resources of the program"));
    }
    if !(1..=MAX_DRAW_INSTANCES).contains(&draw.instance_count) {
        return Err(FrameError::OutOfRange("instances in a draw"));
    }
    if let Some(instances) = &draw.instances {
        let stride = instances.stride;
        if !(MIN_VERTEX_STRIDE..=MAX_VERTEX_STRIDE).contains(&stride)
            || !stride.is_multiple_of(4)
            || !instances.data.in_bounds()
            || !instances.data.offset.is_multiple_of(4)
        {
            return Err(FrameError::Invalid("instance stream"));
        }
        let last = u64::from(draw.start_instance) + u64::from(draw.instance_count) - 1;
        if !instances.holds(last) {
            return Err(FrameError::OutOfRange("instance outside its stream"));
        }
    }
    if let Some(sampler) = draw.sampler
        && (sampler.validate().is_err() || sampler.explicit_mip.is_some())
    {
        return Err(FrameError::Invalid("sampler"));
    }
    draw.viewport.validate()?;
    if let Some(rect) = draw.scissor
        && (rect.right < rect.left || rect.bottom < rect.top)
    {
        return Err(FrameError::Invalid("scissor rectangle"));
    }
    let stride = draw.vertices.stride;
    if !(MIN_VERTEX_STRIDE..=MAX_VERTEX_STRIDE).contains(&stride)
        || !stride.is_multiple_of(4)
        || !draw.vertices.data.in_bounds()
        || !draw.vertices.data.offset.is_multiple_of(4)
    {
        return Err(FrameError::Invalid("vertex stream"));
    }
    for constants in [&draw.vertex_constants, &draw.pixel_constants] {
        if !constants.in_bounds()
            || constants.len < CONSTANT_BUFFER_ALIGNMENT as usize
            || constants.len > MAX_CONSTANT_BUFFER_BYTES as usize
            || !constants
                .len
                .is_multiple_of(CONSTANT_BUFFER_ALIGNMENT as usize)
            || !constants
                .offset
                .is_multiple_of(CONSTANT_BUFFER_ALIGNMENT as usize)
        {
            return Err(FrameError::Invalid("constant buffer"));
        }
    }
    let count = draw.elements.count();
    if !(3..=MAX_DRAW_ELEMENTS).contains(&count) {
        return Err(FrameError::OutOfRange("elements in a draw"));
    }
    // A trailing partial triangle is never fetched.
    for position in 0..count - count % 3 {
        let held = draw
            .elements
            .vertex(position)
            .is_some_and(|vertex| draw.vertices.holds(vertex));
        if !held {
            return Err(FrameError::OutOfRange("vertex outside its stream"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Format;

    #[test]
    fn dxgi_codes_round_trip_including_d32_float_s8x24() {
        for (code, format) in [
            (10, Format::Rgba16Float),
            (20, Format::D32FloatS8X24Uint),
            (28, Format::Rgba8Unorm),
            (65, Format::A8Unorm),
            (40, Format::D32Float),
            (45, Format::D24UnormS8Uint),
            (87, Format::Bgra8Unorm),
        ] {
            assert_eq!(Format::from_dxgi(code), Some(format), "dxgi {code}");
            assert_eq!(format.dxgi(), code, "dxgi {code}");
        }
        // DXGI 20 (`D32_FLOAT_S8X24_UINT`) specifically.
        assert_eq!(Format::from_dxgi(20), Some(Format::D32FloatS8X24Uint));
        assert_eq!(Format::D32FloatS8X24Uint.dxgi(), 20);
        // Codes outside the supported subset stay refused in both
        // directions (22 is a stencil-plane view format, not a
        // standalone texture format).
        assert_eq!(Format::from_dxgi(22), None);
        assert_eq!(Format::from_dxgi(999), None);
    }

    #[test]
    fn d32_float_s8x24_is_an_eight_byte_depth_stencil_format() {
        let format = Format::D32FloatS8X24Uint;
        assert!(format.is_depth());
        assert!(format.has_stencil());
        assert_eq!(format.bytes_per_texel(), 8);
        // The pre-existing depth formats keep their layout and flags.
        assert_eq!(Format::D32Float.bytes_per_texel(), 4);
        assert!(!Format::D32Float.has_stencil());
        assert_eq!(Format::D24UnormS8Uint.bytes_per_texel(), 4);
        assert!(Format::D24UnormS8Uint.is_depth());
        assert!(Format::D24UnormS8Uint.has_stencil());
        // A8 is one alpha byte, not a four-byte colour texel.
        assert_eq!(Format::A8Unorm.bytes_per_texel(), 1);
        assert!(!Format::A8Unorm.is_depth());
        assert!(!Format::A8Unorm.has_stencil());
    }
}
