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
/// Most draws one render pass may hold.
pub const MAX_PASS_DRAWS: usize = 256;
/// Fragments one software reference submission may shade.
pub const MAX_REFERENCE_FRAGMENTS: u64 = 64 << 20;

/// A texel format of the frame pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// `DXGI_FORMAT_R8G8B8A8_UNORM`.
    Rgba8Unorm,
}

impl Format {
    /// The format a DXGI code names, if the pipeline supports it.
    pub const fn from_dxgi(value: u32) -> Option<Self> {
        match value {
            28 => Some(Self::Rgba8Unorm),
            _ => None,
        }
    }

    /// The DXGI code of the format.
    pub const fn dxgi(self) -> u32 {
        match self {
            Self::Rgba8Unorm => 28,
        }
    }

    /// Bytes of one texel.
    pub const fn bytes_per_texel(self) -> usize {
        match self {
            Self::Rgba8Unorm => 4,
        }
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
        let (max_width, max_height) = if self.render_target {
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
/// attribute}` records and two constant buffers. Vertex constants (b0): four
/// `float4` rows of a matrix at byte 0. Pixel constants (b1): `float4 tint`
/// at byte 0 and `float4 sampling` at byte 16. The clip-space position is
/// `float4(dot(row0, p), dot(row1, p), dot(row2, p), dot(row3, p))` for the
/// vertex position `p`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Program {
    /// The pixel is the interpolated attribute multiplied by the tint.
    Color,
    /// The pixel is texture t0 sampled with sampler s0 at the attribute's
    /// `xy`, multiplied by the tint. A non-negative `sampling.x` is an
    /// explicit level of detail (`SampleLevel`); a negative one selects the
    /// implicit level from the screen-space derivatives (`Sample`).
    Textured,
}

/// Everything a backend compiles into one pipeline state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineDesc {
    /// The program.
    pub program: Program,
    /// Format of the colour target.
    pub color_format: Format,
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
    /// Draw into a render target, preserving what it held.
    RenderPass {
        /// Colour target.
        color: u64,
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
        Op::RenderPass { color, draws } => {
            let target = named(*color)?;
            if !target.render_target {
                return Err(FrameError::Invalid("draw into a non-render-target"));
            }
            if draws.is_empty() || draws.len() > MAX_PASS_DRAWS {
                return Err(FrameError::OutOfRange("draws in a pass"));
            }
            for draw in draws {
                validate_draw(draw, target)?;
                if let Some(binding) = draw.texture {
                    if binding.id == *color {
                        return Err(FrameError::Invalid("sampling the render target"));
                    }
                    let desc = named(binding.id)?;
                    let end = binding.first_level.checked_add(binding.levels);
                    if binding.levels == 0 || end.is_none_or(|end| end > desc.mip_levels) {
                        return Err(FrameError::OutOfRange("shader resource view levels"));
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

fn validate_draw(draw: &Draw, target: TextureDesc) -> Result<(), FrameError> {
    if draw.pipeline.color_format != target.format {
        return Err(FrameError::Invalid("pipeline format differs from target"));
    }
    let samples = match draw.pipeline.program {
        Program::Color => false,
        Program::Textured => true,
    };
    if draw.texture.is_some() != samples || draw.sampler.is_some() != samples {
        return Err(FrameError::Invalid("texture and sampler of the program"));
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
